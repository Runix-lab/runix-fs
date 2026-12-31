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

// Modification notice: Runix Lab added AuthRole, AuthIdentity, and
// ConnState::auth_identity to propagate authenticated RPC/Web identities, 2026-12-23.
use crate::net::InetAddr;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthRole {
    Admin,
    Worker,
    Tenant,
}

impl AuthRole {
    pub fn is_privileged(self) -> bool {
        matches!(self, Self::Admin | Self::Worker)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthIdentity {
    pub principal: String,
    pub role: AuthRole,
    pub tenant_id: Option<String>,
}

impl AuthIdentity {
    pub fn admin(principal: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            role: AuthRole::Admin,
            tenant_id: None,
        }
    }

    pub fn worker(principal: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            role: AuthRole::Worker,
            tenant_id: None,
        }
    }

    pub fn tenant(principal: impl Into<String>, tenant_id: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            role: AuthRole::Tenant,
            tenant_id: Some(tenant_id.into()),
        }
    }

    pub fn is_privileged(&self) -> bool {
        self.role.is_privileged()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ConnState {
    pub remote_addr: InetAddr,
    pub local_addr: InetAddr,
    pub auth_identity: Option<AuthIdentity>,
}

impl ConnState {
    pub fn new(remote_addr: InetAddr, local_addr: InetAddr) -> Self {
        Self {
            remote_addr,
            local_addr,
            auth_identity: None,
        }
    }

    pub fn with_auth_identity(mut self, auth_identity: Option<AuthIdentity>) -> Self {
        self.auth_identity = auth_identity;
        self
    }

    pub fn auth_identity(&self) -> Option<&AuthIdentity> {
        self.auth_identity.as_ref()
    }

    pub fn is_privileged(&self) -> bool {
        self.auth_identity
            .as_ref()
            .is_some_and(AuthIdentity::is_privileged)
    }

    pub fn tenant_id(&self) -> Option<&str> {
        self.auth_identity
            .as_ref()
            .and_then(|id| id.tenant_id.as_deref())
    }
}
