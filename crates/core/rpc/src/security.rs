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

//! Enterprise transport security (TLS/mTLS) and connection/API authentication
//! primitives shared by `curvine-rpc` and `curvine-web`.

use curvine_io::{IOError, IOResult};
use curvine_net::net::{AuthIdentity, AuthRole};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::File;
use std::future::Future;
use std::io::{self, BufReader};
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

pub const RPC_AUTH_MAGIC: [u8; 4] = *b"RVXA";
pub const RPC_AUTH_VERSION: u8 = 1;
pub const RPC_AUTH_OK: [u8; 4] = *b"RVXO";
pub const RPC_AUTH_ERR: [u8; 4] = *b"RVXE";
pub const RPC_AUTH_MAX_TOKEN_LEN: usize = 4096;
pub const RPC_AUTH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthPrincipal {
    pub principal: String,
    pub token: String,
    pub role: AuthRole,
    #[serde(default)]
    pub tenant_id: Option<String>,
}

impl fmt::Debug for AuthPrincipal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthPrincipal")
            .field("principal", &self.principal)
            .field("token", &"***")
            .field("role", &self.role)
            .field("tenant_id", &self.tenant_id)
            .finish()
    }
}

impl AuthPrincipal {
    pub fn identity(&self) -> AuthIdentity {
        AuthIdentity {
            principal: self.principal.clone(),
            role: self.role,
            tenant_id: self.tenant_id.clone(),
        }
    }
}

pub type RemoteTokenVerifier =
    Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = Option<AuthIdentity>> + Send>> + Send + Sync>;

/// Compute the 32-byte SHA-256 digest of a bearer/RPC token so comparisons are
/// always fixed-width constant-time (zero length timing oracle) and plaintext
/// credentials never need to live in memory or on disk.
pub fn hash_token_sha256(token: &str) -> [u8; 32] {
    let digest = Sha256::digest(token.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Lowercase 64-char hex encoding of `SHA-256(token)`.
pub fn hash_token_sha256_hex(token: &str) -> String {
    hex::encode(hash_token_sha256(token))
}

/// Parse a 64-char hex SHA-256 digest back into raw 32 bytes.
pub fn decode_token_sha256_hex(hex_str: &str) -> Option<[u8; 32]> {
    let bytes = hex::decode(hex_str.trim()).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Some(out)
}

#[derive(Clone, PartialEq, Eq)]
struct HashedPrincipal {
    principal: String,
    token_hash: [u8; 32],
    role: AuthRole,
    tenant_id: Option<String>,
}

impl HashedPrincipal {
    fn from_plaintext(p: AuthPrincipal) -> Option<Self> {
        if p.token.is_empty() || p.token.len() > RPC_AUTH_MAX_TOKEN_LEN {
            return None;
        }
        Some(Self {
            principal: p.principal,
            token_hash: hash_token_sha256(&p.token),
            role: p.role,
            tenant_id: p.tenant_id,
        })
    }

    fn identity(&self) -> AuthIdentity {
        AuthIdentity {
            principal: self.principal.clone(),
            role: self.role,
            tenant_id: self.tenant_id.clone(),
        }
    }
}

/// Dynamic, thread-safe authentication registry supporting fixed-width
/// constant-time SHA-256 token verification, optional async remote verification
/// (e.g. Worker -> Master for dynamically provisioned tenant tokens), and live
/// tenant credential upsert/revocation without restart.
#[derive(Clone, Default)]
pub struct AuthRegistry {
    enabled: bool,
    principals: Arc<RwLock<Vec<HashedPrincipal>>>,
    remote_verifier: Option<RemoteTokenVerifier>,
}

impl fmt::Debug for AuthRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.principals.read().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("AuthRegistry")
            .field("enabled", &self.enabled)
            .field("principal_count", &count)
            .field("has_remote_verifier", &self.remote_verifier.is_some())
            .finish()
    }
}

impl AuthRegistry {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            principals: Arc::new(RwLock::new(Vec::new())),
            remote_verifier: None,
        }
    }

    pub fn enabled(principals: Vec<AuthPrincipal>) -> Self {
        let mut hashed: Vec<HashedPrincipal> = Vec::with_capacity(principals.len());
        for p in principals {
            if let Some(entry) = HashedPrincipal::from_plaintext(p) {
                // Prevent silent duplicate-token shadowing: keep the first
                // entry if duplicate hashes slip past config validation.
                if !hashed
                    .iter()
                    .any(|e| bool::from(e.token_hash.ct_eq(&entry.token_hash)))
                {
                    hashed.push(entry);
                }
            }
        }
        Self {
            enabled: true,
            principals: Arc::new(RwLock::new(hashed)),
            remote_verifier: None,
        }
    }

    pub fn with_remote_verifier(mut self, verifier: RemoteTokenVerifier) -> Self {
        self.remote_verifier = Some(verifier);
        self
    }

    /// Whether authentication is explicitly enabled on this registry.
    /// Never flips dynamically from `false` to `true` when principals are
    /// inserted so `RpcServer` startup snapshots and `WebServer` checks stay
    /// consistent.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn is_empty(&self) -> bool {
        self.principals.read().map(|g| g.is_empty()).unwrap_or(true)
    }

    /// Constant-time verification across all registered principals using
    /// fixed 32-byte SHA-256 digests (no token-length timing oracle and no
    /// early exit on mismatch).
    pub fn verify_token(&self, candidate: &str) -> Option<AuthIdentity> {
        if candidate.is_empty() || candidate.len() > RPC_AUTH_MAX_TOKEN_LEN {
            return None;
        }
        let candidate_hash = hash_token_sha256(candidate);
        let guard = self.principals.read().ok()?;
        let mut matched: Option<AuthIdentity> = None;
        for entry in guard.iter() {
            if bool::from(candidate_hash.ct_eq(&entry.token_hash)) {
                matched = Some(entry.identity());
            }
        }
        matched
    }

    /// Verify against local constant-time principals first, then fall back to
    /// the optional async remote verifier (e.g. Worker verifying a live tenant
    /// token with Master).
    pub async fn verify_token_async(&self, candidate: &str) -> Option<AuthIdentity> {
        if candidate.is_empty() || candidate.len() > RPC_AUTH_MAX_TOKEN_LEN {
            return None;
        }
        if let Some(identity) = self.verify_token(candidate) {
            return Some(identity);
        }
        if let Some(verifier) = &self.remote_verifier {
            return verifier(candidate.to_string()).await;
        }
        None
    }

    /// Insert or replace a principal (matched by `principal` name), rejecting
    /// duplicate tokens already owned by another principal.
    pub fn upsert_principal(&self, principal: AuthPrincipal) -> IOResult<()> {
        if principal.token.is_empty() || principal.token.len() > RPC_AUTH_MAX_TOKEN_LEN {
            return Err(IOError::new(io::Error::new(
                io::ErrorKind::InvalidInput,
                "auth token must be 1..=4096 bytes",
            )));
        }
        let token_hash = hash_token_sha256(&principal.token);
        self.upsert_principal_hash(
            principal.principal,
            token_hash,
            principal.role,
            principal.tenant_id,
        )
    }

    /// Insert or replace a principal using a precomputed SHA-256 token digest
    /// (used when loading hashed tenant credentials from RocksDB / Raft).
    pub fn upsert_principal_hash(
        &self,
        principal: String,
        token_hash: [u8; 32],
        role: AuthRole,
        tenant_id: Option<String>,
    ) -> IOResult<()> {
        if principal.trim().is_empty() {
            return Err(IOError::new(io::Error::new(
                io::ErrorKind::InvalidInput,
                "principal name must be non-empty",
            )));
        }
        if role == AuthRole::Tenant && tenant_id.is_none() {
            return Err(IOError::new(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tenant principal must specify tenant_id",
            )));
        }
        let mut guard = self
            .principals
            .write()
            .map_err(|_| IOError::new(io::Error::other("auth registry lock poisoned")))?;
        if guard
            .iter()
            .any(|p| p.principal != principal && bool::from(p.token_hash.ct_eq(&token_hash)))
        {
            return Err(IOError::new(io::Error::new(
                io::ErrorKind::InvalidInput,
                "duplicate auth token already registered to another principal",
            )));
        }
        let entry = HashedPrincipal {
            principal,
            token_hash,
            role,
            tenant_id,
        };
        if let Some(existing) = guard.iter_mut().find(|p| p.principal == entry.principal) {
            *existing = entry;
        } else {
            guard.push(entry);
        }
        Ok(())
    }

    /// Immediately revoke all tokens bound to `tenant_id`.
    pub fn revoke_tenant(&self, tenant_id: &str) -> IOResult<usize> {
        let mut guard = self
            .principals
            .write()
            .map_err(|_| IOError::new(io::Error::other("auth registry lock poisoned")))?;
        let before = guard.len();
        guard.retain(|p| p.tenant_id.as_deref() != Some(tenant_id));
        Ok(before.saturating_sub(guard.len()))
    }

    /// Atomically replace all `AuthRole::Tenant` principals while preserving
    /// static `Admin`/`Worker` principals (used on Raft snapshot restore /
    /// tenant reload so deleted or suspended tenants never linger).
    pub fn replace_tenant_principals(&self, tenants: Vec<AuthPrincipal>) -> IOResult<()> {
        let mut hashed = Vec::with_capacity(tenants.len());
        for p in tenants {
            if p.role != AuthRole::Tenant || p.tenant_id.is_none() {
                return Err(IOError::new(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "replace_tenant_principals accepts only Tenant principals with tenant_id",
                )));
            }
            let Some(entry) = HashedPrincipal::from_plaintext(p) else {
                return Err(IOError::new(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "auth token must be 1..=4096 bytes",
                )));
            };
            hashed.push((
                entry.principal,
                entry.token_hash,
                entry.tenant_id.unwrap_or_default(),
            ));
        }
        self.replace_tenant_principal_hashes(hashed)
    }

    /// Atomically replace all `AuthRole::Tenant` principals using precomputed
    /// SHA-256 digests (`(principal_name, token_hash, tenant_id)`).
    pub fn replace_tenant_principal_hashes(
        &self,
        tenants: Vec<(String, [u8; 32], String)>,
    ) -> IOResult<()> {
        let mut guard = self
            .principals
            .write()
            .map_err(|_| IOError::new(io::Error::other("auth registry lock poisoned")))?;
        let mut next: Vec<HashedPrincipal> = guard
            .iter()
            .filter(|p| p.role != AuthRole::Tenant)
            .cloned()
            .collect();
        for (principal, token_hash, tenant_id) in tenants {
            if tenant_id.trim().is_empty() {
                return Err(IOError::new(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "tenant principal must specify non-empty tenant_id",
                )));
            }
            if next
                .iter()
                .any(|p| bool::from(p.token_hash.ct_eq(&token_hash)))
            {
                return Err(IOError::new(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "duplicate auth token across principals during tenant reload",
                )));
            }
            next.push(HashedPrincipal {
                principal,
                token_hash,
                role: AuthRole::Tenant,
                tenant_id: Some(tenant_id),
            });
        }
        *guard = next;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerTlsConf {
    pub cert_path: String,
    pub key_path: String,
    #[serde(default)]
    pub ca_path: Option<String>,
    #[serde(default)]
    pub require_client_cert: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClientTlsConf {
    pub ca_path: String,
    #[serde(default)]
    pub server_name: Option<String>,
    #[serde(default)]
    pub client_cert_path: Option<String>,
    #[serde(default)]
    pub client_key_path: Option<String>,
}

fn ensure_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn load_certs(path: &str) -> IOResult<Vec<CertificateDer<'static>>> {
    let file = File::open(path).map_err(|e| {
        IOError::new(io::Error::new(
            e.kind(),
            format!("failed to open TLS certificate '{path}': {e}"),
        ))
    })?;
    let mut reader = BufReader::new(file);
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            IOError::new(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse TLS certificates from '{path}': {e}"),
            ))
        })?;
    if certs.is_empty() {
        return Err(IOError::new(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("no TLS certificates found in '{path}'"),
        )));
    }
    Ok(certs)
}

fn load_private_key(path: &str) -> IOResult<PrivateKeyDer<'static>> {
    let file = File::open(path).map_err(|e| {
        IOError::new(io::Error::new(
            e.kind(),
            format!("failed to open TLS private key '{path}': {e}"),
        ))
    })?;
    let mut reader = BufReader::new(file);
    rustls_pemfile::private_key(&mut reader)
        .map_err(|e| {
            IOError::new(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse TLS private key from '{path}': {e}"),
            ))
        })?
        .ok_or_else(|| {
            IOError::new(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("no TLS private key found in '{path}'"),
            ))
        })
}

fn load_root_store(ca_path: &str) -> IOResult<RootCertStore> {
    let certs = load_certs(ca_path)?;
    let mut roots = RootCertStore::empty();
    for cert in certs {
        roots.add(cert).map_err(|e| {
            IOError::new(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid CA certificate in '{ca_path}': {e}"),
            ))
        })?;
    }
    Ok(roots)
}

pub fn build_tls_acceptor(conf: &ServerTlsConf) -> IOResult<TlsAcceptor> {
    ensure_crypto_provider();
    let certs = load_certs(&conf.cert_path)?;
    let key = load_private_key(&conf.key_path)?;

    let builder = ServerConfig::builder();
    let config = if conf.require_client_cert {
        let ca_path = conf.ca_path.as_deref().ok_or_else(|| {
            IOError::new(io::Error::new(
                io::ErrorKind::InvalidInput,
                "TLS require_client_cert=true requires ca_path",
            ))
        })?;
        let roots = load_root_store(ca_path)?;
        let verifier = WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|e| {
                IOError::new(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("failed to build mTLS client verifier: {e}"),
                ))
            })?;
        builder
            .with_client_cert_verifier(verifier)
            .with_single_cert(certs, key)
    } else {
        builder.with_no_client_auth().with_single_cert(certs, key)
    }
    .map_err(|e| {
        IOError::new(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid server TLS configuration: {e}"),
        ))
    })?;

    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub fn build_tls_connector(conf: &ClientTlsConf) -> IOResult<TlsConnector> {
    ensure_crypto_provider();
    let roots = load_root_store(&conf.ca_path)?;
    let builder = ClientConfig::builder().with_root_certificates(roots);
    let config = match (&conf.client_cert_path, &conf.client_key_path) {
        (Some(cert_path), Some(key_path)) => {
            let certs = load_certs(cert_path)?;
            let key = load_private_key(key_path)?;
            builder.with_client_auth_cert(certs, key).map_err(|e| {
                IOError::new(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid client mTLS certificate/key: {e}"),
                ))
            })?
        }
        (None, None) => builder.with_no_client_auth(),
        _ => {
            return Err(IOError::new(io::Error::new(
                io::ErrorKind::InvalidInput,
                "client_cert_path and client_key_path must either both be set or both omitted",
            )));
        }
    };

    Ok(TlsConnector::from(Arc::new(config)))
}

pub fn tls_server_name(host: &str) -> IOResult<ServerName<'static>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ServerName::from(ip));
    }
    ServerName::try_from(host.to_string()).map_err(|e| {
        IOError::new(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid TLS server name '{host}': {e}"),
        ))
    })
}

/// Server-side connection authentication handshake executed before any RPC
/// message is read or dispatched.
pub async fn server_authenticate_stream<S>(
    stream: &mut S,
    auth: &AuthRegistry,
) -> IOResult<AuthIdentity>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let res = timeout(RPC_AUTH_HANDSHAKE_TIMEOUT, async {
        let mut header = [0u8; 7];
        stream.read_exact(&mut header).await.map_err(|e| {
            IOError::new(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("RPC authentication handshake required: {e}"),
            ))
        })?;
        if header[0..4] != RPC_AUTH_MAGIC || header[4] != RPC_AUTH_VERSION {
            let _ = stream.write_all(&RPC_AUTH_ERR).await;
            let _ = stream.flush().await;
            return Err(IOError::new(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid RPC authentication handshake magic or version",
            )));
        }
        let token_len = u16::from_be_bytes([header[5], header[6]]) as usize;
        if token_len == 0 || token_len > RPC_AUTH_MAX_TOKEN_LEN {
            let _ = stream.write_all(&RPC_AUTH_ERR).await;
            let _ = stream.flush().await;
            return Err(IOError::new(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "invalid RPC authentication token length",
            )));
        }
        let mut token_buf = vec![0u8; token_len];
        stream.read_exact(&mut token_buf).await?;
        let token = std::str::from_utf8(&token_buf).map_err(|_| {
            IOError::new(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "RPC authentication token must be valid UTF-8",
            ))
        })?;
        match auth.verify_token_async(token).await {
            Some(identity) => {
                stream.write_all(&RPC_AUTH_OK).await?;
                stream.flush().await?;
                Ok(identity)
            }
            None => {
                let _ = stream.write_all(&RPC_AUTH_ERR).await;
                let _ = stream.flush().await;
                Err(IOError::new(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "RPC authentication rejected: invalid token",
                )))
            }
        }
    })
    .await;

    match res {
        Ok(inner) => inner,
        Err(_) => Err(IOError::new(io::Error::new(
            io::ErrorKind::TimedOut,
            "RPC authentication handshake timed out",
        ))),
    }
}

/// Client-side connection authentication handshake executed right after TCP/TLS
/// connect when `ClientConf::auth_token` is configured.
pub async fn client_authenticate_stream<S>(stream: &mut S, token: &str) -> IOResult<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let token_bytes = token.as_bytes();
    if token_bytes.is_empty() || token_bytes.len() > RPC_AUTH_MAX_TOKEN_LEN {
        return Err(IOError::new(io::Error::new(
            io::ErrorKind::InvalidInput,
            "RPC auth token must be 1..=4096 bytes",
        )));
    }
    let res = timeout(RPC_AUTH_HANDSHAKE_TIMEOUT, async {
        let mut frame = Vec::with_capacity(7 + token_bytes.len());
        frame.extend_from_slice(&RPC_AUTH_MAGIC);
        frame.push(RPC_AUTH_VERSION);
        frame.extend_from_slice(&(token_bytes.len() as u16).to_be_bytes());
        frame.extend_from_slice(token_bytes);
        stream.write_all(&frame).await?;
        stream.flush().await?;

        let mut reply = [0u8; 4];
        stream.read_exact(&mut reply).await.map_err(|e| {
            IOError::new(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("RPC authentication rejected by server: {e}"),
            ))
        })?;
        if reply != RPC_AUTH_OK {
            return Err(IOError::new(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "RPC authentication rejected by server",
            )));
        }
        Ok(())
    })
    .await;

    match res {
        Ok(inner) => inner,
        Err(_) => Err(IOError::new(io::Error::new(
            io::ErrorKind::TimedOut,
            "RPC authentication handshake timed out",
        ))),
    }
}
