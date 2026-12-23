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

use curvine_net::net::{AuthRole, NetUtils};
use curvine_rpc::security::{
    build_tls_connector, tls_server_name, AuthPrincipal, AuthRegistry, ClientTlsConf, ServerTlsConf,
};
use curvine_rpc::server::ServerConf;
use curvine_runtime::runtime::{RpcRuntime, Runtime};
use curvine_web::router::TestHandler;
use curvine_web::server::{WebHandlerService, WebServer};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

struct SimpleService;

impl WebHandlerService for SimpleService {
    type Item = TestHandler;

    fn get_handler(&self) -> Self::Item {
        TestHandler
    }
}

async fn send_raw_http<S>(stream: &mut S, request: &str) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).to_string()
}

struct TempCerts {
    dir: PathBuf,
    ca_cert: String,
    server_cert: String,
    server_key: String,
}

impl Drop for TempCerts {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn generate_web_certs() -> TempCerts {
    let dir = std::env::temp_dir().join(format!(
        "runix-web-tls-{}-{}",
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
    std::fs::write(
        &server_ext,
        "subjectAltName=IP:127.0.0.1,DNS:localhost\nextendedKeyUsage=serverAuth\n",
    )
    .unwrap();

    for args in [
        vec![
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
            "/CN=RunixWebCA",
        ],
        vec![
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
        ],
        vec![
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
        ],
    ] {
        let out = Command::new("openssl").args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "openssl failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    TempCerts {
        dir,
        ca_cert: ca_cert.to_string_lossy().to_string(),
        server_cert: server_cert.to_string_lossy().to_string(),
        server_key: server_key.to_string_lossy().to_string(),
    }
}

#[test]
fn web_server_enforces_token_auth_and_allows_healthz() {
    let rt = Arc::new(Runtime::new("web-auth-test", 2, 2));
    let port = NetUtils::get_available_port();
    let mut conf = ServerConf::with_hostname("127.0.0.1", port);
    conf.name = "web-auth-test".to_string();
    conf.io_threads = 1;
    conf.worker_threads = 1;
    conf.auth = AuthRegistry::enabled(vec![AuthPrincipal {
        principal: "admin".to_string(),
        token: "web-admin-secret".to_string(),
        role: AuthRole::Admin,
        tenant_id: None,
    }]);

    let server = WebServer::with_rt(rt.clone(), conf, SimpleService);
    let mut listener = server.start();

    rt.block_on(async {
        listener.wait_running().await.unwrap();
        let addr = format!("127.0.0.1:{port}");

        // 1. /healthz works without authentication.
        let mut s = TcpStream::connect(&addr).await.unwrap();
        let resp = send_raw_http(
            &mut s,
            &format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");

        // 2. Unauthenticated request returns 401.
        let mut s = TcpStream::connect(&addr).await.unwrap();
        let resp = send_raw_http(
            &mut s,
            &format!("GET /hello HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 401"), "resp={resp}");
        assert!(resp.to_ascii_lowercase().contains("www-authenticate: bearer"));

        // 3. Invalid Authorization header does NOT fall back to X-Runix-Token.
        let mut s = TcpStream::connect(&addr).await.unwrap();
        let resp = send_raw_http(
            &mut s,
            &format!(
                "GET /hello HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer wrong\r\nX-Runix-Token: web-admin-secret\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 401"), "resp={resp}");

        // 4. Valid Bearer token succeeds.
        let mut s = TcpStream::connect(&addr).await.unwrap();
        let resp = send_raw_http(
            &mut s,
            &format!(
                "GET /hello HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer web-admin-secret\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
        assert!(resp.contains("Hello, World!"), "resp={resp}");

        // 5. Valid X-Runix-Token succeeds when Authorization is omitted.
        let mut s = TcpStream::connect(&addr).await.unwrap();
        let resp = send_raw_http(
            &mut s,
            &format!(
                "GET /hello HTTP/1.1\r\nHost: {addr}\r\nX-Runix-Token: web-admin-secret\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
        assert!(resp.contains("Hello, World!"), "resp={resp}");
    });
}

#[test]
fn web_server_serves_https_with_auth() {
    let certs = generate_web_certs();
    let rt = Arc::new(Runtime::new("web-https-test", 2, 2));
    let port = NetUtils::get_available_port();
    let mut conf = ServerConf::with_hostname("127.0.0.1", port);
    conf.name = "web-https-test".to_string();
    conf.io_threads = 1;
    conf.worker_threads = 1;
    conf.auth = AuthRegistry::enabled(vec![AuthPrincipal {
        principal: "admin".to_string(),
        token: "https-secret".to_string(),
        role: AuthRole::Admin,
        tenant_id: None,
    }]);
    conf.tls = Some(ServerTlsConf {
        cert_path: certs.server_cert.clone(),
        key_path: certs.server_key.clone(),
        ca_path: None,
        require_client_cert: false,
    });

    let server = WebServer::with_rt(rt.clone(), conf, SimpleService);
    let mut listener = server.start();

    rt.block_on(async {
        listener.wait_running().await.unwrap();
        let addr = format!("127.0.0.1:{port}");
        let connector = build_tls_connector(&ClientTlsConf {
            ca_path: certs.ca_cert.clone(),
            server_name: Some("localhost".to_string()),
            client_cert_path: None,
            client_key_path: None,
        })
        .unwrap();

        // 1. HTTPS without token -> 401.
        let tcp = TcpStream::connect(&addr).await.unwrap();
        let mut tls = connector
            .connect(tls_server_name("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let resp = send_raw_http(
            &mut tls,
            &format!("GET /hello HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 401"), "resp={resp}");

        // 2. HTTPS with valid Bearer token -> 200.
        let tcp = TcpStream::connect(&addr).await.unwrap();
        let mut tls = connector
            .connect(tls_server_name("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let resp = send_raw_http(
            &mut tls,
            &format!(
                "GET /hello HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer https-secret\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "resp={resp}");
        assert!(resp.contains("Hello, World!"), "resp={resp}");
    });
}
