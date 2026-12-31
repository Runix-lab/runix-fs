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

// Modification notice: Runix Lab added constant-time Bearer/X-Runix-Token
// authentication middleware, /healthz probe route, and optional rustls HTTPS
// serving to WebServer, 2026-12-23.
use std::env;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::error_handling::HandleErrorLayer;
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::Json;
use curvine_core_error::CommonResult;
use curvine_net::net::{AuthIdentity, AuthRole, InetAddr, NetUtils};
use curvine_rpc::security::{build_tls_acceptor, AuthRegistry};
use curvine_rpc::server::{ServerConf, ServerMonitor, ServerStateListener};
use curvine_runtime::runtime::{RpcRuntime, Runtime};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto::Builder as AutoHttpBuilder;
use hyper_util::service::TowerToHyperService;
use log::{error, info, warn};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tower::ServiceBuilder;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;

use crate::router::{RouterHandler, TestHandler};

const WEBUI_DIR: &str = "webui";
const WEB_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WEB_HTTP_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const WEB_MAX_CONCURRENT_TLS_CONNS: usize = 1024;

/// Enforce `AuthRole::Admin` whenever `web_auth_middleware` authenticated a
/// request. When authentication is disabled (legacy dev mode), no
/// `AuthIdentity` is inserted into request extensions and requests pass
/// through unchanged.
pub async fn require_admin_when_authenticated(req: Request, next: Next) -> Response {
    if let Some(identity) = req.extensions().get::<AuthIdentity>() {
        if identity.role != AuthRole::Admin {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": "forbidden",
                    "message": "admin role required"
                })),
            )
                .into_response();
        }
    }
    next.run(req).await
}

fn extract_web_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    if let Some(auth_val) = headers.get(header::AUTHORIZATION) {
        let raw = auth_val.to_str().ok()?.trim();
        if raw.len() > 7 && raw[..7].eq_ignore_ascii_case("bearer ") {
            let token = raw[7..].trim();
            return (!token.is_empty()).then_some(token);
        }
        return None;
    }
    if let Some(runix_val) = headers.get("x-runix-token") {
        let token = runix_val.to_str().ok()?.trim();
        return (!token.is_empty()).then_some(token);
    }
    None
}

async fn web_auth_middleware(
    State(auth): State<AuthRegistry>,
    mut req: Request,
    next: Next,
) -> Response {
    if !auth.is_enabled() {
        return next.run(req).await;
    }
    if req.uri().path() == "/healthz" && matches!(*req.method(), Method::GET | Method::HEAD) {
        return next.run(req).await;
    }
    match extract_web_token(req.headers()).and_then(|token| auth.verify_token(token)) {
        Some(identity) => {
            req.extensions_mut().insert(identity);
            next.run(req).await
        }
        None => {
            let mut resp = (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": "unauthorized",
                    "message": "authentication required"
                })),
            )
                .into_response();
            resp.headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            resp
        }
    }
}

pub trait WebHandlerService {
    type Item: RouterHandler + 'static;
    fn get_handler(&self) -> Self::Item;
}

pub struct WebServer<S> {
    rt: Arc<Runtime>,
    service: S,
    conf: ServerConf,
    address: InetAddr,
    monitor: ServerMonitor,
}

impl<S> WebServer<S>
where
    S: WebHandlerService + Send + Sync + 'static,
    S::Item: RouterHandler + Send + Sync + 'static,
{
    pub fn new(conf: ServerConf, service: S) -> Self {
        let address = InetAddr::new(&conf.hostname, conf.port);
        let rt = Arc::new(conf.create_runtime());
        Self {
            rt,
            service,
            conf,
            address,
            monitor: ServerMonitor::new(),
        }
    }

    pub fn with_rt(rt: Arc<Runtime>, conf: ServerConf, service: S) -> Self {
        let address = InetAddr::new(&conf.hostname, conf.port);
        Self {
            rt,
            service,
            conf,
            address,
            monitor: ServerMonitor::new(),
        }
    }

    pub fn bind_port(&self) -> u16 {
        self.address.port
    }

    pub fn server_name(&self) -> &str {
        &self.conf.name
    }

    pub fn bind_addr(&self) -> &InetAddr {
        &self.address
    }

    pub fn resolve_bind_addr(&self) -> String {
        self.get_bind_addr()
    }

    pub fn block_on_start(&self) {
        self.rt.block_on(async {
            if let Err(e) = self.run().await {
                error!(
                    "WebServer [{}] exited with error on address {}: {}",
                    self.conf.name,
                    self.get_bind_addr(),
                    e
                );
            }
        });
    }

    pub fn start(self) -> ServerStateListener {
        let rt = self.rt.clone();
        let listener = self.monitor.new_listener();
        rt.spawn(async move {
            Self::start0(self).await;
        });
        listener
    }

    pub async fn wait_bind(
        listener: &mut ServerStateListener,
        name: &str,
        bind_addr: &str,
    ) -> CommonResult<()> {
        use curvine_core_error::err_box;

        match listener.wait_startup().await {
            Ok(()) => Ok(()),
            Err(_) => err_box!(
                "WebServer [{}] failed to start on address {}",
                name,
                bind_addr
            ),
        }
    }

    async fn start0(server: Self) {
        let bind_addr = server.get_bind_addr();
        let tls_acceptor = match &server.conf.tls {
            Some(tls_conf) => match build_tls_acceptor(tls_conf) {
                Ok(acceptor) => Some(acceptor),
                Err(e) => {
                    error!(
                        "WebServer [{}] failed to initialize TLS on {}: {}",
                        server.conf.name, bind_addr, e
                    );
                    server.monitor.advance_shutdown();
                    server.monitor.advance_stop();
                    tokio::task::spawn_blocking(move || drop(server)).await.ok();
                    return;
                }
            },
            None => None,
        };
        let listener = match server.bind_listener().await {
            Ok(listener) => listener,
            Err(e) => {
                error!(
                    "WebServer [{}] failed to bind address {}: {}",
                    server.conf.name, bind_addr, e
                );
                server.monitor.advance_shutdown();
                server.monitor.advance_stop();
                tokio::task::spawn_blocking(move || drop(server)).await.ok();
                return;
            }
        };

        info!(
            "WebServer [{}] start successfully, bind address: {}, tls: {}",
            server.conf.name,
            bind_addr,
            tls_acceptor.is_some()
        );
        server.monitor.advance_running();

        if let Err(e) = server.serve_listener(listener, tls_acceptor).await {
            error!(
                "WebServer [{}] exited with error on address {}: {}",
                server.conf.name, bind_addr, e
            );
        }

        server.monitor.advance_shutdown();
        server.monitor.advance_stop();

        // Drop the server (and possibly its dedicated runtime) outside the async context
        // to avoid Tokio panics when WebServer::new() owns the only runtime reference.
        tokio::task::spawn_blocking(move || drop(server)).await.ok();
    }

    fn get_bind_addr(&self) -> String {
        let hostname = env::var("ORPC_BIND_HOSTNAME").unwrap_or(self.address.hostname.to_string());
        format!("{}:{}", hostname, self.address.port)
    }

    async fn bind_listener(&self) -> CommonResult<TcpListener> {
        // Prefer a pre-bound listener from the test port reservation map.
        // This eliminates the TOCTOU race between port discovery and actual bind
        // when parallel test processes (cargo nextest) run simultaneously.
        match NetUtils::take_held_listener(self.address.port) {
            Some(std_listener) => {
                std_listener.set_nonblocking(true)?;
                Ok(TcpListener::from_std(std_listener)?)
            }
            None => Ok(TcpListener::bind(self.get_bind_addr()).await?),
        }
    }

    async fn serve_listener(
        &self,
        listener: TcpListener,
        tls_acceptor: Option<TlsAcceptor>,
    ) -> CommonResult<()> {
        let webui_path = Path::new(WEBUI_DIR);
        // Hashed build assets must keep returning 404 when a file is missing,
        // so they are served from their own route instead of the SPA fallback.
        let assets_dir = ServeDir::new(webui_path.join("assets"));
        // Unknown client-side routes fall back to index.html. `ServeDir::fallback`
        // keeps the fallback status code, while `not_found_service` would force 404.
        let serve_dir =
            ServeDir::new(webui_path).fallback(ServeFile::new(webui_path.join("index.html")));
        let auth = self.conf.auth.clone();
        let app = self
            .service
            .get_handler()
            .router()
            .route(
                "/healthz",
                get(|| async { (StatusCode::OK, Json(json!({"status": "ok"}))) }),
            )
            .route(
                "/api/*path",
                any(|| async { (StatusCode::NOT_FOUND, Json(json!({"message": "not found"}))) }),
            )
            .nest_service("/assets", assets_dir)
            .fallback_service(serve_dir)
            .layer(middleware::from_fn_with_state(auth, web_auth_middleware))
            .layer(
                ServiceBuilder::new()
                    .layer(TraceLayer::new_for_http())
                    .layer(HandleErrorLayer::new(|e| async move {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"message": format!("internal server error: {e}")})),
                        )
                    })),
            );
        if let Some(acceptor) = tls_acceptor {
            let server_name = self.conf.name.clone();
            let conn_permits = Arc::new(Semaphore::new(WEB_MAX_CONCURRENT_TLS_CONNS));
            loop {
                let (tcp_stream, peer_addr) = match listener.accept().await {
                    Ok(conn) => conn,
                    Err(e) => {
                        error!("WebServer [{server_name}] accept error: {e}");
                        continue;
                    }
                };
                let Ok(permit) = conn_permits.clone().acquire_owned().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let service = TowerToHyperService::new(app.clone());
                let server_name = server_name.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let tls_stream = match tokio::time::timeout(
                        WEB_TLS_HANDSHAKE_TIMEOUT,
                        acceptor.accept(tcp_stream),
                    )
                    .await
                    {
                        Ok(Ok(stream)) => stream,
                        Ok(Err(e)) => {
                            warn!(
                                "WebServer [{server_name}] TLS handshake failed from {peer_addr}: {e}"
                            );
                            return;
                        }
                        Err(_) => {
                            warn!(
                                "WebServer [{server_name}] TLS handshake timed out from {peer_addr}"
                            );
                            return;
                        }
                    };
                    let io = TokioIo::new(tls_stream);
                    let mut http_builder = AutoHttpBuilder::new(TokioExecutor::new());
                    http_builder
                        .http1()
                        .timer(TokioTimer::new())
                        .header_read_timeout(WEB_HTTP_HEADER_READ_TIMEOUT);
                    if let Err(e) = http_builder.serve_connection(io, service).await {
                        warn!("WebServer [{server_name}] HTTPS connection error from {peer_addr}: {e}");
                    }
                });
            }
        } else {
            axum::serve(listener, app).await?;
        }
        Ok(())
    }

    pub async fn run(&self) -> CommonResult<()> {
        let bind_addr = self.get_bind_addr();
        let tls_acceptor = match &self.conf.tls {
            Some(tls_conf) => Some(build_tls_acceptor(tls_conf)?),
            None => None,
        };
        let listener = self.bind_listener().await?;
        info!(
            "WebServer [{}] start successfully, bind address: {}, tls: {}",
            self.conf.name,
            bind_addr,
            tls_acceptor.is_some()
        );
        self.monitor.advance_running();
        self.serve_listener(listener, tls_acceptor).await
    }
}

#[allow(unused)]
struct TestWebService;

impl WebHandlerService for TestWebService {
    type Item = TestHandler;

    fn get_handler(&self) -> Self::Item {
        TestHandler {}
    }
}

#[test]
fn test() {
    use std::thread;
    use std::time::Duration;

    let service = TestWebService {};
    let mut conf = ServerConf::with_hostname("127.0.0.1", 9000);
    conf.name = "test".to_string();
    let web = WebServer::new(conf, service);
    let _listener = web.start();

    thread::sleep(Duration::from_millis(500));
}
