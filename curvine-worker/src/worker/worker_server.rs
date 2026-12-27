// Copyright 2025 OPPO.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// Modification notice: Runix Lab wired async Worker->Master dynamic token
// verification, Master-backed per-block tenant authorization, TLS sendfile
// normalization, and mTLS/SNI Master HTTP clients, 2026-12-23.
use crate::worker::block::{BlockActor, BlockActorConfig, BlockStore};
use crate::worker::handler::{BlockAuthorizer, ConnectionPeer, WorkerHandler, WorkerRouterHandler};
use crate::worker::replication::worker_replication_handler::WorkerReplicationHandler;
use crate::worker::replication::worker_replication_manager::WorkerReplicationManager;
use crate::worker::task::TaskManager;
use crate::worker::WorkerMetrics;
use curvine_config::ClusterConf;
use curvine_core_error::StringError;
use curvine_core_error::{CommonError, CommonResult};
use curvine_fault::FaultHttpControl;
use curvine_model::{BlockReportInfo, CompatibilityPolicy, HeartbeatStatus, WorkerAddress};
use curvine_net::net::ConnState;
use curvine_rpc::handler::HandlerService;
use curvine_rpc::server::{RpcServer, ServerStateListener};
use curvine_runtime::common::Utils;
use curvine_runtime::common::{LocalTime, Logger};
use curvine_runtime::runtime::{AsyncRuntime, RpcRuntime, Runtime};
use curvine_runtime::sync::FastMutex;
#[cfg(feature = "spdk")]
use curvine_storage_spdk::SpdkEnv;
use curvine_web::server::{WebHandlerService, WebServer};
use dashmap::DashMap;
use log::{info, warn};
use once_cell::sync::OnceCell;
use std::sync::Arc;
use std::thread;

struct MasterAuthTarget {
    base_url: String,
    connect_host: String,
    port: u16,
    sni_override: Option<String>,
    ca_cert: Option<reqwest::Certificate>,
    mtls_identity_pem: Option<Vec<u8>>,
    cached: parking_lot::RwLock<(Option<std::net::SocketAddr>, reqwest::Client)>,
}

impl MasterAuthTarget {
    fn build_client(
        ca_cert: Option<&reqwest::Certificate>,
        mtls_identity_pem: Option<&[u8]>,
        sni_resolve: Option<(&str, std::net::SocketAddr)>,
    ) -> CommonResult<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(2))
            .timeout(std::time::Duration::from_secs(3));
        if let Some(cert) = ca_cert {
            builder = builder.add_root_certificate(cert.clone());
        }
        if let Some(pem) = mtls_identity_pem {
            let id = reqwest::Identity::from_pem(pem)
                .map_err(|e| CommonError::from(format!("invalid client mTLS identity: {e}")))?;
            builder = builder.identity(id);
        }
        if let Some((sni, addr)) = sni_resolve {
            builder = builder.resolve(sni, addr);
        }
        builder
            .build()
            .map_err(|e| CommonError::from(format!("failed to build master auth client: {e}")))
    }

    fn current_client(&self) -> reqwest::Client {
        self.cached.read().1.clone()
    }

    /// Re-resolve `connect_host` when TLS SNI overrides a dynamic DNS name
    /// (e.g. Docker/K8s Master pod restart with a new IP). Returns a refreshed
    /// client if the resolved IP changed or was not yet pinned.
    async fn refresh_sni_dns_if_changed(&self) -> Option<reqwest::Client> {
        let sni = self.sni_override.as_deref()?;
        if sni == self.connect_host || self.connect_host.parse::<std::net::IpAddr>().is_ok() {
            return None;
        }
        let fresh_addr = tokio::net::lookup_host((self.connect_host.as_str(), self.port))
            .await
            .ok()?
            .next()?;
        {
            let guard = self.cached.read();
            if guard.0 == Some(fresh_addr) {
                return None;
            }
        }
        let new_client = Self::build_client(
            self.ca_cert.as_ref(),
            self.mtls_identity_pem.as_deref(),
            Some((sni, fresh_addr)),
        )
        .ok()?;
        let mut guard = self.cached.write();
        *guard = (Some(fresh_addr), new_client.clone());
        Some(new_client)
    }

    async fn post_json(
        &self,
        path: &str,
        worker_token: &str,
        body: &serde_json::Value,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let url = format!("{}{}", self.base_url, path);
        let client = self.current_client();
        match client
            .post(&url)
            .header("Authorization", format!("Bearer {}", worker_token))
            .json(body)
            .send()
            .await
        {
            Ok(resp) => Ok(resp),
            Err(first_err) => {
                if let Some(refreshed) = self.refresh_sni_dns_if_changed().await {
                    refreshed
                        .post(&url)
                        .header("Authorization", format!("Bearer {}", worker_token))
                        .json(body)
                        .send()
                        .await
                } else {
                    Err(first_err)
                }
            }
        }
    }
}

type MasterAuthTargets = (Arc<Vec<MasterAuthTarget>>, Arc<String>);

static CLUSTER_CONF: OnceCell<ClusterConf> = OnceCell::new();

static WORKER_METRICS: OnceCell<WorkerMetrics> = OnceCell::new();

#[derive(Clone)]
pub struct WorkerService {
    store: BlockStore,
    conf: ClusterConf,
    task_manager: Arc<TaskManager>,
    rt: Arc<Runtime>,
    replication_manager: Arc<WorkerReplicationManager>,
    report_blocks: Arc<DashMap<i64, BlockReportInfo>>,
    fault_http: FaultHttpControl,
    /// Compatibility policy applied to client peers on data-plane connections.
    /// Built once from `worker.compatibility` config (diagnose by default) and
    /// shared by every per-connection `WorkerHandler` through an `Arc`, so
    /// handlers share the policy without deep-copying it per connection.
    compatibility_policy: Arc<CompatibilityPolicy>,
    block_authorizer: Option<BlockAuthorizer>,
}

impl WorkerService {
    /// Runtime used by the data plane (load / export / replication tasks).
    ///
    /// `worker.transfer_io_threads = 0` keeps the legacy behaviour of running
    /// transfer tasks on the RPC runtime; any other value gives them a private
    /// runtime so blocking block I/O cannot stall request handling.
    fn transfer_runtime(conf: &ClusterConf, rpc_rt: &Arc<Runtime>) -> Arc<Runtime> {
        let io_threads = conf.worker.transfer_io_threads;
        if io_threads == 0 {
            info!("transfer tasks share the worker rpc runtime (transfer_io_threads = 0)");
            return rpc_rt.clone();
        }

        info!(
            "worker transfer runtime: {} async threads, {} blocking threads",
            io_threads, conf.worker.transfer_blocking_threads
        );
        Arc::new(AsyncRuntime::new(
            format!("{}-transfer", conf.cluster_id),
            io_threads,
            conf.worker.transfer_blocking_threads,
        ))
    }

    pub fn with_conf(
        conf: &ClusterConf,
        rt: Arc<Runtime>,
        worker_session_id: String,
    ) -> CommonResult<Self> {
        let fault_http = FaultHttpControl::from_env(&conf.fault_injection)
            .map_err(|error| CommonError::from(error.to_string()))?;
        let store: BlockStore = BlockStore::new(&conf.cluster_id, conf)?;
        let report_blocks = Arc::new(DashMap::new());

        // Data-plane runtime. Load / export tasks do blocking block I/O
        // (std::fs open / write / flush); when they share the RPC runtime they
        // occupy its async threads and the worker stops reading new requests,
        // so a submit only fails once the master's rpc timeout expires.
        let transfer_rt = Self::transfer_runtime(conf, &rt);

        let task_manager =
            TaskManager::with_rt(transfer_rt.clone(), conf, worker_session_id.clone())?;

        let replication_manager = WorkerReplicationManager::new(
            &store,
            &transfer_rt,
            conf,
            &task_manager.get_fs_context(),
            worker_session_id,
            report_blocks.clone(),
        )?;

        let ws = Self {
            store,
            conf: conf.clone(),
            task_manager: Arc::new(task_manager),
            rt,
            replication_manager,
            report_blocks,
            fault_http,
            compatibility_policy: Arc::new(conf.worker.compatibility.to_policy()),
            block_authorizer: None,
        };
        Ok(ws)
    }

    pub fn with_block_authorizer(mut self, authorizer: Option<BlockAuthorizer>) -> Self {
        self.block_authorizer = authorizer;
        self
    }

    pub fn clone_rt(&self) -> Arc<Runtime> {
        self.rt.clone()
    }

    pub fn conf(&self) -> &ClusterConf {
        &self.conf
    }
}

impl HandlerService for WorkerService {
    type Item = WorkerHandler;

    fn has_conn_state(&self) -> bool {
        true
    }

    fn get_message_handler(&self, conn_info: Option<ConnState>) -> Self::Item {
        let auth_identity = conn_info
            .as_ref()
            .and_then(|state| state.auth_identity().cloned());
        let client_addr = conn_info
            .map(|state| state.remote_addr.to_string())
            .unwrap_or_default();
        WorkerHandler {
            store: self.store.clone(),
            handler: FastMutex::new(None),
            connection_peer: FastMutex::new(ConnectionPeer::Unknown),
            task_manager: self.task_manager.clone(),
            rt: self.rt.clone(),
            replication_handler: WorkerReplicationHandler::new(&self.replication_manager),
            compatibility_policy: self.compatibility_policy.clone(),
            client_addr,
            auth_identity,
            block_authorizer: self.block_authorizer.clone(),
        }
    }
}

impl WebHandlerService for WorkerService {
    type Item = WorkerRouterHandler;

    fn get_handler(&self) -> Self::Item {
        WorkerRouterHandler {
            fault_http: self.fault_http.clone(),
        }
    }
}

// block data start service.
pub struct Worker {
    pub start_ms: u64,
    pub worker_id: u32,
    pub addr: WorkerAddress,
    rpc_server: Option<RpcServer<WorkerService>>,
    web_server: Option<WebServer<WorkerService>>,
    block_actor: BlockActor,
}

impl Worker {
    #[cfg_attr(not(feature = "spdk"), allow(unused_mut))]
    pub fn with_conf(mut conf: ClusterConf) -> CommonResult<Self> {
        conf.worker.validate_follower_reports()?;

        Logger::init(conf.worker.log.clone());

        // Init SPDK before WorkerService - enables BlockMeta to open SPDK bdevs
        #[cfg(feature = "spdk")]
        if conf.worker.spdk_disk.enabled {
            conf.worker.spdk_disk.init()?;
            use curvine_config::WorkerDataDir;
            use curvine_model::StorageType;
            use log::warn;
            info!("SPDK enabled — initializing global SPDK environment");
            match SpdkEnv::init_global(conf.worker.spdk_disk.clone()) {
                Ok(env) => {
                    info!(
                        "SPDK environment ready: {} bdev(s), total capacity {}",
                        env.active_bdev_count(),
                        env.total_capacity()
                    );
                    // Validate: each data_dir needs one bdev (dir_id % num_bdevs)
                    let num_spdk_dirs = conf
                        .worker
                        .data_dir
                        .iter()
                        .filter(|d| {
                            WorkerDataDir::from_str(d)
                                .map(|dd| dd.storage_type == StorageType::SpdkDisk)
                                .unwrap_or(false)
                        })
                        .count();
                    let num_bdevs = env.active_bdev_count();
                    if num_spdk_dirs > num_bdevs {
                        return curvine_core_error::err_box!(
                            "Configuration has {} SPDK data_dir entries but only {} bdev(s) \
                             were discovered. Multiple dirs would map to the same NVMe \
                             namespace, causing data corruption. Either reduce SPDK data_dir \
                             entries or add more NVMe-oF targets.",
                            num_spdk_dirs,
                            num_bdevs
                        );
                    }
                    if num_spdk_dirs > 0 && num_spdk_dirs < num_bdevs {
                        warn!(
                            "{} SPDK data_dir(s) configured but {} bdev(s) discovered. \
                             {} bdev(s) will be unused.",
                            num_spdk_dirs,
                            num_bdevs,
                            num_bdevs - num_spdk_dirs
                        );
                    }
                }
                Err(e) => {
                    // SPDK init failure is fatal — blocks on SPDK dirs would be inaccessible.
                    return Err(e);
                }
            }
        }
        #[cfg(not(feature = "spdk"))]
        {
            if conf.worker.spdk_disk.enabled {
                return curvine_core_error::err_box!(
                    "SPDK is not enabled. Compile with --features spdk to use SPDK"
                );
            }
            info!("SPDK disabled (not compiled)");
        }

        // Raw kernel sendfile / splice cannot bypass user-space TLS framing
        // (Linux ReadHandler would emit IOSlice frames that RpcFrame rejects).
        if conf.security.tls_enabled {
            conf.worker.enable_send_file = false;
            conf.worker.enable_splice = false;
        }

        let rt = Arc::new(conf.worker_server_conf().create_runtime());
        let worker_session_id = Utils::uuid();
        let block_authorizer = if conf.security.rpc_auth_enabled() {
            Self::build_master_block_authorizer(&conf, rt.clone())?
        } else {
            None
        };
        let service: WorkerService =
            WorkerService::with_conf(&conf, rt.clone(), worker_session_id.clone())?
                .with_block_authorizer(block_authorizer);
        let worker_id = service.store.worker_id()?;

        CLUSTER_CONF.get_or_init(|| conf.clone());
        WORKER_METRICS.get_or_try_init(|| WorkerMetrics::new(service.store.clone()))?;
        info!("allocator: {}", curvine_alloc::allocator_type_name());
        info!("git version: {}", curvine_sys::version::git_info().commit);
        conf.print();
        for warning in conf.security.startup_warnings("worker", None) {
            warn!("{warning}");
        }

        let block_store = service.store.clone();
        let mut worker_rpc_conf = conf.worker_server_conf();
        if conf.security.rpc_auth_enabled() {
            if let Some(verifier) = Self::build_master_token_verifier(&conf)? {
                worker_rpc_conf.auth = worker_rpc_conf.auth.with_remote_verifier(verifier);
            }
        }
        let rpc_server = RpcServer::with_rt(rt.clone(), worker_rpc_conf, service.clone());

        let web_server = WebServer::with_rt(rt.clone(), conf.worker_web_conf(), service.clone());

        let net_addr = rpc_server.bind_addr();
        let addr = WorkerAddress {
            worker_id,
            hostname: net_addr.hostname.to_owned(),
            ip_addr: net_addr.hostname.to_owned(),
            rpc_port: net_addr.port as u32,
            web_port: conf.worker.web_port as u32,
        };
        let start_ms = LocalTime::mills();
        let block_actor = BlockActor::new(
            rt.clone(),
            &conf,
            block_store.clone(),
            BlockActorConfig {
                worker_addr: addr.clone(),
                worker_session_id: worker_session_id.clone(),
                worker_ctl: rpc_server.new_state_ctl(),
                startup_time_ms: start_ms,
                transfer_task_types: service.task_manager.supported_task_kinds(),
                report_blocks: service.report_blocks.clone(),
            },
        )?;

        let master_client = block_actor.client.clone();
        service
            .replication_manager
            .with_master_client(master_client.clone());

        let spdk_enabled = conf.worker.spdk_disk.enabled;
        rpc_server.add_shutdown_hook(move || {
            if let Err(e) = master_client.heartbeat(HeartbeatStatus::End, vec![]) {
                info!("error unregister {}", e)
            }
            if spdk_enabled {
                info!("Shutting down SPDK environment");
                #[cfg(feature = "spdk")]
                curvine_storage_spdk::SpdkEnv::shutdown_global();
            }
        });

        let worker = Self {
            start_ms,
            worker_id,
            addr,
            rpc_server: Some(rpc_server),
            web_server: Some(web_server),
            block_actor,
        };

        Ok(worker)
    }

    pub async fn start(&mut self) -> CommonResult<ServerStateListener> {
        let rpc_server = self
            .rpc_server
            .take()
            .expect("worker rpc server must be initialized before startup");
        // step 3: Start rpc server
        let mut rpc_status = rpc_server.start();
        rpc_status.wait_running().await?;

        // step 4: Start the web server
        let web_server = self
            .web_server
            .take()
            .expect("worker web server must be initialized before startup");
        let web_name = web_server.server_name().to_string();
        let bind_addr = web_server.resolve_bind_addr();
        let mut web_status = web_server.start();
        WebServer::<WorkerService>::wait_bind(&mut web_status, &web_name, &bind_addr).await?;

        // step 5: Start block heartbeat check service
        let block_actor = self.block_actor.clone();
        let (startup_tx, startup_rx) = tokio::sync::oneshot::channel();
        thread::spawn(move || {
            let _ = startup_tx.send(block_actor.start());
        });
        // The actor's synchronous client needs this same I/O runtime. Joining
        // its thread here blocks startup forever with a single I/O worker.
        startup_rx
            .await
            .map_err(|_| {
                CommonError::from(StringError::from(
                    "worker block actor startup thread panicked",
                ))
            })
            .and_then(|result| result)?;

        Ok(rpc_status)
    }

    pub fn block_on_start(mut self) -> CommonResult<()> {
        let rt = self
            .rpc_server
            .as_ref()
            .expect("worker rpc server must be initialized before startup")
            .clone_rt();

        let mut rpc_status = rt.block_on(async { self.start().await })?;
        rt.block_on(async { rpc_status.wait_stop().await })
    }

    // Start a standalone worker.
    pub fn start_standalone(&self) {
        self.rpc_server
            .as_ref()
            .expect("worker rpc server must be initialized")
            .block_on_start();
    }

    pub fn get_conf<'a>() -> CommonResult<&'a ClusterConf> {
        CLUSTER_CONF.get().ok_or_else(|| {
            curvine_core_error::CommonError::from("worker cluster config is not initialized")
        })
    }

    pub fn get_metrics<'a>() -> CommonResult<&'a WorkerMetrics> {
        WORKER_METRICS.get().ok_or_else(|| {
            curvine_core_error::CommonError::from("worker metrics are not initialized")
        })
    }

    pub fn service(&self) -> &WorkerService {
        self.rpc_server
            .as_ref()
            .expect("worker rpc server must be initialized")
            .service()
    }

    /// Build per-master HTTPS/HTTP clients with CA trust, optional mTLS client
    /// identity, optional `client_tls_server_name` SNI/SAN override, and
    /// redirects disabled.
    fn build_master_auth_targets(conf: &ClusterConf) -> CommonResult<Option<MasterAuthTargets>> {
        let auth_token = conf
            .security
            .worker_token
            .as_deref()
            .or(conf.security.admin_token.as_deref())
            .or(conf.security.client_auth_token.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let Some(worker_token) = auth_token else {
            return Ok(None);
        };

        let scheme = if conf.security.web_tls_enabled {
            "https"
        } else {
            "http"
        };
        let web_port = conf.master.web_port;
        let mut hosts = Vec::new();
        for addr in &conf.client.master_addrs {
            if !hosts.contains(&addr.hostname) {
                hosts.push(addr.hostname.clone());
            }
        }
        if !hosts.contains(&conf.master.hostname) {
            hosts.push(conf.master.hostname.clone());
        }

        let ca_cert = if let Some(ca_path) = conf
            .security
            .client_tls_ca_path
            .as_deref()
            .or(conf.security.tls_ca_path.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let pem = std::fs::read(ca_path)?;
            Some(
                reqwest::Certificate::from_pem(&pem)
                    .map_err(|e| CommonError::from(format!("invalid CA cert '{ca_path}': {e}")))?,
            )
        } else {
            None
        };

        let mtls_identity_pem = if let (Some(cert_path), Some(key_path)) = (
            conf.security
                .client_tls_cert_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            conf.security
                .client_tls_key_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            let mut combined = std::fs::read(cert_path)?;
            combined.push(b'\n');
            combined.extend_from_slice(&std::fs::read(key_path)?);
            Some(combined)
        } else {
            None
        };

        let sni_override = if conf.security.web_tls_enabled {
            conf.security
                .client_tls_server_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        } else {
            None
        };

        let mut targets = Vec::with_capacity(hosts.len());
        for host in hosts {
            let (url_host, pinned_addr) = if let Some(sni) = &sni_override {
                if sni != &host {
                    let initial_addr = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
                        Some(std::net::SocketAddr::new(ip, web_port))
                    } else {
                        std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), web_port))
                            .ok()
                            .and_then(|mut it| it.next())
                    };
                    (sni.clone(), initial_addr)
                } else {
                    (host.clone(), None)
                }
            } else {
                (host.clone(), None)
            };
            let sni_resolve = match (&sni_override, pinned_addr) {
                (Some(sni), Some(addr)) if sni != &host => Some((sni.as_str(), addr)),
                _ => None,
            };
            let client = MasterAuthTarget::build_client(
                ca_cert.as_ref(),
                mtls_identity_pem.as_deref(),
                sni_resolve,
            )?;
            let base_url = format!("{scheme}://{url_host}:{web_port}");
            targets.push(MasterAuthTarget {
                base_url,
                connect_host: host,
                port: web_port,
                sni_override: sni_override.clone(),
                ca_cert: ca_cert.clone(),
                mtls_identity_pem: mtls_identity_pem.clone(),
                cached: parking_lot::RwLock::new((pinned_addr, client)),
            });
        }

        Ok(Some((Arc::new(targets), Arc::new(worker_token))))
    }

    fn build_master_token_verifier(
        conf: &ClusterConf,
    ) -> CommonResult<Option<curvine_rpc::security::RemoteTokenVerifier>> {
        let Some((targets, worker_token)) = Self::build_master_auth_targets(conf)? else {
            return Ok(None);
        };

        #[derive(serde::Deserialize)]
        struct VerifyResp {
            valid: bool,
            #[serde(default)]
            identity: Option<curvine_net::net::AuthIdentity>,
        }

        let verifier: curvine_rpc::security::RemoteTokenVerifier =
            Arc::new(move |candidate: String| {
                let targets = targets.clone();
                let worker_token = worker_token.clone();
                Box::pin(async move {
                    let body = serde_json::json!({ "token": candidate });
                    for target in targets.iter() {
                        let resp = match target
                            .post_json("/api/internal/auth/verify", &worker_token, &body)
                            .await
                        {
                            Ok(resp) => resp,
                            Err(_) => continue,
                        };
                        if !resp.status().is_success() {
                            continue;
                        }
                        if let Ok(parsed) = resp.json::<VerifyResp>().await {
                            return if parsed.valid { parsed.identity } else { None };
                        }
                    }
                    None
                })
            });

        Ok(Some(verifier))
    }

    fn build_master_block_authorizer(
        conf: &ClusterConf,
        rt: Arc<Runtime>,
    ) -> CommonResult<Option<BlockAuthorizer>> {
        let Some((targets, worker_token)) = Self::build_master_auth_targets(conf)? else {
            return Ok(None);
        };

        #[derive(serde::Deserialize)]
        struct AuthorizeResp {
            allowed: bool,
            #[serde(default)]
            max_bytes: u64,
            #[serde(default)]
            reason: Option<String>,
        }

        let authorizer: BlockAuthorizer = Arc::new(move |tenant_id, block_id, is_write| {
            let targets = targets.clone();
            let worker_token = worker_token.clone();
            let fut = async move {
                let body = serde_json::json!({
                    "tenant_id": tenant_id,
                    "block_id": block_id,
                    "is_write": is_write,
                });
                let mut last_err =
                    "no master endpoint reachable for block authorization".to_string();
                for target in targets.iter() {
                    let resp = match target
                        .post_json("/api/internal/auth/authorize_block", &worker_token, &body)
                        .await
                    {
                        Ok(resp) => resp,
                        Err(e) => {
                            last_err = format!("master authorize_block request failed: {e}");
                            continue;
                        }
                    };
                    if resp.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE
                        || resp.status().is_server_error()
                    {
                        last_err = format!(
                            "master authorize_block unavailable: status {}",
                            resp.status()
                        );
                        continue;
                    }
                    match resp.json::<AuthorizeResp>().await {
                        Ok(parsed) if parsed.allowed => return Ok(parsed.max_bytes),
                        Ok(parsed) => {
                            return Err(parsed.reason.unwrap_or_else(|| {
                                format!("block {} denied for tenant '{}'", block_id, tenant_id)
                            }));
                        }
                        Err(e) => {
                            last_err = format!("invalid authorize_block response: {e}");
                            continue;
                        }
                    }
                }
                Err(last_err)
            };

            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            rt.spawn(async move {
                let _ = tx.send(fut.await);
            });
            rx.recv().unwrap_or_else(|_| {
                Err("worker block authorization task was cancelled".to_string())
            })
        });

        Ok(Some(authorizer))
    }
}

#[cfg(test)]
mod transfer_runtime_tests {
    use super::*;

    fn rpc_runtime(conf: &ClusterConf) -> Arc<Runtime> {
        Arc::new(conf.worker_server_conf().create_runtime())
    }

    #[test]
    fn zero_keeps_sharing_the_rpc_runtime() {
        let mut conf = ClusterConf::default();
        conf.worker.transfer_io_threads = 0;
        let rpc = rpc_runtime(&conf);

        let rt = WorkerService::transfer_runtime(&conf, &rpc);

        assert!(Arc::ptr_eq(&rt, &rpc));
    }

    #[test]
    fn configured_threads_build_a_private_runtime() {
        let mut conf = ClusterConf::default();
        conf.worker.transfer_io_threads = 4;
        conf.worker.transfer_blocking_threads = 16;
        let rpc = rpc_runtime(&conf);

        let rt = WorkerService::transfer_runtime(&conf, &rpc);

        assert!(!Arc::ptr_eq(&rt, &rpc));
        assert_eq!(rt.io_threads(), 4);
        assert_eq!(rt.worker_threads(), 16);
    }

    /// `io_threads()` / `worker_threads()` echo the stored config, so also pin
    /// the pool that was actually built: the blocking cap is the property the
    /// isolation depends on.
    #[test]
    fn blocking_pool_cap_matches_the_config() {
        let mut conf = ClusterConf::default();
        conf.worker.transfer_io_threads = 2;
        conf.worker.transfer_blocking_threads = 2;
        let rpc = rpc_runtime(&conf);

        let rt = WorkerService::transfer_runtime(&conf, &rpc);

        let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..6 {
            let live = live.clone();
            let peak = peak.clone();
            handles.push(rt.spawn_blocking(move || {
                use std::sync::atomic::Ordering;
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(100));
                live.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        rt.block_on(async {
            for handle in handles {
                let _ = handle.await;
            }
        });

        assert_eq!(
            peak.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "blocking pool must honour transfer_blocking_threads"
        );
    }
}
