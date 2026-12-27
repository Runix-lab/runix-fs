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

//! Cluster-wide authentication and TLS/mTLS configuration (`[security]`).

use curvine_core_error::{err_box, CommonResult};
use curvine_net::net::AuthRole;
use curvine_rpc::security::{AuthPrincipal, AuthRegistry, ClientTlsConf, ServerTlsConf};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Enterprise security configuration for RPC and Web endpoints.
///
/// All secret fields (`admin_token`, `worker_token`, `client_auth_token`,
/// `principals`) carry `#[serde(skip_serializing)]` and redacted `Debug`
/// output so they are never leaked via `GET /api/config` or startup logs.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConf {
    /// Master switch requiring token authentication on RPC endpoints.
    pub auth_enabled: bool,
    /// Require token authentication on Web API endpoints. Defaults to `false`;
    /// when `auth_enabled` is `true`, Web API auth is also enforced unless
    /// explicitly disabled via `web_auth_enabled = false`? No: fail-closed,
    /// either `auth_enabled` or `web_auth_enabled` enables Web auth.
    pub web_auth_enabled: bool,

    /// Shorthand admin token (registered as principal `"admin"`, role `Admin`).
    #[serde(skip_serializing)]
    pub admin_token: Option<String>,
    /// Shorthand internal worker token (registered as `"worker"`, role `Worker`).
    #[serde(skip_serializing)]
    pub worker_token: Option<String>,
    /// Explicit principal entries (admin, worker, or static tenant tokens).
    #[serde(skip_serializing)]
    pub principals: Vec<AuthPrincipal>,

    /// Enable TLS on RPC servers (Master / Worker).
    pub tls_enabled: bool,
    pub tls_cert_path: Option<String>,
    pub tls_key_path: Option<String>,
    pub tls_ca_path: Option<String>,
    pub tls_require_client_cert: bool,

    /// Enable HTTPS TLS on Web servers (Master / Worker / Transfer).
    pub web_tls_enabled: bool,
    pub web_tls_cert_path: Option<String>,
    pub web_tls_key_path: Option<String>,
    pub web_tls_ca_path: Option<String>,
    pub web_tls_require_client_cert: bool,

    /// Client-side token sent during RPC authentication handshake.
    #[serde(skip_serializing)]
    pub client_auth_token: Option<String>,
    /// Client-side CA bundle for verifying server TLS certificates.
    pub client_tls_ca_path: Option<String>,
    /// Optional TLS SNI override when connecting by IP or internal hostname.
    pub client_tls_server_name: Option<String>,
    /// Optional client certificate/key pair for mTLS.
    pub client_tls_cert_path: Option<String>,
    pub client_tls_key_path: Option<String>,
}

impl fmt::Debug for SecurityConf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecurityConf")
            .field("auth_enabled", &self.auth_enabled)
            .field("web_auth_enabled", &self.web_auth_enabled)
            .field("admin_token", &self.admin_token.as_ref().map(|_| "***"))
            .field("worker_token", &self.worker_token.as_ref().map(|_| "***"))
            .field("principals_count", &self.principals.len())
            .field("tls_enabled", &self.tls_enabled)
            .field("tls_cert_path", &self.tls_cert_path)
            .field("tls_key_path", &self.tls_key_path)
            .field("tls_ca_path", &self.tls_ca_path)
            .field("tls_require_client_cert", &self.tls_require_client_cert)
            .field("web_tls_enabled", &self.web_tls_enabled)
            .field("web_tls_cert_path", &self.web_tls_cert_path)
            .field("web_tls_key_path", &self.web_tls_key_path)
            .field("web_tls_ca_path", &self.web_tls_ca_path)
            .field(
                "web_tls_require_client_cert",
                &self.web_tls_require_client_cert,
            )
            .field(
                "client_auth_token",
                &self.client_auth_token.as_ref().map(|_| "***"),
            )
            .field("client_tls_ca_path", &self.client_tls_ca_path)
            .field("client_tls_server_name", &self.client_tls_server_name)
            .field("client_tls_cert_path", &self.client_tls_cert_path)
            .field("client_tls_key_path", &self.client_tls_key_path)
            .finish()
    }
}

fn non_empty(opt: &Option<String>) -> Option<&str> {
    opt.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

impl SecurityConf {
    pub fn rpc_auth_enabled(&self) -> bool {
        self.auth_enabled
    }

    pub fn effective_web_auth_enabled(&self) -> bool {
        self.auth_enabled || self.web_auth_enabled
    }

    pub fn resolved_principals(&self) -> Vec<AuthPrincipal> {
        let mut list = self.principals.clone();
        if let Some(token) = non_empty(&self.admin_token) {
            list.push(AuthPrincipal {
                principal: "admin".to_string(),
                token: token.to_string(),
                role: AuthRole::Admin,
                tenant_id: None,
            });
        }
        if let Some(token) = non_empty(&self.worker_token) {
            list.push(AuthPrincipal {
                principal: "worker".to_string(),
                token: token.to_string(),
                role: AuthRole::Worker,
                tenant_id: None,
            });
        }
        list
    }

    pub fn build_auth_registry(&self) -> AuthRegistry {
        if self.auth_enabled || self.web_auth_enabled {
            AuthRegistry::enabled(self.resolved_principals())
        } else {
            AuthRegistry::disabled()
        }
    }

    pub fn build_rpc_auth_registry(&self) -> AuthRegistry {
        if self.auth_enabled {
            AuthRegistry::enabled(self.resolved_principals())
        } else {
            AuthRegistry::disabled()
        }
    }

    pub fn build_web_auth_registry(&self) -> AuthRegistry {
        if self.effective_web_auth_enabled() {
            AuthRegistry::enabled(self.resolved_principals())
        } else {
            AuthRegistry::disabled()
        }
    }

    /// Build an authentication registry containing only internal (`Admin` /
    /// `Worker`) principals — used by Raft RPC so tenant credentials can never
    /// authenticate to internal consensus or snapshot ports.
    pub fn build_internal_rpc_auth_registry(&self) -> AuthRegistry {
        if !self.auth_enabled {
            return AuthRegistry::disabled();
        }
        let internal: Vec<AuthPrincipal> = self
            .resolved_principals()
            .into_iter()
            .filter(|p| matches!(p.role, AuthRole::Admin | AuthRole::Worker))
            .collect();
        AuthRegistry::enabled(internal)
    }

    /// Preferred internal client bearer token for server-to-server RPCs
    /// (Raft peers, Worker -> Master).
    pub fn internal_client_token(&self) -> Option<String> {
        non_empty(&self.worker_token)
            .or_else(|| non_empty(&self.admin_token))
            .or_else(|| non_empty(&self.client_auth_token))
            .map(ToString::to_string)
    }

    pub fn rpc_server_tls_conf(&self) -> Option<ServerTlsConf> {
        if !self.tls_enabled {
            return None;
        }
        Some(ServerTlsConf {
            cert_path: non_empty(&self.tls_cert_path)
                .unwrap_or_default()
                .to_string(),
            key_path: non_empty(&self.tls_key_path)
                .unwrap_or_default()
                .to_string(),
            ca_path: non_empty(&self.tls_ca_path).map(ToString::to_string),
            require_client_cert: self.tls_require_client_cert,
        })
    }

    pub fn web_server_tls_conf(&self) -> Option<ServerTlsConf> {
        if !self.web_tls_enabled {
            return None;
        }
        let cert_path = non_empty(&self.web_tls_cert_path)
            .or_else(|| non_empty(&self.tls_cert_path))
            .unwrap_or_default()
            .to_string();
        let key_path = non_empty(&self.web_tls_key_path)
            .or_else(|| non_empty(&self.tls_key_path))
            .unwrap_or_default()
            .to_string();
        let ca_path = non_empty(&self.web_tls_ca_path)
            .or_else(|| non_empty(&self.tls_ca_path))
            .map(ToString::to_string);
        Some(ServerTlsConf {
            cert_path,
            key_path,
            ca_path,
            require_client_cert: self.web_tls_require_client_cert,
        })
    }

    pub fn client_tls_conf(&self) -> Option<ClientTlsConf> {
        let ca_path = non_empty(&self.client_tls_ca_path)?;
        Some(ClientTlsConf {
            ca_path: ca_path.to_string(),
            server_name: non_empty(&self.client_tls_server_name).map(ToString::to_string),
            client_cert_path: non_empty(&self.client_tls_cert_path).map(ToString::to_string),
            client_key_path: non_empty(&self.client_tls_key_path).map(ToString::to_string),
        })
    }

    pub fn validate(&self) -> CommonResult<()> {
        if self.auth_enabled || self.web_auth_enabled {
            let principals = self.resolved_principals();
            if principals.is_empty() {
                return err_box!(
                    "security.auth_enabled/web_auth_enabled requires at least one configured principal, admin_token, or worker_token"
                );
            }
            let mut seen_names = std::collections::HashSet::new();
            let mut seen_hashes = std::collections::HashSet::new();
            for entry in &principals {
                if entry.principal.trim().is_empty() {
                    return err_box!("security.principals entry must have a non-empty principal");
                }
                if !seen_names.insert(entry.principal.clone()) {
                    return err_box!("duplicate security principal name '{}'", entry.principal);
                }
                if entry.token.is_empty()
                    || entry.token.len() > curvine_rpc::security::RPC_AUTH_MAX_TOKEN_LEN
                {
                    return err_box!(
                        "security.principals '{}' token must be 1..={} bytes",
                        entry.principal,
                        curvine_rpc::security::RPC_AUTH_MAX_TOKEN_LEN
                    );
                }
                let digest = curvine_rpc::security::hash_token_sha256(&entry.token);
                if !seen_hashes.insert(digest) {
                    return err_box!(
                        "security principal '{}' reuses a token already assigned to another principal",
                        entry.principal
                    );
                }
                if entry.role == AuthRole::Tenant
                    && entry
                        .tenant_id
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or_default()
                        .is_empty()
                {
                    return err_box!(
                        "security.principals '{}' with role=tenant must specify a non-empty tenant_id",
                        entry.principal
                    );
                }
            }
        }

        if self.tls_enabled {
            if non_empty(&self.tls_cert_path).is_none() || non_empty(&self.tls_key_path).is_none() {
                return err_box!(
                    "security.tls_enabled=true requires non-empty security.tls_cert_path and security.tls_key_path"
                );
            }
            if self.tls_require_client_cert && non_empty(&self.tls_ca_path).is_none() {
                return err_box!(
                    "security.tls_require_client_cert=true requires non-empty security.tls_ca_path"
                );
            }
        }

        if self.web_tls_enabled {
            let cert =
                non_empty(&self.web_tls_cert_path).or_else(|| non_empty(&self.tls_cert_path));
            let key = non_empty(&self.web_tls_key_path).or_else(|| non_empty(&self.tls_key_path));
            if cert.is_none() || key.is_none() {
                return err_box!(
                    "security.web_tls_enabled=true requires web_tls_cert_path/key_path (or tls_cert_path/key_path)"
                );
            }
            if self.web_tls_require_client_cert
                && non_empty(&self.web_tls_ca_path)
                    .or_else(|| non_empty(&self.tls_ca_path))
                    .is_none()
            {
                return err_box!(
                    "security.web_tls_require_client_cert=true requires web_tls_ca_path (or tls_ca_path)"
                );
            }
        }

        if non_empty(&self.client_tls_cert_path).is_some()
            != non_empty(&self.client_tls_key_path).is_some()
        {
            return err_box!(
                "security.client_tls_cert_path and security.client_tls_key_path must either both be set or both omitted"
            );
        }

        Ok(())
    }

    /// Return operator-facing `[RUNIX SECURITY WARNING]` diagnostics for any
    /// production security control left disabled on startup.
    ///
    /// Returns an empty vector when all enterprise hardening controls for the
    /// component (`"master"` or `"worker"`) are active.
    pub fn startup_warnings(
        &self,
        component: &str,
        redact_mount_secrets_in_rpc: Option<bool>,
    ) -> Vec<String> {
        let mut warnings = Vec::new();
        if !self.rpc_auth_enabled() {
            warnings.push(format!(
                "[RUNIX SECURITY WARNING] [component={component}] RPC authentication is DISABLED \
                 (security.auth_enabled=false): unauthenticated callers reaching the RPC port can \
                 perform cluster/filesystem operations. Enable [security] (see etc/runix-enterprise.toml)."
            ));
        }
        if !self.effective_web_auth_enabled() {
            warnings.push(format!(
                "[RUNIX SECURITY WARNING] [component={component}] Web API authentication is DISABLED \
                 (security.web_auth_enabled=false): HTTP management endpoints accept unauthenticated requests."
            ));
        }
        if !self.tls_enabled {
            warnings.push(format!(
                "[RUNIX SECURITY WARNING] [component={component}] RPC TLS encryption is DISABLED \
                 (security.tls_enabled=false): tokens and data traverse TCP in plaintext."
            ));
        }
        if !self.web_tls_enabled {
            warnings.push(format!(
                "[RUNIX SECURITY WARNING] [component={component}] Web HTTPS TLS is DISABLED \
                 (security.web_tls_enabled=false): HTTP admin/health traffic is unencrypted."
            ));
        }
        if redact_mount_secrets_in_rpc == Some(false) {
            warnings.push(format!(
                "[RUNIX SECURITY WARNING] [component={component}] Mount-table RPC credential redaction is DISABLED \
                 (master.redact_mount_secrets_in_rpc=false): GetMountTable/GetMountInfo RPCs will expose raw UFS secrets."
            ));
        }
        warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validation::audit_unknown_keys;
    use crate::ClusterConf;

    #[test]
    fn security_section_audits_clean_and_never_serializes_secrets() {
        let raw = r#"
            [security]
            auth_enabled = true
            web_auth_enabled = true
            admin_token = "super-secret-admin-token"
            worker_token = "super-secret-worker-token"
            client_auth_token = "super-secret-client-token"
            tls_enabled = true
            tls_cert_path = "/tmp/server.crt"
            tls_key_path = "/tmp/server.key"
            tls_ca_path = "/tmp/ca.crt"
            tls_require_client_cert = true
            web_tls_enabled = true
            client_tls_ca_path = "/tmp/ca.crt"
            client_tls_server_name = "master.internal"
        "#;
        let unknown = audit_unknown_keys(raw).unwrap();
        assert!(unknown.is_empty(), "unknown security keys: {unknown:?}");

        let conf: ClusterConf = toml::from_str(raw).unwrap();
        conf.security.validate().unwrap();

        let serialized = conf.to_pretty_toml().unwrap();
        assert!(!serialized.contains("super-secret-admin-token"));
        assert!(!serialized.contains("super-secret-worker-token"));
        assert!(!serialized.contains("super-secret-client-token"));

        let dbg = format!("{:?}", conf.security);
        assert!(!dbg.contains("super-secret-admin-token"));
        assert!(!dbg.contains("super-secret-worker-token"));
        assert!(!dbg.contains("super-secret-client-token"));

        // TLS worker config must disable raw kernel splice/sendfile.
        let worker_conf = conf.worker_server_conf();
        assert!(worker_conf.tls.is_some());
        assert!(!worker_conf.enable_splice);
        assert!(!worker_conf.enable_send_file);
    }

    #[test]
    fn security_validation_rejects_misconfigurations() {
        let no_principals = SecurityConf {
            auth_enabled: true,
            ..Default::default()
        };
        assert!(no_principals.validate().is_err());

        let missing_tls_paths = SecurityConf {
            tls_enabled: true,
            ..Default::default()
        };
        assert!(missing_tls_paths.validate().is_err());

        let missing_mtls_ca = SecurityConf {
            tls_enabled: true,
            tls_cert_path: Some("/tmp/s.crt".to_string()),
            tls_key_path: Some("/tmp/s.key".to_string()),
            tls_require_client_cert: true,
            ..Default::default()
        };
        assert!(missing_mtls_ca.validate().is_err());

        let half_client_mtls = SecurityConf {
            client_tls_cert_path: Some("/tmp/c.crt".to_string()),
            ..Default::default()
        };
        assert!(half_client_mtls.validate().is_err());

        let tenant_without_id = SecurityConf {
            auth_enabled: true,
            principals: vec![AuthPrincipal {
                principal: "t1".to_string(),
                token: "tok".to_string(),
                role: AuthRole::Tenant,
                tenant_id: None,
            }],
            ..Default::default()
        };
        assert!(tenant_without_id.validate().is_err());

        let dup_tokens = SecurityConf {
            auth_enabled: true,
            admin_token: Some("shared-secret".to_string()),
            worker_token: Some("shared-secret".to_string()),
            ..Default::default()
        };
        assert!(dup_tokens.validate().is_err());
    }

    #[test]
    fn enterprise_sample_config_audits_clean_and_validates() {
        for rel in [
            "etc/runix-enterprise.toml",
            "deploy/marketplace/master.toml",
            "deploy/marketplace/worker.toml",
        ] {
            let path = format!("{}/../../../{rel}", env!("CARGO_MANIFEST_DIR"));
            let raw = std::fs::read_to_string(&path).expect(rel);
            let unknown = audit_unknown_keys(&raw).expect(rel);
            assert!(
                unknown.is_empty(),
                "{rel} has unrecognized keys: {unknown:?}"
            );
            let conf = ClusterConf::from(&path).expect(rel);
            assert!(conf.security.auth_enabled, "{rel} must enable auth");
            assert!(conf.security.web_auth_enabled, "{rel} must enable web auth");
            let printed = conf.to_pretty_toml().unwrap();
            assert!(!printed.contains("REPLACE_WITH_64_HEX_ADMIN_TOKEN"));
            assert!(!printed.contains("REPLACE_WITH_64_HEX_WORKER_TOKEN"));
            if rel.ends_with("worker.toml") {
                assert!(
                    conf.security.admin_token.is_none(),
                    "worker.toml must never carry admin_token"
                );
                assert!(!conf.worker.enable_send_file);
                assert!(
                    conf.security.startup_warnings("worker", None).is_empty(),
                    "{rel} must produce zero startup security warnings"
                );
            } else {
                assert!(conf.master.redact_mount_secrets_in_rpc);
                assert!(!conf.master.rocksdb.disable_wal);
                assert!(
                    conf.security
                        .startup_warnings("master", Some(conf.master.redact_mount_secrets_in_rpc))
                        .is_empty(),
                    "{rel} must produce zero startup security warnings"
                );
            }
        }
    }

    #[test]
    fn startup_warnings_flag_every_unhardened_control() {
        let default_sec = SecurityConf::default();
        let master_default = default_sec.startup_warnings("master", Some(true));
        assert_eq!(master_default.len(), 4);
        assert!(master_default
            .iter()
            .all(|w| w.starts_with("[RUNIX SECURITY WARNING] [component=master]")));

        let master_unredacted = default_sec.startup_warnings("master", Some(false));
        assert_eq!(master_unredacted.len(), 5);
        assert!(master_unredacted
            .iter()
            .any(|w| w.contains("redact_mount_secrets_in_rpc=false")));

        let worker_default = default_sec.startup_warnings("worker", None);
        assert_eq!(worker_default.len(), 4);
        assert!(worker_default
            .iter()
            .all(|w| w.starts_with("[RUNIX SECURITY WARNING] [component=worker]")));

        let hardened = SecurityConf {
            auth_enabled: true,
            web_auth_enabled: true,
            tls_enabled: true,
            web_tls_enabled: true,
            ..Default::default()
        };
        assert!(hardened.startup_warnings("master", Some(true)).is_empty());
        assert!(hardened.startup_warnings("worker", None).is_empty());
        assert_eq!(hardened.startup_warnings("master", Some(false)).len(), 1);
    }
}
