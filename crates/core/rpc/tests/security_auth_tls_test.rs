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

use bytes::BytesMut;
use curvine_core_error::{CommonErrorExt, CommonResultExt};
use curvine_io::DataSlice;
use curvine_net::net::{AuthIdentity, AuthRole, ConnState, InetAddr};
use curvine_rpc::client::{ClientConf, ClientFactory};
use curvine_rpc::handler::{HandlerService, MessageHandler};
use curvine_rpc::message::{Builder, Message};
use curvine_rpc::security::{AuthPrincipal, AuthRegistry, ClientTlsConf, ServerTlsConf};
use curvine_rpc::server::{RpcServer, ServerConf};
use curvine_runtime::runtime::{RpcRuntime, Runtime};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone)]
struct IdentityEchoService {
    seen: Arc<Mutex<Vec<Option<AuthIdentity>>>>,
}

struct IdentityEchoHandler {
    identity: Option<AuthIdentity>,
}

impl MessageHandler for IdentityEchoHandler {
    type Error = CommonErrorExt;

    fn handle(&self, message: &Message) -> CommonResultExt<Message> {
        let label = match &self.identity {
            Some(id) => format!(
                "{}:{:?}:{}",
                id.principal,
                id.role,
                id.tenant_id.as_deref().unwrap_or("")
            ),
            None => "anonymous".to_string(),
        };
        Ok(Builder::success(message)
            .data(DataSlice::Buffer(BytesMut::from(label.as_bytes())))
            .build())
    }
}

impl HandlerService for IdentityEchoService {
    type Item = IdentityEchoHandler;

    fn has_conn_state(&self) -> bool {
        true
    }

    fn get_message_handler(&self, conn_info: Option<ConnState>) -> Self::Item {
        let identity = conn_info.and_then(|c| c.auth_identity().cloned());
        self.seen.lock().unwrap().push(identity.clone());
        IdentityEchoHandler { identity }
    }
}

struct TempPki {
    dir: PathBuf,
    ca_cert: String,
    server_cert: String,
    server_key: String,
    client_cert: String,
    client_key: String,
}

impl Drop for TempPki {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn run_openssl(args: &[&str]) {
    let output = Command::new("openssl")
        .args(args)
        .output()
        .expect("openssl CLI must be available for TLS tests");
    assert!(
        output.status.success(),
        "openssl {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn generate_temp_pki(tag: &str) -> TempPki {
    let dir = std::env::temp_dir().join(format!(
        "runix-rpc-pki-{tag}-{}-{}",
        std::process::id(),
        curvine_runtime::common::Utils::rand_str(6)
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let ca_key = dir.join("ca.key");
    let ca_cert = dir.join("ca.crt");
    let server_key = dir.join("server.key");
    let server_csr = dir.join("server.csr");
    let server_ext = dir.join("server.ext");
    let server_cert = dir.join("server.crt");
    let client_key = dir.join("client.key");
    let client_csr = dir.join("client.csr");
    let client_ext = dir.join("client.ext");
    let client_cert = dir.join("client.crt");

    std::fs::write(
        &server_ext,
        "subjectAltName=IP:127.0.0.1,DNS:localhost\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();
    std::fs::write(&client_ext, "extendedKeyUsage=clientAuth\n").unwrap();

    run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        ca_key.to_str().unwrap(),
        "-out",
        ca_cert.to_str().unwrap(),
        "-days",
        "1",
        "-subj",
        "/CN=RunixTestCA",
    ]);
    run_openssl(&[
        "req",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        server_key.to_str().unwrap(),
        "-out",
        server_csr.to_str().unwrap(),
        "-subj",
        "/CN=localhost",
    ]);
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        server_csr.to_str().unwrap(),
        "-CA",
        ca_cert.to_str().unwrap(),
        "-CAkey",
        ca_key.to_str().unwrap(),
        "-CAcreateserial",
        "-out",
        server_cert.to_str().unwrap(),
        "-days",
        "1",
        "-extfile",
        server_ext.to_str().unwrap(),
    ]);
    run_openssl(&[
        "req",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-keyout",
        client_key.to_str().unwrap(),
        "-out",
        client_csr.to_str().unwrap(),
        "-subj",
        "/CN=runix-client",
    ]);
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        client_csr.to_str().unwrap(),
        "-CA",
        ca_cert.to_str().unwrap(),
        "-CAkey",
        ca_key.to_str().unwrap(),
        "-CAcreateserial",
        "-out",
        client_cert.to_str().unwrap(),
        "-days",
        "1",
        "-extfile",
        client_ext.to_str().unwrap(),
    ]);

    TempPki {
        dir,
        ca_cert: ca_cert.to_string_lossy().to_string(),
        server_cert: server_cert.to_string_lossy().to_string(),
        server_key: server_key.to_string_lossy().to_string(),
        client_cert: client_cert.to_string_lossy().to_string(),
        client_key: client_key.to_string_lossy().to_string(),
    }
}

fn fast_client_conf(token: Option<&str>, tls: Option<ClientTlsConf>) -> ClientConf {
    ClientConf {
        io_threads: 1,
        worker_threads: 1,
        conn_timeout_ms: 2_000,
        rpc_timeout_ms: 2_000,
        conn_retry_max_duration_ms: 200,
        io_retry_max_duration_ms: 200,
        auth_token: token.map(ToString::to_string),
        tls,
        ..Default::default()
    }
}

#[test]
fn rpc_auth_enforces_token_and_propagates_identity_and_revocation() {
    let rt = Arc::new(Runtime::new("rpc-auth-test", 2, 2));
    let auth = AuthRegistry::enabled(vec![
        AuthPrincipal {
            principal: "admin".to_string(),
            token: "admin-secret-token".to_string(),
            role: AuthRole::Admin,
            tenant_id: None,
        },
        AuthPrincipal {
            principal: "tenant-alpha".to_string(),
            token: "tenant-alpha-token".to_string(),
            role: AuthRole::Tenant,
            tenant_id: Some("alpha".to_string()),
        },
    ]);

    let mut conf = ServerConf::with_hostname(
        "127.0.0.1",
        curvine_net::net::NetUtils::get_available_port(),
    );
    conf.io_threads = 1;
    conf.worker_threads = 1;
    conf.auth = auth.clone();
    let addr = InetAddr::new("127.0.0.1", conf.port);

    let service = IdentityEchoService {
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let server = RpcServer::with_rt(rt.clone(), conf, service);
    let stop = server.stop_handle();
    let mut state = server.start();

    rt.block_on(async {
        state.wait_running().await.unwrap();

        // 1. Missing token is rejected (connection handshake fails).
        let unauth_factory = ClientFactory::with_rt(fast_client_conf(None, None), rt.clone());
        let unauth_res = async {
            let client = unauth_factory.create_raw(&addr).await?;
            client.rpc(Builder::new_rpc(1i8).build()).await
        }
        .await;
        assert!(
            unauth_res.is_err(),
            "unauthenticated RPC client must be rejected"
        );

        // 2. Wrong token is rejected during handshake.
        let wrong_factory =
            ClientFactory::with_rt(fast_client_conf(Some("wrong-token"), None), rt.clone());
        assert!(
            wrong_factory.create_raw(&addr).await.is_err(),
            "wrong token must be rejected during auth handshake"
        );

        // 3. Valid admin token succeeds and propagates Admin identity.
        let admin_factory = ClientFactory::with_rt(
            fast_client_conf(Some("admin-secret-token"), None),
            rt.clone(),
        );
        let admin_client = admin_factory.create_raw(&addr).await.unwrap();
        let resp = admin_client
            .rpc(Builder::new_rpc(1i8).build())
            .await
            .unwrap();
        assert_eq!(resp.data.as_slice(), b"admin:Admin:");

        // 4. Valid tenant token succeeds and propagates Tenant identity.
        let tenant_factory = ClientFactory::with_rt(
            fast_client_conf(Some("tenant-alpha-token"), None),
            rt.clone(),
        );
        let tenant_client = tenant_factory.create_raw(&addr).await.unwrap();
        let resp = tenant_client
            .rpc(Builder::new_rpc(1i8).build())
            .await
            .unwrap();
        assert_eq!(resp.data.as_slice(), b"tenant-alpha:Tenant:alpha");

        // 5. Live revocation immediately blocks new connections without restart.
        assert_eq!(auth.revoke_tenant("alpha").unwrap(), 1);
        assert!(
            tenant_factory.create_raw(&addr).await.is_err(),
            "revoked tenant token must be rejected immediately"
        );

        stop.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(2), state.wait_stop()).await;
    });
}

#[test]
fn rpc_tls_and_mtls_roundtrip_and_reject_invalid_peers() {
    let pki = generate_temp_pki("mtls");
    let rt = Arc::new(Runtime::new("rpc-tls-test", 2, 2));
    let auth = AuthRegistry::enabled(vec![AuthPrincipal {
        principal: "admin".to_string(),
        token: "tls-admin-token".to_string(),
        role: AuthRole::Admin,
        tenant_id: None,
    }]);

    let mut conf = ServerConf::with_hostname(
        "127.0.0.1",
        curvine_net::net::NetUtils::get_available_port(),
    );
    conf.io_threads = 1;
    conf.worker_threads = 1;
    conf.auth = auth;
    conf.tls = Some(ServerTlsConf {
        cert_path: pki.server_cert.clone(),
        key_path: pki.server_key.clone(),
        ca_path: Some(pki.ca_cert.clone()),
        require_client_cert: true,
    });
    let addr = InetAddr::new("127.0.0.1", conf.port);

    let service = IdentityEchoService {
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let server = RpcServer::with_rt(rt.clone(), conf, service);
    let stop = server.stop_handle();
    let mut state = server.start();

    rt.block_on(async {
        state.wait_running().await.unwrap();

        // 1. Plain TCP client rejected by TLS server.
        let plain_factory =
            ClientFactory::with_rt(fast_client_conf(Some("tls-admin-token"), None), rt.clone());
        assert!(
            plain_factory.create_raw(&addr).await.is_err(),
            "plain TCP client must fail against TLS server"
        );

        // 2. TLS client without client cert rejected by mTLS server.
        let tls_no_client_cert = ClientFactory::with_rt(
            fast_client_conf(
                Some("tls-admin-token"),
                Some(ClientTlsConf {
                    ca_path: pki.ca_cert.clone(),
                    server_name: Some("localhost".to_string()),
                    client_cert_path: None,
                    client_key_path: None,
                }),
            ),
            rt.clone(),
        );
        let no_cert_res = async {
            let client = tls_no_client_cert.create_raw(&addr).await?;
            client.rpc(Builder::new_rpc(1i8).build()).await
        }
        .await;
        assert!(
            no_cert_res.is_err(),
            "TLS client without client cert must be rejected when require_client_cert=true"
        );

        // 3. Valid mTLS client cert + valid token succeeds!
        let mtls_factory = ClientFactory::with_rt(
            fast_client_conf(
                Some("tls-admin-token"),
                Some(ClientTlsConf {
                    ca_path: pki.ca_cert.clone(),
                    server_name: Some("localhost".to_string()),
                    client_cert_path: Some(pki.client_cert.clone()),
                    client_key_path: Some(pki.client_key.clone()),
                }),
            ),
            rt.clone(),
        );
        let client = mtls_factory.create_raw(&addr).await.unwrap();
        let resp = client.rpc(Builder::new_rpc(1i8).build()).await.unwrap();
        assert_eq!(resp.data.as_slice(), b"admin:Admin:");

        // 4. Valid mTLS cert + wrong token is still rejected.
        let bad_token_mtls = ClientFactory::with_rt(
            fast_client_conf(
                Some("wrong-token"),
                Some(ClientTlsConf {
                    ca_path: pki.ca_cert.clone(),
                    server_name: Some("localhost".to_string()),
                    client_cert_path: Some(pki.client_cert.clone()),
                    client_key_path: Some(pki.client_key.clone()),
                }),
            ),
            rt.clone(),
        );
        assert!(
            bad_token_mtls.create_raw(&addr).await.is_err(),
            "mTLS with wrong token must be rejected"
        );

        stop.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(2), state.wait_stop()).await;
    });
}

#[test]
fn rpc_tls_large_frame_backpressure_flushes_without_deadlock_and_registry_rejects_duplicates() {
    // H3 / M3: duplicate token rejection & strict disabled flag.
    let disabled = AuthRegistry::disabled();
    assert!(!disabled.is_enabled());
    disabled
        .upsert_principal(AuthPrincipal {
            principal: "p1".to_string(),
            token: "tok-1".to_string(),
            role: AuthRole::Admin,
            tenant_id: None,
        })
        .unwrap();
    assert!(
        !disabled.is_enabled(),
        "AuthRegistry::disabled() must never flip to enabled on principal insert"
    );
    assert!(
        disabled
            .upsert_principal(AuthPrincipal {
                principal: "p2".to_string(),
                token: "tok-1".to_string(),
                role: AuthRole::Worker,
                tenant_id: None,
            })
            .is_err(),
        "duplicate token across different principals must be rejected"
    );

    // B4: Multi-MiB concurrent RPC frames over tokio_rustls::TlsStream must flush
    // completely under TCP backpressure without timing out.
    let pki = generate_temp_pki("tls-flush");
    let rt = Arc::new(Runtime::new("rpc-tls-flush", 2, 2));
    let auth = AuthRegistry::enabled(vec![AuthPrincipal {
        principal: "admin".to_string(),
        token: "flush-token".to_string(),
        role: AuthRole::Admin,
        tenant_id: None,
    }]);
    let mut conf = ServerConf::with_hostname(
        "127.0.0.1",
        curvine_net::net::NetUtils::get_available_port(),
    );
    conf.io_threads = 2;
    conf.worker_threads = 2;
    conf.auth = auth;
    conf.tls = Some(ServerTlsConf {
        cert_path: pki.server_cert.clone(),
        key_path: pki.server_key.clone(),
        ca_path: None,
        require_client_cert: false,
    });
    let addr = InetAddr::new("127.0.0.1", conf.port);
    let server = RpcServer::with_rt(
        rt.clone(),
        conf,
        IdentityEchoService {
            seen: Arc::new(Mutex::new(Vec::new())),
        },
    );
    let stop = server.stop_handle();
    let mut state = server.start();

    rt.block_on(async {
        state.wait_running().await.unwrap();
        let factory = ClientFactory::with_rt(
            fast_client_conf(
                Some("flush-token"),
                Some(ClientTlsConf {
                    ca_path: pki.ca_cert.clone(),
                    server_name: Some("localhost".to_string()),
                    client_cert_path: None,
                    client_key_path: None,
                }),
            ),
            rt.clone(),
        );
        let client = factory.create_raw(&addr).await.unwrap();
        let payload = bytes::Bytes::from(vec![0x5au8; 2 * 1024 * 1024]);
        for seq in 0..8 {
            let msg = Builder::new_rpc(1i8)
                .req_id(1000 + seq)
                .data(curvine_io::DataSlice::Bytes(payload.clone()))
                .build();
            let resp = client
                .rpc(msg)
                .await
                .expect("large TLS frame must not stall");
            assert_eq!(resp.data.as_slice(), b"admin:Admin:");
        }
        stop.notify_one();
        let _ = tokio::time::timeout(Duration::from_secs(2), state.wait_stop()).await;
    });
}
