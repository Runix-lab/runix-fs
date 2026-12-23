// Copyright 2026 Runix Lab.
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

use curvine_config::ClusterConf;
use curvine_fs_api::RpcCode;
use curvine_master::master::journal::JournalSystem;
use curvine_master::master::replication::master_replication_manager::MasterReplicationManager;
use curvine_master::master::{
    Master, MasterHandler, MountManager, RpcContext, TenantManager, UpsertTenantRequest,
};
use curvine_model::{CreateFileOpts, FileAllocOpts, MkdirOpts, OpenFlags, ProtoUtils};
use curvine_net::net::{AuthIdentity, AuthRole, ConnState, InetAddr};
use curvine_proto::*;
use curvine_rpc::handler::MessageHandler;
use curvine_rpc::message::{Builder, Message, ResponseStatus};
use curvine_rpc::security::AuthRegistry;
use curvine_runtime::common::Utils;
use curvine_runtime::runtime::{AsyncRuntime, GroupExecutor};
use std::sync::Arc;

struct TestEnv {
    conf: ClusterConf,
    fs: curvine_master::master::fs::MasterFilesystem,
    retry_cache: curvine_master::master::fs::FsRetryCache,
    auth: AuthRegistry,
    tm: Arc<TenantManager>,
    mount_manager: Arc<MountManager>,
    executor: Arc<GroupExecutor>,
    repl_manager: Arc<MasterReplicationManager>,
    rt: Arc<curvine_runtime::runtime::Runtime>,
}

impl TestEnv {
    fn new(tag: &str) -> Self {
        Master::init_test_metrics();
        let mut conf = ClusterConf::format();
        conf.testing = true;
        conf.journal.enable = false;
        conf.master.meta_dir =
            Utils::test_sub_dir(format!("tenant-test/{tag}-meta-{}", Utils::rand_str(6)));
        conf.journal.journal_dir =
            Utils::test_sub_dir(format!("tenant-test/{tag}-journal-{}", Utils::rand_str(6)));
        let fs = JournalSystem::fs_only_for_test(&conf).unwrap();
        let retry_cache =
            curvine_master::master::fs::FsRetryCache::new(1024, std::time::Duration::from_secs(60));
        let auth = AuthRegistry::enabled(vec![]);
        let tm = Arc::new(TenantManager::new(fs.clone(), auth.clone()));
        let rt = Arc::new(AsyncRuntime::single());
        let repl_manager =
            MasterReplicationManager::new(&fs, &conf, &rt, &fs.worker_manager).unwrap();
        let mount_manager = Arc::new(MountManager::new(fs.clone()));
        let executor = Arc::new(GroupExecutor::new("tenant-test-exec", 1, 16));
        Self {
            conf,
            fs,
            retry_cache,
            auth,
            tm,
            mount_manager,
            executor,
            repl_manager,
            rt,
        }
    }

    fn tenant_handler(&self, tenant_id: &str) -> MasterHandler {
        let conn = ConnState::new(
            InetAddr::new("127.0.0.1", 50000),
            InetAddr::new("127.0.0.1", 8995),
        )
        .with_auth_identity(Some(AuthIdentity {
            principal: format!("tenant:{tenant_id}"),
            role: AuthRole::Tenant,
            tenant_id: Some(tenant_id.to_string()),
        }));
        MasterHandler::new(
            &self.conf,
            self.fs.clone(),
            Some(self.retry_cache.clone()),
            Some(conn),
            self.mount_manager.clone(),
            self.executor.clone(),
            self.repl_manager.clone(),
            self.rt.clone(),
            Master::get_metrics().unwrap(),
        )
        .with_tenant_manager(Some(self.tm.clone()))
    }
}

fn dispatch(handler: &MasterHandler, msg: &Message) -> Message {
    handler.handle(msg).unwrap()
}

fn assert_rpc_ok(rep: &Message, context: &str) {
    assert_eq!(
        rep.response_status(),
        ResponseStatus::Success,
        "expected RPC success for {context}, got error: {:?}",
        rep.check_error_ext::<curvine_error::FsError>()
    );
}

fn assert_rpc_err_contains(rep: &Message, needle: &str, context: &str) {
    assert_eq!(
        rep.response_status(),
        ResponseStatus::Error,
        "expected RPC error for {context}, got Success"
    );
    let err_msg = rep
        .check_error_ext::<curvine_error::FsError>()
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        err_msg.contains(&needle.to_ascii_lowercase()),
        "expected error containing '{needle}' for {context}, got: {err_msg}"
    );
}

fn req_mkdir(path: &str, create_parent: bool) -> Message {
    let opts = MkdirOpts::with_create(create_parent);
    Builder::new_rpc(RpcCode::Mkdir)
        .proto_header(MkdirRequest {
            path: path.to_string(),
            opts: ProtoUtils::mkdir_opts_to_pb(opts),
        })
        .build()
}

fn req_create(path: &str, create_parent: bool) -> Message {
    let mut opts = CreateFileOpts::with_create(create_parent);
    opts.replicas = 1;
    Builder::new_rpc(RpcCode::CreateFile)
        .proto_header(CreateFileRequest {
            path: path.to_string(),
            opts: ProtoUtils::create_opts_to_pb(opts, "test-client"),
            flags: OpenFlags::new_create().value(),
            first_block_client: None,
        })
        .build()
}

fn req_complete(path: &str, inode_id: Option<i64>, len: i64) -> Message {
    Builder::new_rpc(RpcCode::CompleteFile)
        .proto_header(CompleteFileRequest {
            path: path.to_string(),
            inode_id,
            len,
            client_name: "test-client".to_string(),
            commit_blocks: vec![],
            only_flush: false,
            return_file_blocks: Some(false),
            set_attr_opts: None,
            release_block_id: None,
        })
        .build()
}

fn req_delete(path: &str, recursive: bool) -> Message {
    Builder::new_rpc(RpcCode::Delete)
        .proto_header(DeleteRequest {
            path: path.to_string(),
            recursive,
            skip_trash: Some(false),
            async_delete: Some(false),
        })
        .build()
}

#[test]
fn cross_tenant_isolation_blocks_paths_prefixes_traversals_symlinks_and_inode_id_bypass() {
    let env = TestEnv::new("isolation");

    let alpha = env
        .tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "a".to_string(),
            root_prefix: Some("/tenants/a".to_string()),
            max_bytes: 1024 * 1024,
            max_inodes: 100,
            read_only: false,
            suspended: false,
            fencing_epoch: None,
            token: Some("tok-a".to_string()),
        })
        .unwrap();
    assert_eq!(alpha.token.as_deref(), Some("tok-a"));

    // Sibling prefix collision candidate: `/tenants/ab` shares prefix `/tenants/a`.
    let _ab = env
        .tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "ab".to_string(),
            root_prefix: Some("/tenants/ab".to_string()),
            max_bytes: 1024 * 1024,
            max_inodes: 100,
            read_only: false,
            suspended: false,
            fencing_epoch: None,
            token: Some("tok-ab".to_string()),
        })
        .unwrap();

    // Overlapping tenant root must be rejected.
    assert!(env
        .tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "nested".to_string(),
            root_prefix: Some("/tenants/a/sub".to_string()),
            max_bytes: 1024,
            max_inodes: 10,
            read_only: false,
            suspended: false,
            fencing_epoch: None,
            token: None,
        })
        .is_err());

    let h_a = env.tenant_handler("a");
    let h_ab = env.tenant_handler("ab");

    // Tenant `ab` creates a secret file inside `/tenants/ab`.
    let create_ab = dispatch(&h_ab, &req_create("/tenants/ab/secret.txt", false));
    assert_rpc_ok(&create_ab, "ab create secret");
    let ab_resp: CreateFileResponse = create_ab.parse_header().unwrap();
    let ab_inode_id = ab_resp.file_status.id;

    // Tenant `a` creates its own file inside `/tenants/a`.
    let create_a = dispatch(&h_a, &req_create("/tenants/a/mine.txt", false));
    assert_rpc_ok(&create_a, "a create mine");

    // 1. Prefix collision: `a` cannot stat, exists, list, glob, rename, or delete `/tenants/ab/secret.txt`.
    let stat_ab = Builder::new_rpc(RpcCode::FileStatus)
        .proto_header(GetFileStatusRequest {
            path: "/tenants/ab/secret.txt".to_string(),
            inode_id: None,
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &stat_ab),
        "cross-tenant",
        "stat sibling prefix",
    );

    let list_root = Builder::new_rpc(RpcCode::ListStatus)
        .proto_header(ListStatusRequest {
            path: "/tenants".to_string(),
            need_location: false,
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &list_root),
        "cross-tenant",
        "list parent /tenants",
    );

    let glob_all = Builder::new_rpc(RpcCode::GlobStatus)
        .proto_header(GlobStatusRequest {
            path: "/tenants/*".to_string(),
            entries_only: None,
        })
        .build();
    assert_rpc_err_contains(&dispatch(&h_a, &glob_all), "escapes", "glob escape");

    // 2. Dot-dot traversal blocked.
    let trav = Builder::new_rpc(RpcCode::FileStatus)
        .proto_header(GetFileStatusRequest {
            path: "/tenants/a/../ab/secret.txt".to_string(),
            inode_id: None,
        })
        .build();
    assert_rpc_err_contains(&dispatch(&h_a, &trav), "traversal", "dot-dot traversal");

    // 3. Adversarial inode_id bypass: benign path `/tenants/a/mine.txt` + `ab`'s real inode_id!
    let inode_bypass = Builder::new_rpc(RpcCode::FileStatus)
        .proto_header(GetFileStatusRequest {
            path: "/tenants/a/mine.txt".to_string(),
            inode_id: Some(ab_inode_id),
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &inode_bypass),
        "cross-tenant",
        "inode_id cross-tenant bypass",
    );

    // 4. Cross-tenant rename / link / symlink blocked.
    let rename_out = Builder::new_rpc(RpcCode::Rename)
        .proto_header(RenameRequest {
            src: "/tenants/a/mine.txt".to_string(),
            dst: "/tenants/ab/stolen.txt".to_string(),
            flags: 0,
        })
        .build();
    assert_rpc_err_contains(&dispatch(&h_a, &rename_out), "cross-tenant", "rename out");

    let sym_escape = Builder::new_rpc(RpcCode::Symlink)
        .proto_header(SymlinkRequest {
            target: "../ab/secret.txt".to_string(),
            link: "/tenants/a/evil_link".to_string(),
            force: false,
            mode: 0o777,
            owner: None,
            group: None,
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &sym_escape),
        "forbidden",
        "relative symlink escape",
    );

    // 5. Tenant cannot delete its own root directory or invoke admin RPCs (Mount/Trash).
    assert_rpc_err_contains(
        &dispatch(&h_a, &req_delete("/tenants/a", true)),
        "tenant root",
        "delete own root",
    );
    let trash_list = Builder::new_rpc(RpcCode::ListTrash)
        .proto_header(ListTrashRequest::default())
        .build();
    assert_rpc_err_contains(&dispatch(&h_a, &trash_list), "forbidden", "list trash");

    // 6. GetFilesystemInfo returns tenant-scoped capacity (1 MiB), not cluster capacity.
    let fs_info_req = Builder::new_rpc(RpcCode::GetFilesystemInfo)
        .proto_header(GetFilesystemInfoRequest::default())
        .build();
    let fs_info_rep = dispatch(&h_a, &fs_info_req);
    assert_rpc_ok(&fs_info_rep, "tenant statfs");
    let info_pb: GetFilesystemInfoResponse = fs_info_rep.parse_header().unwrap();
    assert_eq!(info_pb.capacity, 1024 * 1024);
    assert_eq!(info_pb.inode_file_num, 1);
}

#[test]
fn hard_byte_and_inode_quotas_enforce_bounds_reclaim_and_persist_across_reload() {
    let env = TestEnv::new("quota");

    env.tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "acme".to_string(),
            root_prefix: None,
            max_bytes: 1024,
            max_inodes: 3,
            read_only: false,
            suspended: false,
            fencing_epoch: None,
            token: Some("acme-tok".to_string()),
        })
        .unwrap();

    let h = env.tenant_handler("acme");

    // Create 2 files + 1 dir = 3 inodes (exact cap).
    let r1 = dispatch(&h, &req_create("/tenants/acme/f1.bin", false));
    assert_rpc_ok(&r1, "create f1");
    let f1_id = r1
        .parse_header::<CreateFileResponse>()
        .unwrap()
        .file_status
        .id;

    let r2 = dispatch(&h, &req_create("/tenants/acme/f2.bin", false));
    assert_rpc_ok(&r2, "create f2");
    let f2_id = r2
        .parse_header::<CreateFileResponse>()
        .unwrap()
        .file_status
        .id;

    assert_rpc_ok(
        &dispatch(&h, &req_mkdir("/tenants/acme/dir1", false)),
        "mkdir dir1",
    );

    // 4th inode must fail with quota exceeded.
    assert_rpc_err_contains(
        &dispatch(&h, &req_create("/tenants/acme/f3.bin", false)),
        "inode quota exceeded",
        "4th inode rejected",
    );

    // Complete f1 with 600 bytes -> succeeds (used_bytes = 600 <= 1024).
    assert_rpc_ok(
        &dispatch(&h, &req_complete("/tenants/acme/f1.bin", Some(f1_id), 600)),
        "complete f1 600B",
    );

    // Complete f2 with 500 bytes -> 600 + 500 = 1100 > 1024 -> REJECTED!
    assert_rpc_err_contains(
        &dispatch(&h, &req_complete("/tenants/acme/f2.bin", Some(f2_id), 500)),
        "storage quota exceeded",
        "over-quota complete f2 500B",
    );

    // Complete f2 with 424 bytes -> 600 + 424 = 1024 exact boundary -> SUCCEEDS!
    assert_rpc_ok(
        &dispatch(&h, &req_complete("/tenants/acme/f2.bin", Some(f2_id), 424)),
        "complete f2 424B",
    );

    let snap = env.tm.get_tenant_reconciled("acme").unwrap().unwrap();
    assert_eq!(snap.usage.used_bytes, 1024);
    assert_eq!(snap.usage.used_inodes, 3);

    // Resize f2 upward by 1 byte -> REJECTED!
    let grow_req = Builder::new_rpc(RpcCode::ResizeFile)
        .proto_header(FileResizeRequest {
            path: "/tenants/acme/f2.bin".to_string(),
            inode_id: Some(f2_id),
            opts: ProtoUtils::file_alloc_opts_to_pb(FileAllocOpts::with_truncate(425)),
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h, &grow_req),
        "storage quota exceeded",
        "resize over quota",
    );

    // Delete f1 (600B, 1 inode) -> immediately reclaims 600B + 1 inode (skips trash).
    assert_rpc_ok(
        &dispatch(&h, &req_delete("/tenants/acme/f1.bin", false)),
        "delete f1",
    );
    let snap = env.tm.get_tenant_reconciled("acme").unwrap().unwrap();
    assert_eq!(snap.usage.used_bytes, 424);
    assert_eq!(snap.usage.used_inodes, 2);

    // Now creating f3 and writing 500 bytes succeeds!
    let r3 = dispatch(&h, &req_create("/tenants/acme/f3.bin", false));
    assert_rpc_ok(&r3, "create f3 after reclaim");
    let f3_id = r3
        .parse_header::<CreateFileResponse>()
        .unwrap()
        .file_status
        .id;
    assert_rpc_ok(
        &dispatch(&h, &req_complete("/tenants/acme/f3.bin", Some(f3_id), 500)),
        "complete f3 500B",
    );

    // Suspend immediately blocks EVEN ALREADY-OPEN handler AND revokes AuthRegistry token
    // while preserving all tenant files!
    let suspended_snap = env.tm.suspend_tenant("acme").unwrap().unwrap();
    assert!(suspended_snap.policy.suspended);
    assert_eq!(suspended_snap.usage.used_bytes, 924);
    assert!(
        env.auth.verify_token("acme-tok").is_none(),
        "suspended tenant token must be revoked immediately"
    );
    let stat_f2 = Builder::new_rpc(RpcCode::FileStatus)
        .proto_header(GetFileStatusRequest {
            path: "/tenants/acme/f2.bin".to_string(),
            inode_id: None,
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h, &stat_f2),
        "suspended",
        "existing connection blocked immediately on suspend",
    );
    // Data is still durably present on disk!
    assert!(env.fs.exists("/tenants/acme/f2.bin").unwrap());
    assert!(env.fs.exists("/tenants/acme/f3.bin").unwrap());

    // Reload a fresh TenantManager + AuthRegistry from the SAME RocksDB store:
    // verifies policy, suspension state, and ground-truth usage survive restart!
    let reloaded_auth = AuthRegistry::enabled(vec![]);
    let reloaded_tm = TenantManager::new(env.fs.clone(), reloaded_auth.clone());
    reloaded_tm.load_from_store().unwrap();
    let reloaded_snap = reloaded_tm.get_tenant_reconciled("acme").unwrap().unwrap();
    assert!(reloaded_snap.policy.suspended);
    assert_eq!(reloaded_snap.usage.used_bytes, 924);
    assert_eq!(reloaded_snap.usage.used_inodes, 3);
    assert!(reloaded_auth.verify_token("acme-tok").is_none());

    // Resume restores token & access cleanly!
    let resumed = reloaded_tm.resume_tenant("acme", None).unwrap().unwrap();
    assert!(!resumed.policy.suspended);
    assert!(reloaded_auth.verify_token("acme-tok").is_some());
}

#[test]
fn concurrent_tenant_creates_never_oversubscribe_inode_quota() {
    let env = Arc::new(TestEnv::new("concurrent"));
    env.tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "race".to_string(),
            root_prefix: None,
            max_bytes: 1024 * 1024,
            max_inodes: 5,
            read_only: false,
            suspended: false,
            fencing_epoch: None,
            token: Some("race-tok".to_string()),
        })
        .unwrap();

    let mut handles = Vec::new();
    for i in 0..20 {
        let env = env.clone();
        handles.push(std::thread::spawn(move || {
            let h = env.tenant_handler("race");
            let msg = req_create(&format!("/tenants/race/file_{i}.dat"), false);
            let mut ctx = RpcContext::new(&msg);
            h.retry_check_create_file(&mut ctx).is_ok()
        }));
    }
    let succeeded: usize = handles
        .into_iter()
        .filter_map(|h| h.join().unwrap().then_some(()))
        .count();
    assert_eq!(
        succeeded, 5,
        "strictly 5 of 20 concurrent creates must pass"
    );

    let snap = env.tm.get_tenant_reconciled("race").unwrap().unwrap();
    assert_eq!(snap.usage.used_inodes, 5);
}

#[test]
fn real_master_rpc_and_web_server_end_to_end_tenant_lifecycle() {
    use curvine_client_core::file::{FsClient, FsContext};
    use curvine_config::RaftPeer;
    use curvine_net::net::NetUtils;
    use curvine_runtime::runtime::{RpcRuntime, Runtime};

    let rpc_port = NetUtils::get_available_port();
    let raft_port = NetUtils::get_available_port();
    let web_port = NetUtils::get_available_port();

    let mut conf = ClusterConf::format();
    conf.testing = true;
    conf.master.hostname = "127.0.0.1".to_string();
    conf.master.rpc_port = rpc_port;
    conf.master.web_port = web_port;
    conf.master.io_threads = 2;
    conf.master.worker_threads = 2;
    conf.master.meta_dir =
        Utils::test_sub_dir(format!("live-master-e2e/meta-{}", Utils::rand_str(6)));
    conf.journal.enable = true;
    conf.journal.hostname = "127.0.0.1".to_string();
    conf.journal.rpc_port = raft_port;
    conf.journal.journal_addrs = vec![RaftPeer::new(1, "127.0.0.1", raft_port)];
    conf.journal.journal_dir =
        Utils::test_sub_dir(format!("live-master-e2e/journal-{}", Utils::rand_str(6)));
    conf.client.master_addrs = vec![InetAddr::new("127.0.0.1", rpc_port)];
    conf.client.rpc_retry_max_duration_ms = 1_000;
    conf.client.conn_retry_max_duration_ms = 1_000;
    conf.client.rpc_timeout_ms = 2_000;
    conf.client.conn_timeout_ms = 2_000;
    conf.security.auth_enabled = true;
    conf.security.web_auth_enabled = true;
    conf.security.admin_token = Some("live-admin-secret".to_string());
    conf.security.client_auth_token = Some("live-admin-secret".to_string());
    conf.transfer.mode = None;

    let mut master = Master::with_conf(conf.clone()).unwrap();
    let rt = Arc::new(Runtime::new("live-master-e2e-rt", 2, 2));

    rt.block_on(async {
        let _listener = master.start().await.unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let base = format!("http://127.0.0.1:{web_port}");

        // 1. Unauthenticated /healthz -> 200; /api/admin/tenants -> 401.
        let health = http.get(format!("{base}/healthz")).send().await.unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        let unauth = http
            .get(format!("{base}/api/admin/tenants"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // 2. Provision two isolated tenants via Admin Web API.
        let create_resp: serde_json::Value = http
            .post(format!("{base}/api/admin/tenants"))
            .header("Authorization", "Bearer live-admin-secret")
            .json(&serde_json::json!({
                "tenant_id": "live_org",
                "max_bytes": 2048,
                "max_inodes": 10
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let tenant_token = create_resp["token"].as_str().unwrap().to_string();
        assert!(tenant_token.starts_with("rnx_"));

        let _other: serde_json::Value = http
            .post(format!("{base}/api/admin/tenants"))
            .header("Authorization", "Bearer live-admin-secret")
            .json(&serde_json::json!({
                "tenant_id": "other_org",
                "max_bytes": 2048,
                "max_inodes": 10
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();

        // Tenant token must receive 403 Forbidden on Admin Web API.
        let tenant_web = http
            .get(format!("{base}/api/admin/tenants"))
            .header("Authorization", format!("Bearer {tenant_token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(tenant_web.status(), reqwest::StatusCode::FORBIDDEN);

        // 3. Connect real TCP FsClient authenticated as `live_org`.
        let mut tenant_conf = conf.clone();
        tenant_conf.security.client_auth_token = Some(tenant_token.clone());
        let tenant_ctx = Arc::new(FsContext::with_rt(tenant_conf.clone(), rt.clone()).unwrap());
        let tenant_client = FsClient::new(tenant_ctx);

        // Allowed inside own namespace.
        tenant_client
            .mkdir(
                &curvine_fs_api::Path::from_str("/tenants/live_org/data").unwrap(),
                MkdirOpts::with_create(false),
            )
            .await
            .unwrap();
        let _st = tenant_client
            .create(
                &curvine_fs_api::Path::from_str("/tenants/live_org/data/model.bin").unwrap(),
                false,
                false,
            )
            .await
            .unwrap();
        tenant_client
            .complete_file(
                &curvine_fs_api::Path::from_str("/tenants/live_org/data/model.bin").unwrap(),
                1024,
                Vec::new(),
                false,
                None,
            )
            .await
            .unwrap();

        // Cross-tenant access denied over real TCP RPC!
        let cross = tenant_client
            .file_status(&curvine_fs_api::Path::from_str("/tenants/other_org").unwrap())
            .await;
        assert!(cross.is_err(), "cross-tenant RPC stat must fail");

        // Over-quota complete denied over real TCP RPC!
        let _st2 = tenant_client
            .create(
                &curvine_fs_api::Path::from_str("/tenants/live_org/data/big.bin").unwrap(),
                false,
                false,
            )
            .await
            .unwrap();
        let over = tenant_client
            .complete_file(
                &curvine_fs_api::Path::from_str("/tenants/live_org/data/big.bin").unwrap(),
                2000,
                Vec::new(),
                false,
                None,
            )
            .await;
        assert!(over.is_err(), "over-quota RPC complete must fail");

        // 4. Admin GET reports authoritative reconciled usage (1024 bytes, 3 inodes).
        let usage_resp: serde_json::Value = http
            .get(format!("{base}/api/admin/tenants/live_org"))
            .header("Authorization", "Bearer live-admin-secret")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(usage_resp["usage"]["used_bytes"], 1024);
        assert_eq!(usage_resp["usage"]["used_inodes"], 3);

        // 5. Suspend via Admin Web API -> existing TCP client IMMEDIATELY rejected,
        //    new TCP client rejected at auth handshake, data preserved for Admin!
        let _susp = http
            .post(format!("{base}/api/admin/tenants/live_org/suspend"))
            .header("Authorization", "Bearer live-admin-secret")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();

        assert!(
            tenant_client
                .file_status(
                    &curvine_fs_api::Path::from_str("/tenants/live_org/data/model.bin").unwrap()
                )
                .await
                .is_err(),
            "already-connected tenant client must fail immediately after suspend"
        );

        let admin_ctx = Arc::new(FsContext::with_rt(conf.clone(), rt.clone()).unwrap());
        let admin_client = FsClient::new(admin_ctx);
        let preserved = admin_client
            .file_status(
                &curvine_fs_api::Path::from_str("/tenants/live_org/data/model.bin").unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(preserved.len, 1024);

        // 6. Live HTTP 409 Conflict for suspended reactivation via upsert AND
        //    pre-emptive tombstone fencing for an unknown tenant.
        let reactivate_conflict = http
            .post(format!("{base}/api/admin/tenants"))
            .header("Authorization", "Bearer live-admin-secret")
            .json(&serde_json::json!({
                "tenant_id": "live_org",
                "max_bytes": 2048,
                "max_inodes": 10,
                "suspended": false,
                "fencing_epoch": 99
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(reactivate_conflict.status(), reqwest::StatusCode::CONFLICT);

        let tombstone_resp = http
            .post(format!("{base}/api/admin/tenants/ghost_live/suspend"))
            .header("Authorization", "Bearer live-admin-secret")
            .json(&serde_json::json!({ "min_epoch": 3 }))
            .send()
            .await
            .unwrap();
        assert_eq!(tombstone_resp.status(), reqwest::StatusCode::OK);
        let tombstone_json: serde_json::Value = tombstone_resp.json().await.unwrap();
        assert_eq!(tombstone_json["policy"]["suspended"], true);
        assert_eq!(tombstone_json["policy"]["fencing_epoch"], 4);

        let delayed_upsert = http
            .post(format!("{base}/api/admin/tenants"))
            .header("Authorization", "Bearer live-admin-secret")
            .json(&serde_json::json!({
                "tenant_id": "ghost_live",
                "max_bytes": 2048,
                "max_inodes": 10,
                "suspended": false,
                "fencing_epoch": 3
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(delayed_upsert.status(), reqwest::StatusCode::CONFLICT);
    });
}

#[test]
fn adversarial_retry_replay_link_parents_block_grants_fencing_and_hash_only_storage() {
    use curvine_master::master::SuspendTenantRequest;
    use curvine_model::CreateFileOptsBuilder;

    let env = TestEnv::new("adversarial-hardening");
    let raw_tok_a = "rnx_super_secret_plaintext_token_alpha_001";
    let raw_tok_b = "rnx_super_secret_plaintext_token_beta_002";

    env.tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "alpha".to_string(),
            root_prefix: Some("/tenants/alpha".to_string()),
            max_bytes: 2048,
            max_inodes: 4,
            read_only: false,
            suspended: false,
            fencing_epoch: Some(1),
            token: Some(raw_tok_a.to_string()),
        })
        .unwrap();
    env.tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "beta".to_string(),
            root_prefix: Some("/tenants/beta".to_string()),
            max_bytes: 2048,
            max_inodes: 4,
            read_only: false,
            suspended: false,
            fencing_epoch: Some(1),
            token: Some(raw_tok_b.to_string()),
        })
        .unwrap();

    // H3: Raw plaintext tenant tokens must NEVER appear in any on-disk meta_dir file (WAL/SST)!
    let mut meta_files = Vec::new();
    let mut stack = vec![std::path::PathBuf::from(&env.conf.master.meta_dir)];
    while let Some(dir) = stack.pop() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    stack.push(p);
                } else if p.is_file() {
                    meta_files.push(p);
                }
            }
        }
    }
    assert!(!meta_files.is_empty());
    for file in &meta_files {
        let bytes = std::fs::read(file).unwrap();
        assert!(
            !bytes
                .windows(raw_tok_a.len())
                .any(|w| w == raw_tok_a.as_bytes()),
            "plaintext tenant token A leaked into {:?}",
            file
        );
        assert!(
            !bytes
                .windows(raw_tok_b.len())
                .any(|w| w == raw_tok_b.as_bytes()),
            "plaintext tenant token B leaked into {:?}",
            file
        );
    }

    let h_a = env.tenant_handler("alpha");
    let h_b = env.tenant_handler("beta");

    // B2 / BLOCKER #2: Create with req_id = 42, complete 1000 bytes, Delete with SAME req_id = 42,
    // then REPLAY Delete with req_id = 42 -> must NOT double-subtract quota!
    let create_req_42 = Builder::new_rpc(RpcCode::CreateFile)
        .req_id(42)
        .proto_header(CreateFileRequest {
            path: "/tenants/alpha/f1.bin".to_string(),
            opts: ProtoUtils::create_opts_to_pb(CreateFileOptsBuilder::new().build(), "alpha-cli"),
            flags: OpenFlags::new_create().value(),
            first_block_client: None,
        })
        .build();
    let rep_c1 = dispatch(&h_a, &create_req_42);
    assert_rpc_ok(&rep_c1, "alpha create req_id=42");
    let f1_id = rep_c1
        .parse_header::<CreateFileResponse>()
        .unwrap()
        .file_status
        .id;
    assert_rpc_ok(
        &dispatch(
            &h_a,
            &req_complete("/tenants/alpha/f1.bin", Some(f1_id), 1000),
        ),
        "alpha complete f1 1000B",
    );

    // Cross-tenant req_id collision check: beta ALSO uses req_id = 42 -> MUST NOT collide!
    let beta_create_42 = Builder::new_rpc(RpcCode::CreateFile)
        .req_id(42)
        .proto_header(CreateFileRequest {
            path: "/tenants/beta/bf1.bin".to_string(),
            opts: ProtoUtils::create_opts_to_pb(CreateFileOptsBuilder::new().build(), "beta-cli"),
            flags: OpenFlags::new_create().value(),
            first_block_client: None,
        })
        .build();
    assert_rpc_ok(
        &dispatch(&h_b, &beta_create_42),
        "beta create req_id=42 must not collide",
    );
    assert!(env.fs.exists("/tenants/beta/bf1.bin").unwrap());

    // Alpha creates a second file (500B), then deletes f1 with req_id = 42 TWICE.
    let rep_c2 = dispatch(&h_a, &req_create("/tenants/alpha/f2.bin", false));
    assert_rpc_ok(&rep_c2, "alpha create f2");
    let f2_id = rep_c2
        .parse_header::<CreateFileResponse>()
        .unwrap()
        .file_status
        .id;
    assert_rpc_ok(
        &dispatch(
            &h_a,
            &req_complete("/tenants/alpha/f2.bin", Some(f2_id), 500),
        ),
        "alpha complete f2 500B",
    );
    assert_eq!(env.tm.cached_usage("alpha").unwrap().used_bytes, 1500);

    let del_42 = Builder::new_rpc(RpcCode::Delete)
        .req_id(42)
        .proto_header(DeleteRequest {
            path: "/tenants/alpha/f1.bin".to_string(),
            recursive: false,
            skip_trash: Some(false),
            async_delete: Some(true),
        })
        .build();
    assert_rpc_ok(&dispatch(&h_a, &del_42), "alpha delete req_id=42 first");
    assert_eq!(env.tm.cached_usage("alpha").unwrap().used_bytes, 500);
    assert_eq!(env.tm.cached_usage("alpha").unwrap().used_inodes, 1);

    // Replay exact same Delete req_id=42: quota MUST stay 500B / 1 inode (NOT 0)!
    assert_rpc_ok(&dispatch(&h_a, &del_42), "alpha delete req_id=42 replay");
    assert_eq!(env.tm.cached_usage("alpha").unwrap().used_bytes, 500);
    assert_eq!(env.tm.cached_usage("alpha").unwrap().used_inodes, 1);

    // BLOCKER #5: Link auto-creating nested missing parents must count ALL created inodes!
    let deep_link = Builder::new_rpc(RpcCode::Link)
        .req_id(501)
        .proto_header(LinkRequest {
            src_path: "/tenants/alpha/f2.bin".to_string(),
            dst_path: "/tenants/alpha/p1/p2/p3/link.bin".to_string(),
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &deep_link),
        "inode quota exceeded",
        "link nested parents exceeding max_inodes",
    );

    let ok_link = Builder::new_rpc(RpcCode::Link)
        .req_id(502)
        .proto_header(LinkRequest {
            src_path: "/tenants/alpha/f2.bin".to_string(),
            dst_path: "/tenants/alpha/p1/link.bin".to_string(),
        })
        .build();
    assert_rpc_ok(&dispatch(&h_a, &ok_link), "link 2 inodes within cap");
    assert_eq!(env.tm.cached_usage("alpha").unwrap().used_inodes, 3);

    // HIGH #12 & MEDIUM #18: Reject sync_ufs_meta, replicas=255 on SetAttr, and RpcCode::Free!
    let mut ufs_opts = CreateFileOptsBuilder::new().build();
    ufs_opts.sync_ufs_meta = true;
    let ufs_sync_create = Builder::new_rpc(RpcCode::CreateFile)
        .req_id(601)
        .proto_header(CreateFileRequest {
            path: "/tenants/alpha/evil_ufs.bin".to_string(),
            opts: ProtoUtils::create_opts_to_pb(ufs_opts, "alpha-cli"),
            flags: OpenFlags::new_create().value(),
            first_block_client: None,
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &ufs_sync_create),
        "sync_ufs_meta",
        "sync_ufs_meta rejected",
    );

    let bad_replicas_attr = Builder::new_rpc(RpcCode::SetAttr)
        .req_id(602)
        .proto_header(SetAttrRequest {
            path: "/tenants/alpha/f2.bin".to_string(),
            opts: SetAttrOptsProto {
                replicas: Some(255),
                ..Default::default()
            },
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &bad_replicas_attr),
        "replicas",
        "SetAttr replicas=255 rejected",
    );

    let free_req = Builder::new_rpc(RpcCode::Free)
        .req_id(603)
        .proto_header(FreeRequest {
            path: "/tenants/alpha/f2.bin".to_string(),
            recursive: false,
        })
        .build();
    assert_rpc_err_contains(&dispatch(&h_a, &free_req), "forbidden", "Free RPC blocked");

    // BLOCKER #1: Uncommitted block budget reservation & authorize_block isolation.
    let fake_block_id = (f2_id << 24) | 0;
    {
        let lock = env.tm.tenant_lock("alpha");
        let _g = lock.lock();
        let grant = env
            .tm
            .reserve_block_locked("alpha", fake_block_id, 64 * 1024 * 1024)
            .unwrap();
        assert_eq!(grant, 1548);
        let fake_block_2 = (f2_id << 24) | 1;
        assert!(env
            .tm
            .reserve_block_locked("alpha", fake_block_2, 1024)
            .is_err());
    }
    assert_eq!(
        env.tm
            .authorize_block("alpha", fake_block_id, true)
            .unwrap(),
        1548
    );
    assert!(
        env.tm
            .authorize_block("beta", fake_block_id, false)
            .is_err(),
        "cross-tenant block read must be denied"
    );

    // BLOCKER #4: Fencing epoch guards stale suspend rollback & stale reactivation!
    let susp = env
        .tm
        .suspend_tenant_fenced(
            "alpha",
            SuspendTenantRequest {
                expected_epoch: Some(1),
                min_epoch: Some(1),
            },
        )
        .unwrap()
        .unwrap();
    assert!(susp.policy.suspended);
    assert!(susp.policy.fencing_epoch >= 2);
    assert!(env
        .tm
        .authorize_block("alpha", fake_block_id, false)
        .is_err());
    assert!(env
        .tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "alpha".to_string(),
            root_prefix: Some("/tenants/alpha".to_string()),
            max_bytes: 2048,
            max_inodes: 4,
            read_only: false,
            suspended: false,
            fencing_epoch: Some(1),
            token: Some("rnx_stale_reactivation_token".to_string()),
        })
        .is_err());
    let resumed = env.tm.resume_tenant("alpha", None).unwrap().unwrap();
    assert!(resumed.policy.fencing_epoch > 2);
    assert!(env
        .tm
        .suspend_tenant_fenced(
            "alpha",
            SuspendTenantRequest {
                expected_epoch: Some(1),
                min_epoch: None,
            },
        )
        .is_err());

    // L2: Deleting alpha retains files on disk; creating a new tenant on non-empty
    // /tenants/alpha must fail closed so old customer data cannot be inherited!
    assert!(env.tm.delete_tenant("alpha").unwrap());
    assert!(env
        .tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "newcomer".to_string(),
            root_prefix: Some("/tenants/alpha".to_string()),
            max_bytes: 2048,
            max_inodes: 4,
            read_only: false,
            suspended: false,
            fencing_epoch: None,
            token: None,
        })
        .is_err());
}

#[test]
fn round2_adversarial_uncommitted_grants_deadlock_reload_tombstone_and_retry_cleanup() {
    use curvine_master::master::SuspendTenantRequest;
    use curvine_model::{ClientAddress, CommitBlock, ExtendedBlock, StorageInfo, WorkerInfo};

    let env = Arc::new(TestEnv::new("round2-adversarial"));
    let mut worker = WorkerInfo::default();
    worker.address.worker_id = 101;
    worker.storage_map.insert(
        "d1".to_string(),
        StorageInfo {
            capacity: 1024 * 1024 * 1024,
            available: 1024 * 1024 * 1024,
            ..Default::default()
        },
    );
    env.fs.add_test_worker(worker);
    env.tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "alpha".to_string(),
            root_prefix: Some("/tenants/alpha".to_string()),
            max_bytes: 2048,
            max_inodes: 20,
            read_only: false,
            suspended: false,
            fencing_epoch: Some(1),
            token: Some("rnx_r2_alpha_tok".to_string()),
        })
        .unwrap();
    env.tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "beta".to_string(),
            root_prefix: Some("/tenants/beta".to_string()),
            max_bytes: 2048,
            max_inodes: 20,
            read_only: false,
            suspended: false,
            fencing_epoch: Some(1),
            token: Some("rnx_r2_beta_tok".to_string()),
        })
        .unwrap();

    let h_a = env.tenant_handler("alpha");

    // Create two files f1 and f2 inside alpha.
    let rep_f1 = dispatch(&h_a, &req_create("/tenants/alpha/f1.bin", false));
    assert_rpc_ok(&rep_f1, "create f1");
    let f1_id = rep_f1
        .parse_header::<CreateFileResponse>()
        .unwrap()
        .file_status
        .id;

    let rep_f2 = dispatch(&h_a, &req_create("/tenants/alpha/f2.bin", false));
    assert_rpc_ok(&rep_f2, "create f2");
    let f2_id = rep_f2
        .parse_header::<CreateFileResponse>()
        .unwrap()
        .file_status
        .id;

    // Allocate two real uncommitted (len=0) blocks B1 and B2 on f1 in FsDir
    // and grant them 1000 + 500 = 1500 reserved bytes (leaving 548 bytes headroom).
    let b1 = env
        .fs
        .add_block(
            "/tenants/alpha/f1.bin",
            Some(f1_id),
            ClientAddress::default(),
            vec![],
            vec![],
            0,
            None,
        )
        .unwrap();
    let b2 = env
        .fs
        .add_block(
            "/tenants/alpha/f1.bin",
            Some(f1_id),
            ClientAddress::default(),
            vec![],
            vec![],
            0,
            Some(b1.block.clone()),
        )
        .unwrap();
    let b1_id = b1.block.id;
    let b2_id = b2.block.id;
    assert_ne!(b1_id, b2_id);
    {
        let lock = env.tm.tenant_lock("alpha");
        let _g = lock.lock();
        assert_eq!(
            env.tm.reserve_block_locked("alpha", b1_id, 1000).unwrap(),
            1000
        );
        assert_eq!(
            env.tm.reserve_block_locked("alpha", b2_id, 500).unwrap(),
            500
        );
    }
    assert_eq!(env.tm.cached_reserved_bytes("alpha"), Some(1500));

    // HIGH #E: ResizeFile(f2, 1000) and CompleteFile(f2, 1000) MUST BOTH fail
    // because used(0) + reserved(1500) + 1000 = 2500 > max_bytes(2048)!
    let grow_f2 = Builder::new_rpc(RpcCode::ResizeFile)
        .proto_header(FileResizeRequest {
            path: "/tenants/alpha/f2.bin".to_string(),
            inode_id: Some(f2_id),
            opts: ProtoUtils::file_alloc_opts_to_pb(FileAllocOpts::with_truncate(1000)),
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &grow_f2),
        "storage quota exceeded",
        "ResizeFile must account for active reserved_bytes",
    );
    assert_rpc_err_contains(
        &dispatch(
            &h_a,
            &req_complete("/tenants/alpha/f2.bin", Some(f2_id), 1000),
        ),
        "storage quota exceeded",
        "CompleteFile must account for active reserved_bytes",
    );
    // Even forging f1's B1 inside f2's commit_blocks must be ignored!
    let forged_complete = Builder::new_rpc(RpcCode::CompleteFile)
        .proto_header(CompleteFileRequest {
            path: "/tenants/alpha/f2.bin".to_string(),
            inode_id: Some(f2_id),
            len: 1000,
            client_name: "attacker".to_string(),
            commit_blocks: vec![ProtoUtils::commit_block_to_pb(CommitBlock {
                block_id: b1_id,
                block_len: 1000,
                locations: vec![],
            })],
            only_flush: false,
            return_file_blocks: Some(false),
            set_attr_opts: None,
            release_block_id: None,
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &forged_complete),
        "storage quota exceeded",
        "forged cross-inode commit_block must not release other inode's grant",
    );
    assert_eq!(env.tm.cached_reserved_bytes("alpha"), Some(1500));

    // BLOCKER #A (1): AddBlock passing last_block=B1 with empty commit_blocks
    // MUST NOT release B1's grant (nor subtract B1 in headroom check)!
    let add_with_last = Builder::new_rpc(RpcCode::AddBlock)
        .proto_header(AddBlockRequest {
            path: "/tenants/alpha/f1.bin".to_string(),
            inode_id: Some(f1_id),
            commit_blocks: vec![],
            exclude_workers: vec![],
            client_address: ProtoUtils::client_address_to_pb(Default::default()),
            file_len: 0,
            last_block: Some(ProtoUtils::extend_block_to_pb(ExtendedBlock {
                id: b1_id,
                len: 0,
                storage_type: curvine_model::StorageType::Disk,
                file_type: curvine_model::FileType::File,
                alloc_opts: None,
            })),
            ..Default::default()
        })
        .build();
    assert_rpc_ok(
        &dispatch(&h_a, &add_with_last),
        "AddBlock last_block=B1 returns existing B2",
    );
    assert_eq!(
        env.tm.cached_reserved_bytes("alpha"),
        Some(1500),
        "AddBlock with last_block=B1 must NEVER release B1's uncommitted grant"
    );

    // BLOCKER #A (2): CompleteFile(only_flush=true, release_block_id=Some(B1))
    // where B1 is NOT in pre_alloc (so FsDir keeps B1 with len=0) MUST NOT release B1!
    let fake_release = Builder::new_rpc(RpcCode::CompleteFile)
        .proto_header(CompleteFileRequest {
            path: "/tenants/alpha/f1.bin".to_string(),
            inode_id: Some(f1_id),
            len: 0,
            client_name: "attacker".to_string(),
            commit_blocks: vec![],
            only_flush: true,
            return_file_blocks: Some(false),
            set_attr_opts: None,
            release_block_id: Some(b1_id),
        })
        .build();
    assert_rpc_ok(&dispatch(&h_a, &fake_release), "only_flush fake release");
    assert_eq!(
        env.tm.cached_reserved_bytes("alpha"),
        Some(1500),
        "CompleteFile(only_flush=true, release_block_id=B1) must keep B1 grant while B1 stays uncommitted"
    );

    // BLOCKER #A (3): CompleteFile(only_flush=false, len=100, commit_blocks=[B1(100)])
    // releases ONLY committed B1(1000) while preserving lingering uncommitted B2(500)!
    let partial_commit = Builder::new_rpc(RpcCode::CompleteFile)
        .proto_header(CompleteFileRequest {
            path: "/tenants/alpha/f1.bin".to_string(),
            inode_id: Some(f1_id),
            len: 100,
            client_name: "writer".to_string(),
            commit_blocks: vec![ProtoUtils::commit_block_to_pb(CommitBlock {
                block_id: b1_id,
                block_len: 100,
                locations: vec![],
            })],
            only_flush: false,
            return_file_blocks: Some(false),
            set_attr_opts: None,
            release_block_id: None,
        })
        .build();
    assert_rpc_ok(
        &dispatch(&h_a, &partial_commit),
        "commit B1 while B2 lingers",
    );
    assert_eq!(env.tm.cached_usage("alpha").unwrap().used_bytes, 100);
    assert_eq!(
        env.tm.cached_reserved_bytes("alpha"),
        Some(500),
        "lingering uncommitted B2 must retain its 500B grant after CompleteFile"
    );

    // BLOCKER #C: Incremental Raft reload of `beta` MUST NOT wipe `alpha`'s
    // active `reserved_bytes` or `block_grants`!
    env.tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "beta".to_string(),
            root_prefix: Some("/tenants/beta".to_string()),
            max_bytes: 4096,
            max_inodes: 20,
            read_only: false,
            suspended: false,
            fencing_epoch: Some(2),
            token: None,
        })
        .unwrap();
    env.tm.reload_tenant_from_store("beta").unwrap();
    assert_eq!(
        env.tm.cached_reserved_bytes("alpha"),
        Some(500),
        "reloading beta must never clear alpha's reserved_bytes"
    );
    assert_eq!(
        env.tm.authorize_block("alpha", b2_id, true).unwrap(),
        500,
        "reloading beta must never clear alpha's block_grants"
    );

    // BLOCKER #B: Concurrent cross-tenant reserve_block_locked + release_blocks_locked
    // stress test (8+8 threads x 500 iterations) must complete cleanly with zero AB-BA deadlock!
    let mut stress_handles = Vec::new();
    for tid_idx in 0..8usize {
        let env_c = env.clone();
        stress_handles.push(std::thread::spawn(move || {
            for iter in 0..500i64 {
                let bid = (f2_id << 24) | (((tid_idx as i64) + 1) * 1000 + iter);
                let lock = env_c.tm.tenant_lock("alpha");
                let _g = lock.lock();
                let _ = env_c.tm.reserve_block_locked("alpha", bid, 1);
                env_c.tm.release_blocks_locked("alpha", &[bid]);
            }
        }));
    }
    for tid_idx in 0..8usize {
        let env_c = env.clone();
        stress_handles.push(std::thread::spawn(move || {
            for iter in 0..500i64 {
                let bid = ((f2_id + 100) << 24) | (((tid_idx as i64) + 1) * 1000 + iter);
                let lock = env_c.tm.tenant_lock("beta");
                let _g = lock.lock();
                env_c.tm.release_blocks_locked("beta", &[bid]);
                let _ = env_c.tm.reserve_block_locked("beta", bid, 1);
                env_c.tm.release_blocks_locked("beta", &[bid]);
            }
        }));
    }
    for h in stress_handles {
        h.join().unwrap();
    }

    // HIGH #D: Pre-emptive cancellation tombstone blocks delayed upsert_tenant
    // EVEN at a higher fencing_epoch, without creating /tenants/ghost on FsDir!
    let ghost_snap = env
        .tm
        .suspend_tenant_fenced(
            "ghost",
            SuspendTenantRequest {
                expected_epoch: None,
                min_epoch: Some(1),
            },
        )
        .unwrap()
        .expect("fenced suspend with min_epoch must persist tombstone for unknown tenant");
    assert!(ghost_snap.policy.suspended);
    assert_eq!(ghost_snap.policy.fencing_epoch, 2);
    assert!(
        !env.fs.exists("/tenants/ghost").unwrap(),
        "tombstone must not pollute FsDir with empty directory"
    );
    let err_same_epoch = env
        .tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "ghost".to_string(),
            root_prefix: Some("/tenants/ghost".to_string()),
            max_bytes: 2048,
            max_inodes: 10,
            read_only: false,
            suspended: false,
            fencing_epoch: Some(1),
            token: Some("rnx_ghost_delayed_1".to_string()),
        })
        .err()
        .expect("delayed upsert at epoch 1 must be rejected by tombstone");
    assert!(
        err_same_epoch.to_string().contains("fencing_conflict:"),
        "expected fencing_conflict error, got: {err_same_epoch}"
    );
    let err_higher_epoch = env
        .tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "ghost".to_string(),
            root_prefix: Some("/tenants/ghost".to_string()),
            max_bytes: 2048,
            max_inodes: 10,
            read_only: false,
            suspended: false,
            fencing_epoch: Some(99),
            token: Some("rnx_ghost_delayed_99".to_string()),
        })
        .err()
        .expect("delayed upsert at epoch 99 must be rejected by tombstone");
    assert!(
        err_higher_epoch.to_string().contains("fencing_conflict:"),
        "upsert_tenant must never clear suspended tombstone even with higher epoch, got: {err_higher_epoch}"
    );

    // HIGH #F / L2: Validation errors in SetAttr, Symlink, and Link must mark
    // FsRetryCache as Failed rather than leaving req_id wedged in Init!
    let bad_set_attr = Builder::new_rpc(RpcCode::SetAttr)
        .req_id(8801)
        .proto_header(SetAttrRequest {
            path: "/tenants/alpha/f2.bin".to_string(),
            opts: SetAttrOptsProto {
                replicas: Some(255),
                ..Default::default()
            },
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &bad_set_attr),
        "replicas",
        "SetAttr 1st fail",
    );
    let good_set_attr_same_id = Builder::new_rpc(RpcCode::SetAttr)
        .req_id(8801)
        .proto_header(SetAttrRequest {
            path: "/tenants/alpha/f2.bin".to_string(),
            opts: SetAttrOptsProto {
                mode: Some(0o640),
                ..Default::default()
            },
        })
        .build();
    assert_rpc_ok(
        &dispatch(&h_a, &good_set_attr_same_id),
        "SetAttr retry with same req_id must not be stuck in Init",
    );

    let bad_symlink = Builder::new_rpc(RpcCode::Symlink)
        .req_id(8802)
        .proto_header(SymlinkRequest {
            target: "../beta/secret".to_string(),
            link: "/tenants/alpha/sym_ok".to_string(),
            force: false,
            mode: 0o777,
            owner: None,
            group: None,
        })
        .build();
    assert_rpc_err_contains(
        &dispatch(&h_a, &bad_symlink),
        "forbidden",
        "Symlink 1st fail",
    );
    let good_symlink_same_id = Builder::new_rpc(RpcCode::Symlink)
        .req_id(8802)
        .proto_header(SymlinkRequest {
            target: "/tenants/alpha/f2.bin".to_string(),
            link: "/tenants/alpha/sym_ok".to_string(),
            force: false,
            mode: 0o777,
            owner: None,
            group: None,
        })
        .build();
    assert_rpc_ok(
        &dispatch(&h_a, &good_symlink_same_id),
        "Symlink retry with same req_id must not be stuck in Init",
    );

    let bad_link = Builder::new_rpc(RpcCode::Link)
        .req_id(8803)
        .proto_header(LinkRequest {
            src_path: "/tenants/alpha/sym_ok".to_string(),
            dst_path: "/tenants/alpha/hardlink_ok".to_string(),
        })
        .build();
    assert_rpc_err_contains(&dispatch(&h_a, &bad_link), "forbidden", "Link 1st fail");
    let good_link_same_id = Builder::new_rpc(RpcCode::Link)
        .req_id(8803)
        .proto_header(LinkRequest {
            src_path: "/tenants/alpha/f2.bin".to_string(),
            dst_path: "/tenants/alpha/hardlink_ok".to_string(),
        })
        .build();
    assert_rpc_ok(
        &dispatch(&h_a, &good_link_same_id),
        "Link retry with same req_id must not be stuck in Init",
    );
}

#[test]
fn rename_exchange_and_hardlink_renames_preserve_quota_and_uncommitted_grants() {
    use curvine_model::{ClientAddress, RenameFlags, StorageInfo, WorkerInfo};

    let env = TestEnv::new("rename-quota-hardening");
    let mut worker = WorkerInfo::default();
    worker.address.worker_id = 202;
    worker.storage_map.insert(
        "d1".to_string(),
        StorageInfo {
            capacity: 1024 * 1024 * 1024,
            available: 1024 * 1024 * 1024,
            ..Default::default()
        },
    );
    env.fs.add_test_worker(worker);

    env.tm
        .upsert_tenant(UpsertTenantRequest {
            tenant_id: "ren".to_string(),
            root_prefix: Some("/tenants/ren".to_string()),
            max_bytes: 4096,
            max_inodes: 30,
            read_only: false,
            suspended: false,
            fencing_epoch: Some(1),
            token: Some("rnx_ren_tok".to_string()),
        })
        .unwrap();
    let h = env.tenant_handler("ren");

    // Create `empty` (0B) and `big` (1000B committed + 500B uncommitted block grant).
    let r_empty = dispatch(&h, &req_create("/tenants/ren/empty.bin", false));
    assert_rpc_ok(&r_empty, "create empty");
    let r_big = dispatch(&h, &req_create("/tenants/ren/big.bin", false));
    assert_rpc_ok(&r_big, "create big");
    let big_id = r_big
        .parse_header::<CreateFileResponse>()
        .unwrap()
        .file_status
        .id;
    assert_rpc_ok(
        &dispatch(
            &h,
            &req_complete("/tenants/ren/big.bin", Some(big_id), 1000),
        ),
        "complete big 1000B",
    );
    let big_blk = env
        .fs
        .add_block(
            "/tenants/ren/big.bin",
            Some(big_id),
            ClientAddress::default(),
            vec![],
            vec![],
            1000,
            None,
        )
        .unwrap();
    {
        let lock = env.tm.tenant_lock("ren");
        let _g = lock.lock();
        assert_eq!(
            env.tm
                .reserve_block_locked("ren", big_blk.block.id, 500)
                .unwrap(),
            500
        );
    }

    // Create two directories (`dir_empty` and `dir_full` with a 600B file inside).
    assert_rpc_ok(
        &dispatch(&h, &req_mkdir("/tenants/ren/dir_empty", false)),
        "mkdir dir_empty",
    );
    assert_rpc_ok(
        &dispatch(&h, &req_mkdir("/tenants/ren/dir_full", false)),
        "mkdir dir_full",
    );
    let r_df = dispatch(&h, &req_create("/tenants/ren/dir_full/nested.bin", false));
    assert_rpc_ok(&r_df, "create nested");
    let nested_id = r_df
        .parse_header::<CreateFileResponse>()
        .unwrap()
        .file_status
        .id;
    assert_rpc_ok(
        &dispatch(
            &h,
            &req_complete("/tenants/ren/dir_full/nested.bin", Some(nested_id), 600),
        ),
        "complete nested 600B",
    );

    let baseline_usage = env.tm.cached_usage("ren").unwrap();
    assert_eq!(baseline_usage.used_bytes, 1600);
    assert_eq!(baseline_usage.used_inodes, 5);
    assert_eq!(env.tm.cached_reserved_bytes("ren"), Some(500));

    // 1. Attack: RENAME_EXCHANGE on files (`empty.bin` <-> `big.bin`) MUST keep
    //    used_bytes, used_inodes, and reserved_bytes 100% intact!
    let exch_files = Builder::new_rpc(RpcCode::Rename)
        .req_id(9001)
        .proto_header(RenameRequest {
            src: "/tenants/ren/empty.bin".to_string(),
            dst: "/tenants/ren/big.bin".to_string(),
            flags: RenameFlags::EXCHANGE.value(),
        })
        .build();
    assert_rpc_ok(&dispatch(&h, &exch_files), "RENAME_EXCHANGE files");
    let u1 = env.tm.cached_usage("ren").unwrap();
    assert_eq!(
        u1.used_bytes, 1600,
        "RENAME_EXCHANGE must not subtract bytes"
    );
    assert_eq!(
        u1.used_inodes, 5,
        "RENAME_EXCHANGE must not subtract inodes"
    );
    assert_eq!(
        env.tm.cached_reserved_bytes("ren"),
        Some(500),
        "RENAME_EXCHANGE must not wipe uncommitted block grants"
    );

    // 2. Attack: RENAME_EXCHANGE on directories (`dir_empty` <-> `dir_full`) MUST keep
    //    used_bytes, used_inodes, and reserved_bytes 100% intact!
    let exch_dirs = Builder::new_rpc(RpcCode::Rename)
        .req_id(9002)
        .proto_header(RenameRequest {
            src: "/tenants/ren/dir_empty".to_string(),
            dst: "/tenants/ren/dir_full".to_string(),
            flags: RenameFlags::EXCHANGE.value(),
        })
        .build();
    assert_rpc_ok(&dispatch(&h, &exch_dirs), "RENAME_EXCHANGE dirs");
    let u2 = env.tm.cached_usage("ren").unwrap();
    assert_eq!(u2.used_bytes, 1600);
    assert_eq!(u2.used_inodes, 5);
    assert_eq!(env.tm.cached_reserved_bytes("ren"), Some(500));

    // 3. Attack: Hard-link `empty.bin` (which now holds `big`'s inode!) -> `hl.bin`,
    //    then Rename(`empty.bin`, `hl.bin`) (same-inode POSIX no-op) MUST NOT wipe
    //    committed bytes, inodes, or the 500B uncommitted block grant!
    let mk_hl = Builder::new_rpc(RpcCode::Link)
        .req_id(9003)
        .proto_header(LinkRequest {
            src_path: "/tenants/ren/empty.bin".to_string(),
            dst_path: "/tenants/ren/hl.bin".to_string(),
        })
        .build();
    assert_rpc_ok(&dispatch(&h, &mk_hl), "link empty.bin -> hl.bin");
    assert_eq!(env.tm.cached_usage("ren").unwrap().used_inodes, 6);

    let same_inode_ren = Builder::new_rpc(RpcCode::Rename)
        .req_id(9004)
        .proto_header(RenameRequest {
            src: "/tenants/ren/empty.bin".to_string(),
            dst: "/tenants/ren/hl.bin".to_string(),
            flags: 0,
        })
        .build();
    assert_rpc_ok(
        &dispatch(&h, &same_inode_ren),
        "same-inode hard-link rename",
    );
    let u3 = env.tm.cached_usage("ren").unwrap();
    assert_eq!(u3.used_bytes, 1600);
    assert_eq!(u3.used_inodes, 6);
    assert_eq!(
        env.tm.cached_reserved_bytes("ren"),
        Some(500),
        "same-inode hard-link rename must not wipe uncommitted block grant"
    );

    // 4. Attack: Overwrite `hl.bin` (nlink == 2, still linked via `empty.bin`) with
    //    a distinct file `big.bin` (which now holds the 0B file). `empty.bin` is still
    //    alive, so its 1000B committed bytes AND 500B uncommitted grant MUST remain intact,
    //    while `used_inodes` drops from 6 -> 5!
    let overwrite_hl = Builder::new_rpc(RpcCode::Rename)
        .req_id(9005)
        .proto_header(RenameRequest {
            src: "/tenants/ren/big.bin".to_string(),
            dst: "/tenants/ren/hl.bin".to_string(),
            flags: 0,
        })
        .build();
    assert_rpc_ok(&dispatch(&h, &overwrite_hl), "overwrite hard-linked dst");
    let u4 = env.tm.cached_usage("ren").unwrap();
    assert_eq!(u4.used_bytes, 1600);
    assert_eq!(u4.used_inodes, 5);
    assert_eq!(
        env.tm.cached_reserved_bytes("ren"),
        Some(500),
        "overwriting one hard link must preserve uncommitted grant while sibling link lives"
    );

    // 5. Normal overwrite of the LAST remaining link (`empty.bin`, nlink == 1) by `hl.bin` (0B):
    //    now `big_id` is truly unlinked (nlink == 0), so its 1000B bytes, 1 inode, AND 500B
    //    uncommitted block grant MUST be cleanly reclaimed!
    let overwrite_last = Builder::new_rpc(RpcCode::Rename)
        .req_id(9006)
        .proto_header(RenameRequest {
            src: "/tenants/ren/hl.bin".to_string(),
            dst: "/tenants/ren/empty.bin".to_string(),
            flags: 0,
        })
        .build();
    assert_rpc_ok(&dispatch(&h, &overwrite_last), "overwrite last link");
    let u5 = env.tm.cached_usage("ren").unwrap();
    assert_eq!(u5.used_bytes, 600);
    assert_eq!(u5.used_inodes, 4);
    assert_eq!(env.tm.cached_reserved_bytes("ren"), Some(0));
    let reconciled = env.tm.get_tenant_reconciled("ren").unwrap().unwrap();
    assert_eq!(reconciled.usage.used_bytes, 600);
    assert_eq!(reconciled.usage.used_inodes, 4);
}
