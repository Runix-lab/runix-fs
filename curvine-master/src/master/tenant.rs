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

//! Multi-tenant namespace isolation, hard byte/inode quota enforcement, and
//! RocksDB-backed tenant lifecycle management for Runix FS.

use crate::master::fs::MasterFilesystem;
use curvine_core_error::ErrorImpl;
use curvine_error::{FsError, FsResult};
use curvine_model::FileType;
use curvine_net::net::AuthRole;
use curvine_rpc::security::{AuthPrincipal, AuthRegistry, RPC_AUTH_MAX_TOKEN_LEN};
use curvine_runtime::common::LocalTime;
use parking_lot::{Mutex, RwLock};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io;
use std::sync::Arc;

/// Persistent tenant isolation and hard quota policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TenantPolicy {
    pub tenant_id: String,
    pub root_prefix: String,
    pub max_bytes: u64,
    pub max_inodes: u64,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub suspended: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Live / reconciled resource usage inside a tenant's namespace subtree
/// (excluding the tenant's root directory itself).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TenantUsage {
    pub used_bytes: u64,
    pub used_inodes: u64,
}

/// Public snapshot returned by Admin Web APIs (never includes raw secrets).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TenantSnapshot {
    pub policy: TenantPolicy,
    pub usage: TenantUsage,
}

/// Request payload for `POST /api/admin/tenants`.
#[derive(Clone, Deserialize)]
pub struct UpsertTenantRequest {
    pub tenant_id: String,
    #[serde(default)]
    pub root_prefix: Option<String>,
    pub max_bytes: u64,
    pub max_inodes: u64,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub suspended: bool,
    /// Optional explicit token. When omitted on initial tenant creation, the
    /// Master generates a cryptographically random token and returns it once.
    #[serde(default)]
    pub token: Option<String>,
}

impl fmt::Debug for UpsertTenantRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpsertTenantRequest")
            .field("tenant_id", &self.tenant_id)
            .field("root_prefix", &self.root_prefix)
            .field("max_bytes", &self.max_bytes)
            .field("max_inodes", &self.max_inodes)
            .field("read_only", &self.read_only)
            .field("suspended", &self.suspended)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .finish()
    }
}

/// Response payload for tenant create/update/resume operations.
#[derive(Clone, Serialize, Deserialize)]
pub struct UpsertTenantResponse {
    pub policy: TenantPolicy,
    pub usage: TenantUsage,
    /// Present only when a token was newly issued or explicitly rotated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct PersistedTenantRecord {
    policy: TenantPolicy,
    #[serde(default)]
    token: Option<String>,
}

impl fmt::Debug for PersistedTenantRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PersistedTenantRecord")
            .field("policy", &self.policy)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .finish()
    }
}

#[derive(Clone)]
struct TenantEntry {
    record: PersistedTenantRecord,
    usage: TenantUsage,
}

pub fn permission_denied(msg: impl Into<String>) -> FsError {
    FsError::IO(ErrorImpl::with_source(io::Error::new(
        io::ErrorKind::PermissionDenied,
        msg.into(),
    )))
}

pub fn quota_exceeded(msg: impl Into<String>) -> FsError {
    FsError::DiskOutOfSpace(ErrorImpl::with_source(msg.into().into()))
}

pub fn validate_tenant_id(tenant_id: &str) -> FsResult<&str> {
    let trimmed = tenant_id.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed == "."
        || trimmed == ".."
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(FsError::invalid_argument(format!(
            "invalid tenant_id '{}': must be 1..=64 ASCII [A-Za-z0-9._-]",
            tenant_id
        )));
    }
    Ok(trimmed)
}

/// Normalize a path strictly without allowing `.` or `..` traversal segments or
/// NUL bytes.
pub fn normalize_strict_path(raw: &str) -> FsResult<String> {
    if raw.is_empty() || raw.contains('\0') || !raw.starts_with('/') {
        return Err(permission_denied(format!(
            "invalid path '{}': must be absolute and contain no NUL bytes",
            raw
        )));
    }
    let mut segments = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Err(permission_denied(format!(
                "path traversal segment '{}' is forbidden in '{}'",
                seg, raw
            )));
        }
        segments.push(seg);
    }
    if segments.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", segments.join("/")))
    }
}

/// Normalize and validate a tenant's namespace root prefix.
pub fn normalize_tenant_root(raw: &str) -> FsResult<String> {
    let norm = normalize_strict_path(raw)
        .map_err(|e| FsError::invalid_argument(format!("invalid tenant root_prefix: {e}")))?;
    if norm == "/" {
        return Err(FsError::invalid_argument(
            "tenant root_prefix cannot be '/'",
        ));
    }
    if norm == "/.Trash" || norm.starts_with("/.Trash/") {
        return Err(FsError::invalid_argument(
            "tenant root_prefix cannot overlap '/.Trash'",
        ));
    }
    Ok(norm)
}

pub fn roots_overlap(a: &str, b: &str) -> bool {
    a == b || is_strict_subpath(a, b) || is_strict_subpath(b, a)
}

pub fn is_strict_subpath(root: &str, candidate: &str) -> bool {
    candidate.len() > root.len()
        && candidate.starts_with(root)
        && candidate.as_bytes()[root.len()] == b'/'
}

pub fn is_within_root(root: &str, candidate: &str) -> bool {
    candidate == root || is_strict_subpath(root, candidate)
}

/// Validate that `raw_path` lies inside `root` (or equals `root` when
/// `allow_root` is true). Rejects traversal (`..`, `.`), NUL bytes, and sibling
/// prefix collisions (`/tenants/a` vs `/tenants/ab`).
pub fn check_tenant_path(root: &str, raw_path: &str, allow_root: bool) -> FsResult<String> {
    let norm = normalize_strict_path(raw_path)?;
    if norm == root {
        if allow_root {
            return Ok(norm);
        }
        return Err(permission_denied(format!(
            "operation not permitted on tenant root '{}'",
            root
        )));
    }
    if is_strict_subpath(root, &norm) {
        return Ok(norm);
    }
    Err(permission_denied(format!(
        "cross-tenant access denied: '{}' is outside tenant root '{}'",
        raw_path, root
    )))
}

/// Validate a symlink target created at `link_path` so it can never resolve
/// outside `root` (whether absolute or relative).
pub fn check_tenant_symlink_target(root: &str, link_path: &str, target: &str) -> FsResult<()> {
    if target.is_empty() || target.contains('\0') {
        return Err(permission_denied("invalid symlink target"));
    }
    if target.starts_with('/') {
        let _ = check_tenant_path(root, target, true)?;
        return Ok(());
    }
    let norm_link = check_tenant_path(root, link_path, false)?;
    let parent = match norm_link.rfind('/') {
        Some(0) | None => "/",
        Some(idx) => &norm_link[..idx],
    };
    let mut stack: Vec<&str> = parent.split('/').filter(|s| !s.is_empty()).collect();
    let root_depth = root.split('/').filter(|s| !s.is_empty()).count();
    for seg in target.split('/') {
        match seg {
            "" | "." => continue,
            ".." => {
                if stack.len() <= root_depth {
                    return Err(permission_denied(format!(
                        "relative symlink target '{}' escapes tenant root '{}'",
                        target, root
                    )));
                }
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    let resolved = format!("/{}", stack.join("/"));
    if !is_within_root(root, &resolved) {
        return Err(permission_denied(format!(
            "symlink target '{}' resolves outside tenant root '{}'",
            target, root
        )));
    }
    Ok(())
}

/// Validate a glob pattern before executing `glob_status`: rejects traversal
/// and requires the static leading directory prefix to stay within `root`.
pub fn check_tenant_glob_pattern(root: &str, pattern: &str) -> FsResult<()> {
    if pattern.is_empty() || pattern.contains('\0') || !pattern.starts_with('/') {
        return Err(permission_denied("invalid glob pattern"));
    }
    let mut static_segments = Vec::new();
    let mut saw_meta = false;
    for seg in pattern.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Err(permission_denied(format!(
                "path traversal is forbidden in glob pattern '{}'",
                pattern
            )));
        }
        if !saw_meta {
            if seg.contains(['*', '?', '[', ']', '{', '}']) {
                saw_meta = true;
            } else {
                static_segments.push(seg);
            }
        }
    }
    let static_prefix = if static_segments.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", static_segments.join("/"))
    };
    if !is_within_root(root, &static_prefix) {
        return Err(permission_denied(format!(
            "glob pattern '{}' escapes tenant root '{}'",
            pattern, root
        )));
    }
    Ok(())
}

fn generate_tenant_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(4 + bytes.len() * 2);
    hex.push_str("rnx_");
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn tenant_principal_name(tenant_id: &str) -> String {
    format!("tenant:{tenant_id}")
}

/// Manages multi-tenant policies, live credential binding, per-tenant write
/// serialization, and RocksDB-backed crash-consistent quota accounting.
pub struct TenantManager {
    fs: MasterFilesystem,
    auth_registry: AuthRegistry,
    tenants: RwLock<HashMap<String, TenantEntry>>,
    locks: RwLock<HashMap<String, Arc<Mutex<()>>>>,
}

impl TenantManager {
    pub fn new(fs: MasterFilesystem, auth_registry: AuthRegistry) -> Self {
        Self {
            fs,
            auth_registry,
            tenants: RwLock::new(HashMap::new()),
            locks: RwLock::new(HashMap::new()),
        }
    }

    /// Restore all persisted tenant policies and active tokens from RocksDB
    /// `CF_COMMON` and reconcile exact usage directly from `FsDir`.
    pub fn load_from_store(&self) -> FsResult<()> {
        let rows = {
            let fs_dir = self.fs.fs_dir.read();
            fs_dir.store.list_tenants_raw()?
        };
        let mut loaded = HashMap::with_capacity(rows.len());
        for (tenant_id, payload) in rows {
            let record: PersistedTenantRecord = serde_json::from_slice(&payload).map_err(|e| {
                FsError::common(format!(
                    "failed to decode persisted tenant '{}': {}",
                    tenant_id, e
                ))
            })?;
            let usage = Self::compute_subtree_usage(&self.fs, &record.policy.root_prefix)?;
            if !record.policy.suspended {
                if let Some(token) = &record.token {
                    self.auth_registry
                        .upsert_principal(AuthPrincipal {
                            principal: tenant_principal_name(&record.policy.tenant_id),
                            token: token.clone(),
                            role: AuthRole::Tenant,
                            tenant_id: Some(record.policy.tenant_id.clone()),
                        })
                        .map_err(|e| FsError::common(e.to_string()))?;
                }
            } else {
                let _ = self.auth_registry.revoke_tenant(&record.policy.tenant_id);
            }
            loaded.insert(
                record.policy.tenant_id.clone(),
                TenantEntry { record, usage },
            );
        }
        *self.tenants.write() = loaded;
        Ok(())
    }

    /// Acquire the per-tenant mutation lock used to serialize quota check +
    /// filesystem mutation + usage accounting for a single tenant without
    /// blocking unrelated tenants.
    pub fn tenant_lock(&self, tenant_id: &str) -> Arc<Mutex<()>> {
        if let Some(lock) = self.locks.read().get(tenant_id) {
            return lock.clone();
        }
        let mut guard = self.locks.write();
        guard
            .entry(tenant_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// Returns the active policy for `tenant_id`, or `PermissionDenied` if the
    /// tenant does not exist or is currently suspended.
    pub fn active_policy(&self, tenant_id: &str) -> FsResult<TenantPolicy> {
        let guard = self.tenants.read();
        let entry = guard.get(tenant_id).ok_or_else(|| {
            permission_denied(format!("tenant '{}' is not registered", tenant_id))
        })?;
        if entry.record.policy.suspended {
            return Err(permission_denied(format!(
                "tenant '{}' is suspended",
                tenant_id
            )));
        }
        Ok(entry.record.policy.clone())
    }

    pub fn cached_usage(&self, tenant_id: &str) -> Option<TenantUsage> {
        self.tenants.read().get(tenant_id).map(|e| e.usage.clone())
    }

    pub fn policy(&self, tenant_id: &str) -> Option<TenantPolicy> {
        self.tenants
            .read()
            .get(tenant_id)
            .map(|e| e.record.policy.clone())
    }

    /// Verify that a candidate inode_id actually resolves to a path strictly
    /// inside `root_prefix`. Prevents cross-tenant `*_by_id` bypasses where a
    /// tenant submits a benign path with another tenant's `inode_id`.
    pub fn check_inode_within_root(
        &self,
        root_prefix: &str,
        inode_id: Option<i64>,
    ) -> FsResult<()> {
        let Some(id) = inode_id.filter(|&id| id > 0) else {
            return Ok(());
        };
        let resolved_path = {
            let fs_dir = self.fs.fs_dir.read();
            fs_dir.get_inode_path(id)
        }
        .map_err(|_| {
            permission_denied(format!(
                "inode {} is inaccessible or outside tenant root '{}'",
                id, root_prefix
            ))
        })?;
        let _ = check_tenant_path(root_prefix, &resolved_path, true)?;
        Ok(())
    }

    /// Create or update a tenant, create its isolated namespace root directory,
    /// persist to RocksDB, and sync live `AuthRegistry` credentials.
    pub fn upsert_tenant(&self, req: UpsertTenantRequest) -> FsResult<UpsertTenantResponse> {
        let tenant_id = validate_tenant_id(&req.tenant_id)?.to_string();
        let requested_root = req
            .root_prefix
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("/tenants/{tenant_id}"));
        let root_prefix = normalize_tenant_root(&requested_root)?;

        if let Some(tok) = &req.token {
            if tok.is_empty() || tok.len() > RPC_AUTH_MAX_TOKEN_LEN {
                return Err(FsError::invalid_argument(format!(
                    "tenant token must be 1..={} bytes",
                    RPC_AUTH_MAX_TOKEN_LEN
                )));
            }
        }

        let lock = self.tenant_lock(&tenant_id);
        let _tenant_guard = lock.lock();

        // Reject root prefix collisions with any OTHER tenant, and prevent
        // silently reparenting an existing tenant to a different root.
        let existing_record = {
            let guard = self.tenants.read();
            for (other_id, entry) in guard.iter() {
                if other_id != &tenant_id
                    && roots_overlap(&entry.record.policy.root_prefix, &root_prefix)
                {
                    return Err(FsError::invalid_argument(format!(
                        "tenant root_prefix '{}' overlaps with existing tenant '{}' ('{}')",
                        root_prefix, other_id, entry.record.policy.root_prefix
                    )));
                }
            }
            guard.get(&tenant_id).map(|e| e.record.clone())
        };

        if let Some(existing) = &existing_record {
            if existing.policy.root_prefix != root_prefix {
                return Err(FsError::invalid_argument(format!(
                    "cannot change root_prefix for existing tenant '{}' from '{}' to '{}'",
                    tenant_id, existing.policy.root_prefix, root_prefix
                )));
            }
        }

        // Ensure the tenant root directory exists in the filesystem.
        if !self.fs.exists(&root_prefix)? {
            let _ = self.fs.mkdir(&root_prefix, true)?;
        }

        let now_ms = LocalTime::mills() as i64;
        let created_at_ms = existing_record
            .as_ref()
            .map(|r| r.policy.created_at_ms)
            .unwrap_or(now_ms);
        let (stored_token, returned_token) = match (&existing_record, req.token) {
            (_, Some(explicit)) => (Some(explicit.clone()), Some(explicit)),
            (Some(existing), None) => (existing.token.clone(), None),
            (None, None) => {
                let generated = generate_tenant_token();
                (Some(generated.clone()), Some(generated))
            }
        };

        let policy = TenantPolicy {
            tenant_id: tenant_id.clone(),
            root_prefix: root_prefix.clone(),
            max_bytes: req.max_bytes,
            max_inodes: req.max_inodes,
            read_only: req.read_only,
            suspended: req.suspended,
            created_at_ms,
            updated_at_ms: now_ms,
        };
        let record = PersistedTenantRecord {
            policy: policy.clone(),
            token: stored_token.clone(),
        };

        self.persist_record(&record)?;

        if policy.suspended {
            self.auth_registry
                .revoke_tenant(&tenant_id)
                .map_err(|e| FsError::common(e.to_string()))?;
        } else if let Some(token) = &stored_token {
            self.auth_registry
                .upsert_principal(AuthPrincipal {
                    principal: tenant_principal_name(&tenant_id),
                    token: token.clone(),
                    role: AuthRole::Tenant,
                    tenant_id: Some(tenant_id.clone()),
                })
                .map_err(|e| FsError::common(e.to_string()))?;
        }

        let usage = Self::compute_subtree_usage(&self.fs, &root_prefix)?;
        self.tenants.write().insert(
            tenant_id,
            TenantEntry {
                record,
                usage: usage.clone(),
            },
        );

        Ok(UpsertTenantResponse {
            policy,
            usage,
            token: returned_token,
        })
    }

    /// Immediately suspend a tenant and revoke all live credentials without
    /// deleting any tenant data.
    pub fn suspend_tenant(&self, tenant_id: &str) -> FsResult<Option<TenantSnapshot>> {
        let tenant_id = validate_tenant_id(tenant_id)?.to_string();
        let lock = self.tenant_lock(&tenant_id);
        let _tenant_guard = lock.lock();

        let mut record = match self.tenants.read().get(&tenant_id) {
            Some(entry) => entry.record.clone(),
            None => return Ok(None),
        };
        record.policy.suspended = true;
        record.policy.updated_at_ms = LocalTime::mills() as i64;
        self.persist_record(&record)?;

        self.auth_registry
            .revoke_tenant(&tenant_id)
            .map_err(|e| FsError::common(e.to_string()))?;

        let usage = Self::compute_subtree_usage(&self.fs, &record.policy.root_prefix)?;
        let snapshot = TenantSnapshot {
            policy: record.policy.clone(),
            usage: usage.clone(),
        };
        self.tenants
            .write()
            .insert(tenant_id, TenantEntry { record, usage });
        Ok(Some(snapshot))
    }

    /// Resume a suspended tenant and re-activate its stored (or newly rotated)
    /// credential in `AuthRegistry`.
    pub fn resume_tenant(
        &self,
        tenant_id: &str,
        new_token: Option<String>,
    ) -> FsResult<Option<UpsertTenantResponse>> {
        let tenant_id = validate_tenant_id(tenant_id)?.to_string();
        if let Some(tok) = &new_token {
            if tok.is_empty() || tok.len() > RPC_AUTH_MAX_TOKEN_LEN {
                return Err(FsError::invalid_argument(format!(
                    "tenant token must be 1..={} bytes",
                    RPC_AUTH_MAX_TOKEN_LEN
                )));
            }
        }
        let lock = self.tenant_lock(&tenant_id);
        let _tenant_guard = lock.lock();

        let mut record = match self.tenants.read().get(&tenant_id) {
            Some(entry) => entry.record.clone(),
            None => return Ok(None),
        };
        record.policy.suspended = false;
        record.policy.updated_at_ms = LocalTime::mills() as i64;
        let returned_token = if let Some(tok) = new_token {
            record.token = Some(tok.clone());
            Some(tok)
        } else {
            None
        };
        self.persist_record(&record)?;

        if let Some(token) = &record.token {
            self.auth_registry
                .upsert_principal(AuthPrincipal {
                    principal: tenant_principal_name(&tenant_id),
                    token: token.clone(),
                    role: AuthRole::Tenant,
                    tenant_id: Some(tenant_id.clone()),
                })
                .map_err(|e| FsError::common(e.to_string()))?;
        }

        let usage = Self::compute_subtree_usage(&self.fs, &record.policy.root_prefix)?;
        let resp = UpsertTenantResponse {
            policy: record.policy.clone(),
            usage: usage.clone(),
            token: returned_token,
        };
        self.tenants
            .write()
            .insert(tenant_id, TenantEntry { record, usage });
        Ok(Some(resp))
    }

    /// Remove tenant policy & revoke its credentials (data is retained on disk
    /// for safety / audit / customer export).
    pub fn delete_tenant(&self, tenant_id: &str) -> FsResult<bool> {
        let tenant_id = validate_tenant_id(tenant_id)?.to_string();
        let lock = self.tenant_lock(&tenant_id);
        let _tenant_guard = lock.lock();

        let existed = self.tenants.write().remove(&tenant_id).is_some();
        if !existed {
            return Ok(false);
        }
        {
            let fs_dir = self.fs.fs_dir.read();
            fs_dir.store.delete_tenant_raw(&tenant_id)?;
        }
        self.auth_registry
            .revoke_tenant(&tenant_id)
            .map_err(|e| FsError::common(e.to_string()))?;
        Ok(true)
    }

    /// Return authoritative ground-truth tenant usage reconciled directly from
    /// `FsDir` (safe for hourly billing/metering).
    pub fn get_tenant_reconciled(&self, tenant_id: &str) -> FsResult<Option<TenantSnapshot>> {
        let tenant_id = validate_tenant_id(tenant_id)?.to_string();
        let lock = self.tenant_lock(&tenant_id);
        let _tenant_guard = lock.lock();

        let root_prefix = match self.tenants.read().get(&tenant_id) {
            Some(entry) => entry.record.policy.root_prefix.clone(),
            None => return Ok(None),
        };
        let usage = Self::compute_subtree_usage(&self.fs, &root_prefix)?;
        let mut guard = self.tenants.write();
        if let Some(entry) = guard.get_mut(&tenant_id) {
            entry.usage = usage.clone();
            return Ok(Some(TenantSnapshot {
                policy: entry.record.policy.clone(),
                usage,
            }));
        }
        Ok(None)
    }

    pub fn list_tenants_reconciled(&self) -> FsResult<Vec<TenantSnapshot>> {
        let mut ids: Vec<String> = self.tenants.read().keys().cloned().collect();
        ids.sort();
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(snap) = self.get_tenant_reconciled(&id)? {
                out.push(snap);
            }
        }
        Ok(out)
    }

    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn check_inodes_locked(&self, tenant_id: &str, add_inodes: u64) -> FsResult<()> {
        if add_inodes == 0 {
            return Ok(());
        }
        let guard = self.tenants.read();
        let entry = guard.get(tenant_id).ok_or_else(|| {
            permission_denied(format!("tenant '{}' is not registered", tenant_id))
        })?;
        let projected = entry.usage.used_inodes.saturating_add(add_inodes);
        if projected > entry.record.policy.max_inodes {
            return Err(quota_exceeded(format!(
                "tenant '{}' inode quota exceeded: used={} + delta={} > max_inodes={}",
                tenant_id, entry.usage.used_inodes, add_inodes, entry.record.policy.max_inodes
            )));
        }
        Ok(())
    }

    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn check_bytes_locked(
        &self,
        tenant_id: &str,
        add_bytes: u64,
        require_headroom_when_zero: bool,
    ) -> FsResult<()> {
        let guard = self.tenants.read();
        let entry = guard.get(tenant_id).ok_or_else(|| {
            permission_denied(format!("tenant '{}' is not registered", tenant_id))
        })?;
        let max_bytes = entry.record.policy.max_bytes;
        let used_bytes = entry.usage.used_bytes;
        if add_bytes == 0 {
            if require_headroom_when_zero && used_bytes >= max_bytes {
                return Err(quota_exceeded(format!(
                    "tenant '{}' storage quota reached: used_bytes={} >= max_bytes={}",
                    tenant_id, used_bytes, max_bytes
                )));
            }
            return Ok(());
        }
        let projected = used_bytes.saturating_add(add_bytes);
        if projected > max_bytes {
            return Err(quota_exceeded(format!(
                "tenant '{}' storage quota exceeded: used_bytes={} + delta={} > max_bytes={}",
                tenant_id, used_bytes, add_bytes, max_bytes
            )));
        }
        Ok(())
    }

    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn apply_usage_delta_locked(&self, tenant_id: &str, bytes_delta: i128, inodes_delta: i128) {
        let mut guard = self.tenants.write();
        if let Some(entry) = guard.get_mut(tenant_id) {
            entry.usage.used_bytes = apply_signed_delta(entry.usage.used_bytes, bytes_delta);
            entry.usage.used_inodes = apply_signed_delta(entry.usage.used_inodes, inodes_delta);
        }
    }

    /// Recompute and cache exact subtree usage while caller already holds
    /// `self.tenant_lock(tenant_id)`.
    pub fn reconcile_locked(&self, tenant_id: &str, root_prefix: &str) -> FsResult<TenantUsage> {
        let usage = Self::compute_subtree_usage(&self.fs, root_prefix)?;
        if let Some(entry) = self.tenants.write().get_mut(tenant_id) {
            entry.usage = usage.clone();
        }
        Ok(usage)
    }

    /// Count how many missing directory/file segments under `root_prefix` will
    /// be created by a `mkdir(..., create_parent)` or `create_file(..., create_parent)`.
    pub fn count_missing_inodes(
        &self,
        root_prefix: &str,
        norm_path: &str,
        create_parent: bool,
    ) -> FsResult<u64> {
        if self.fs.exists(norm_path)? {
            return Ok(0);
        }
        if !create_parent {
            return Ok(1);
        }
        let mut missing = 1u64;
        let mut cur = norm_path;
        while let Some(idx) = cur.rfind('/') {
            if idx == 0 {
                break;
            }
            cur = &cur[..idx];
            if cur == root_prefix || !is_within_root(root_prefix, cur) {
                break;
            }
            if self.fs.exists(cur)? {
                break;
            }
            missing = missing.saturating_add(1);
        }
        Ok(missing)
    }

    /// Walk `root_prefix` iteratively without following symlinks and compute
    /// exact `(used_bytes, used_inodes)` from `FsDir`.
    ///
    /// - `used_inodes` counts every directory entry strictly below `root_prefix`
    ///   (prevents hard-link/dentry bombs).
    /// - `used_bytes` deduplicates regular files by `inode_id` so hard links do
    ///   not double-charge physical storage bytes.
    pub fn compute_subtree_usage(
        fs: &MasterFilesystem,
        root_prefix: &str,
    ) -> FsResult<TenantUsage> {
        if !fs.exists(root_prefix)? {
            return Ok(TenantUsage::default());
        }
        let mut queue = VecDeque::new();
        queue.push_back(root_prefix.to_string());
        let mut seen_file_inodes = HashSet::new();
        let mut used_bytes: u64 = 0;
        let mut used_inodes: u64 = 0;

        while let Some(dir) = queue.pop_front() {
            let children = match fs.list_status(&dir) {
                Ok(c) => c,
                Err(_) => continue,
            };
            for child in children {
                used_inodes = used_inodes.saturating_add(1);
                if child.is_dir && child.file_type != FileType::Link {
                    queue.push_back(child.path);
                } else if child.file_type != FileType::Link
                    && seen_file_inodes.insert(child.id)
                    && child.len > 0
                {
                    used_bytes = used_bytes.saturating_add(child.len as u64);
                }
            }
        }
        Ok(TenantUsage {
            used_bytes,
            used_inodes,
        })
    }

    fn persist_record(&self, record: &PersistedTenantRecord) -> FsResult<()> {
        let payload = serde_json::to_vec(record)
            .map_err(|e| FsError::common(format!("failed to encode tenant record: {e}")))?;
        let fs_dir = self.fs.fs_dir.read();
        fs_dir
            .store
            .put_tenant_raw(&record.policy.tenant_id, &payload)?;
        Ok(())
    }
}

fn apply_signed_delta(base: u64, delta: i128) -> u64 {
    if delta >= 0 {
        base.saturating_add(delta.min(u64::MAX as i128) as u64)
    } else {
        let sub = delta.unsigned_abs().min(u64::MAX as u128) as u64;
        base.saturating_sub(sub)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_path_validation_blocks_traversal_and_prefix_collisions() {
        let root = "/tenants/alpha";
        assert_eq!(
            check_tenant_path(root, "/tenants/alpha/data/f1.bin", false).unwrap(),
            "/tenants/alpha/data/f1.bin"
        );
        assert_eq!(
            check_tenant_path(root, "/tenants/alpha//data/", false).unwrap(),
            "/tenants/alpha/data"
        );
        assert!(check_tenant_path(root, "/tenants/alpha", true).is_ok());
        assert!(check_tenant_path(root, "/tenants/alpha", false).is_err());

        // Prefix collision must be blocked!
        assert!(check_tenant_path(root, "/tenants/alpha2/secret", true).is_err());
        assert!(check_tenant_path(root, "/tenants/alpha_other", true).is_err());
        assert!(check_tenant_path(root, "/tenants/beta/file", true).is_err());
        assert!(check_tenant_path(root, "/", true).is_err());
        assert!(check_tenant_path(root, "/.Trash/x", true).is_err());

        // Traversal and malformed paths must be blocked!
        assert!(check_tenant_path(root, "/tenants/alpha/../beta/secret", true).is_err());
        assert!(check_tenant_path(root, "/tenants/alpha/sub/../../beta", true).is_err());
        assert!(check_tenant_path(root, "/tenants/alpha/./file", true).is_err());
        assert!(check_tenant_path(root, "tenants/alpha/file", true).is_err());
        assert!(check_tenant_path(root, "/tenants/alpha/bad\0name", true).is_err());
    }

    #[test]
    fn symlink_and_glob_validation_block_escapes() {
        let root = "/tenants/alpha";
        assert!(check_tenant_symlink_target(root, "/tenants/alpha/l", "/tenants/alpha/f").is_ok());
        assert!(check_tenant_symlink_target(root, "/tenants/alpha/d/l", "../f").is_ok());
        assert!(check_tenant_symlink_target(root, "/tenants/alpha/l", "../beta/f").is_err());
        assert!(check_tenant_symlink_target(root, "/tenants/alpha/l", "/tenants/beta/f").is_err());
        assert!(
            check_tenant_symlink_target(root, "/tenants/alpha/l", "/tenants/alpha2/f").is_err()
        );

        assert!(check_tenant_glob_pattern(root, "/tenants/alpha/*.parquet").is_ok());
        assert!(check_tenant_glob_pattern(root, "/tenants/alpha/sub/*").is_ok());
        assert!(check_tenant_glob_pattern(root, "/tenants/*").is_err());
        assert!(check_tenant_glob_pattern(root, "/tenants/alpha*/f").is_err());
        assert!(check_tenant_glob_pattern(root, "/tenants/alpha/../beta/*").is_err());
    }
}
