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

//! Multi-tenant namespace isolation, hard byte/inode quota enforcement,
//! block-level authorization & uncommitted budget reservation, monotonic
//! fencing epochs, and Raft-replicated RocksDB persistence for Runix FS.

use crate::master::fs::MasterFilesystem;
use crate::master::meta::InodeId;
use curvine_core_error::ErrorImpl;
use curvine_error::{FsError, FsResult};
use curvine_model::FileType;
use curvine_net::net::AuthRole;
use curvine_rpc::security::{
    decode_token_sha256_hex, hash_token_sha256, hash_token_sha256_hex, AuthRegistry,
    RPC_AUTH_MAX_TOKEN_LEN,
};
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
    /// Monotonic fencing epoch preventing stale provisioning retries or
    /// delayed rollbacks from resurrecting a cancelled tenant or killing a
    /// newer paid lease.
    #[serde(default)]
    pub fencing_epoch: u64,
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
    /// Optional monotonic fencing epoch (e.g. Marketplace lease epoch). When
    /// provided, stale epochs are rejected and cannot clear a suspended state.
    #[serde(default)]
    pub fencing_epoch: Option<u64>,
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
            .field("fencing_epoch", &self.fencing_epoch)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .finish()
    }
}

/// Optional payload for `POST /api/admin/tenants/:tenant_id/suspend`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SuspendTenantRequest {
    /// Rollback-fencing guard: if set and the tenant's current `fencing_epoch`
    /// is strictly greater than `expected_epoch`, the suspend is rejected so a
    /// stale worker cannot kill a newer lease's active tenant.
    #[serde(default)]
    pub expected_epoch: Option<u64>,
    /// Floor for advancing `fencing_epoch` on cancellation suspend.
    #[serde(default)]
    pub min_epoch: Option<u64>,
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
    /// Hex-encoded SHA-256 digest of the tenant bearer token. Plaintext tokens
    /// are NEVER written to RocksDB or Raft journal entries.
    #[serde(default)]
    token_sha256: Option<String>,
}

impl fmt::Debug for PersistedTenantRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PersistedTenantRecord")
            .field("policy", &self.policy)
            .field("token_sha256", &self.token_sha256.as_ref().map(|_| "***"))
            .finish()
    }
}

#[derive(Clone)]
struct BlockGrant {
    tenant_id: String,
    max_bytes: u64,
}

#[derive(Clone)]
struct TenantEntry {
    record: PersistedTenantRecord,
    usage: TenantUsage,
    reserved_bytes: u64,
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
    if raw.contains(['*', '?', '[', ']', '{', '}']) {
        return Err(FsError::invalid_argument(
            "tenant root_prefix cannot contain glob metacharacters",
        ));
    }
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
/// outside `root` — even if the symlink or an ancestor directory is later
/// renamed or hard-linked to a shallower depth within `root`.
///
/// Absolute targets must stay strictly within `root` without `.`/`..`;
/// relative targets must not contain `..` segments.
pub fn check_tenant_symlink_target(root: &str, link_path: &str, target: &str) -> FsResult<()> {
    if target.is_empty() || target.contains('\0') {
        return Err(permission_denied("invalid symlink target"));
    }
    let _ = check_tenant_path(root, link_path, false)?;
    if target.starts_with('/') {
        let _ = check_tenant_path(root, target, true)?;
        return Ok(());
    }
    for seg in target.split('/') {
        if seg == ".." {
            return Err(permission_denied(format!(
                "relative symlink target '{}' containing '..' is forbidden in tenant namespace '{}'",
                target, root
            )));
        }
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

#[derive(Default)]
struct TenantState {
    tenants: HashMap<String, TenantEntry>,
    block_grants: HashMap<i64, BlockGrant>,
}

/// Manages multi-tenant policies, live credential binding, per-tenant write
/// serialization, uncommitted block budget reservations, and Raft-replicated
/// RocksDB persistence.
///
/// Both `tenants` and `block_grants` live under a single `RwLock<TenantState>`,
/// making AB-BA lock-order deadlocks between tenant policies and block grants
/// structurally impossible.
pub struct TenantManager {
    fs: MasterFilesystem,
    auth_registry: AuthRegistry,
    /// Global lock serializing tenant creation/update/delete/reload so
    /// concurrent `upsert_tenant` calls can never race past `roots_overlap`.
    admin_lock: Mutex<()>,
    state: RwLock<TenantState>,
    locks: RwLock<HashMap<String, Arc<Mutex<()>>>>,
}

impl TenantManager {
    pub fn new(fs: MasterFilesystem, auth_registry: AuthRegistry) -> Self {
        Self {
            fs,
            auth_registry,
            admin_lock: Mutex::new(()),
            state: RwLock::new(TenantState::default()),
            locks: RwLock::new(HashMap::new()),
        }
    }

    /// Restore all persisted tenant policies and active tokens from RocksDB
    /// `CF_COMMON` and reconcile exact usage directly from `FsDir`.
    ///
    /// Used at Master startup and on Raft snapshot restore (`apply_snapshot0`).
    /// Atomically replaces all `AuthRole::Tenant` entries in `auth_registry` so
    /// suspended or deleted tenants from a snapshot restore can never retain
    /// stale credentials.
    pub fn load_from_store(&self) -> FsResult<()> {
        let _admin_guard = self.admin_lock.lock();
        let rows = {
            let fs_dir = self.fs.fs_dir.read();
            fs_dir.store.list_tenants_raw()?
        };
        let mut loaded = HashMap::with_capacity(rows.len());
        let mut active_principals = Vec::new();
        for (tenant_id, payload) in rows {
            let record: PersistedTenantRecord = serde_json::from_slice(&payload).map_err(|e| {
                FsError::common(format!(
                    "failed to decode persisted tenant '{}': {}",
                    tenant_id, e
                ))
            })?;
            let usage = Self::compute_subtree_usage(&self.fs, &record.policy.root_prefix)?;
            if !record.policy.suspended {
                if let Some(hex_digest) = &record.token_sha256 {
                    let digest = decode_token_sha256_hex(hex_digest).ok_or_else(|| {
                        FsError::common(format!(
                            "corrupted token_sha256 for persisted tenant '{}'",
                            record.policy.tenant_id
                        ))
                    })?;
                    active_principals.push((
                        tenant_principal_name(&record.policy.tenant_id),
                        digest,
                        record.policy.tenant_id.clone(),
                    ));
                }
            }
            loaded.insert(
                record.policy.tenant_id.clone(),
                TenantEntry {
                    record,
                    usage,
                    reserved_bytes: 0,
                },
            );
        }
        self.auth_registry
            .replace_tenant_principal_hashes(active_principals)
            .map_err(|e| FsError::common(e.to_string()))?;
        let mut state = self.state.write();
        state.block_grants.clear();
        state.tenants = loaded;
        Ok(())
    }

    /// Incrementally reload a single tenant from RocksDB `CF_COMMON` after a
    /// Raft `JournalEntry::TenantState` replay.
    ///
    /// Never clears unrelated tenants' `reserved_bytes` or `block_grants`, and
    /// preserves the target tenant's own active `reserved_bytes` /
    /// `block_grants` across non-suspending policy updates.
    pub fn reload_tenant_from_store(&self, tenant_id: &str) -> FsResult<()> {
        let _admin_guard = self.admin_lock.lock();
        let lock = self.tenant_lock(tenant_id);
        let _tenant_guard = lock.lock();

        let raw = {
            let fs_dir = self.fs.fs_dir.read();
            fs_dir.store.get_tenant_raw(tenant_id)?
        };
        let Some(payload) = raw else {
            self.auth_registry
                .revoke_tenant(tenant_id)
                .map_err(|e| FsError::common(e.to_string()))?;
            let mut state = self.state.write();
            state
                .block_grants
                .retain(|_, grant| grant.tenant_id != tenant_id);
            state.tenants.remove(tenant_id);
            return Ok(());
        };

        let record: PersistedTenantRecord = serde_json::from_slice(&payload).map_err(|e| {
            FsError::common(format!(
                "failed to decode persisted tenant '{}': {}",
                tenant_id, e
            ))
        })?;
        let usage = Self::compute_subtree_usage(&self.fs, &record.policy.root_prefix)?;
        if record.policy.suspended {
            self.auth_registry
                .revoke_tenant(tenant_id)
                .map_err(|e| FsError::common(e.to_string()))?;
            let mut state = self.state.write();
            state
                .block_grants
                .retain(|_, grant| grant.tenant_id != tenant_id);
            state.tenants.insert(
                record.policy.tenant_id.clone(),
                TenantEntry {
                    record,
                    usage,
                    reserved_bytes: 0,
                },
            );
            return Ok(());
        }

        if let Some(hex_digest) = &record.token_sha256 {
            let digest = decode_token_sha256_hex(hex_digest).ok_or_else(|| {
                FsError::common(format!(
                    "corrupted token_sha256 for persisted tenant '{}'",
                    record.policy.tenant_id
                ))
            })?;
            self.auth_registry
                .upsert_principal_hash(
                    tenant_principal_name(&record.policy.tenant_id),
                    digest,
                    AuthRole::Tenant,
                    Some(record.policy.tenant_id.clone()),
                )
                .map_err(|e| FsError::common(e.to_string()))?;
        }

        let mut state = self.state.write();
        let preserved_reserved = state
            .tenants
            .get(&record.policy.tenant_id)
            .map(|e| e.reserved_bytes)
            .unwrap_or(0);
        state.tenants.insert(
            record.policy.tenant_id.clone(),
            TenantEntry {
                record,
                usage,
                reserved_bytes: preserved_reserved,
            },
        );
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
        let state = self.state.read();
        let entry = state.tenants.get(tenant_id).ok_or_else(|| {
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
        self.state
            .read()
            .tenants
            .get(tenant_id)
            .map(|e| e.usage.clone())
    }

    pub fn cached_reserved_bytes(&self, tenant_id: &str) -> Option<u64> {
        self.state
            .read()
            .tenants
            .get(tenant_id)
            .map(|e| e.reserved_bytes)
    }

    pub fn policy(&self, tenant_id: &str) -> Option<TenantPolicy> {
        self.state
            .read()
            .tenants
            .get(tenant_id)
            .map(|e| e.record.policy.clone())
    }

    /// Verify that a candidate `inode_id` resolves to a path strictly inside
    /// `root_prefix`. Prevents cross-tenant `*_by_id` bypasses.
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

    /// Verify that a path does not resolve through a bind-view mount pointing
    /// outside `root_prefix`.
    pub fn check_resolved_within_root(
        &self,
        root_prefix: &str,
        raw_path: &str,
        allow_root: bool,
    ) -> FsResult<String> {
        let norm = check_tenant_path(root_prefix, raw_path, allow_root)?;
        let resolved = self.fs.canonical_cv_path_for(&norm)?;
        let _ = check_tenant_path(root_prefix, &resolved, allow_root)?;
        Ok(norm)
    }

    /// Reserve uncommitted byte budget for a newly allocated block `block_id`
    /// so a tenant cannot write unbounded data directly to Workers without
    /// calling `CompleteFile`.
    ///
    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn reserve_block_locked(
        &self,
        tenant_id: &str,
        block_id: i64,
        requested_block_size: u64,
    ) -> FsResult<u64> {
        let mut state = self.state.write();
        if let Some(existing_grant) = state.block_grants.get(&block_id) {
            if existing_grant.tenant_id == tenant_id {
                return Ok(existing_grant.max_bytes);
            }
            return Err(permission_denied(format!(
                "block {} is already reserved by another tenant",
                block_id
            )));
        }
        let (max_bytes, used_bytes, reserved_bytes) = {
            let entry = state.tenants.get(tenant_id).ok_or_else(|| {
                permission_denied(format!("tenant '{}' is not registered", tenant_id))
            })?;
            (
                entry.record.policy.max_bytes,
                entry.usage.used_bytes,
                entry.reserved_bytes,
            )
        };
        let total_accounted = used_bytes.saturating_add(reserved_bytes);
        let remaining = max_bytes.saturating_sub(total_accounted);
        if remaining == 0 {
            return Err(quota_exceeded(format!(
                "tenant '{}' storage quota exhausted (used={} + reserved={} >= max_bytes={})",
                tenant_id, used_bytes, reserved_bytes, max_bytes
            )));
        }
        let grant_bytes = requested_block_size.max(1).min(remaining);
        state.block_grants.insert(
            block_id,
            BlockGrant {
                tenant_id: tenant_id.to_string(),
                max_bytes: grant_bytes,
            },
        );
        if let Some(entry) = state.tenants.get_mut(tenant_id) {
            entry.reserved_bytes = entry.reserved_bytes.saturating_add(grant_bytes);
        }
        Ok(grant_bytes)
    }

    /// Release uncommitted block reservations once blocks are committed,
    /// truncated, or deleted.
    ///
    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn release_blocks_locked(&self, tenant_id: &str, block_ids: &[i64]) {
        if block_ids.is_empty() {
            return;
        }
        let mut state = self.state.write();
        let mut released: u64 = 0;
        for id in block_ids {
            if state
                .block_grants
                .get(id)
                .is_some_and(|grant| grant.tenant_id == tenant_id)
            {
                if let Some(grant) = state.block_grants.remove(id) {
                    released = released.saturating_add(grant.max_bytes);
                }
            }
        }
        if released > 0 {
            if let Some(entry) = state.tenants.get_mut(tenant_id) {
                entry.reserved_bytes = entry.reserved_bytes.saturating_sub(released);
            }
        }
    }

    /// Reconcile uncommitted block reservations for a single inode against the
    /// authoritative block list in `FsDir`.
    ///
    /// Only releases grants whose block is either absent from `file.blocks`
    /// (deleted, truncated, or removed via `release_unwritten_block`) or
    /// committed with `len > 0`. Any lingering uncommitted `len <= 0` block
    /// keeps its grant and `reserved_bytes` intact.
    ///
    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn reconcile_inode_block_grants_locked(&self, tenant_id: &str, inode_id: i64) {
        if inode_id <= 0 {
            return;
        }
        // Inspect FsDir BEFORE acquiring `self.state` to preserve strict lock order.
        let uncommitted_ids: HashSet<i64> = {
            let fs_dir = self.fs.fs_dir.read();
            match fs_dir.store.get_inode(inode_id, None) {
                Ok(Some(inode)) => match inode.as_file_ref() {
                    Ok(file) => file
                        .blocks
                        .iter()
                        .filter(|b| b.len == 0)
                        .map(|b| b.id)
                        .collect(),
                    Err(_) => HashSet::new(),
                },
                Ok(None) => HashSet::new(),
                // Fail-closed on transient metadata read error: keep grants intact.
                Err(_) => return,
            }
        };
        let mut state = self.state.write();
        let mut released: u64 = 0;
        state.block_grants.retain(|&bid, grant| {
            if grant.tenant_id == tenant_id
                && InodeId::get_id(bid) == inode_id
                && !uncommitted_ids.contains(&bid)
            {
                released = released.saturating_add(grant.max_bytes);
                false
            } else {
                true
            }
        });
        if released > 0 {
            if let Some(entry) = state.tenants.get_mut(tenant_id) {
                entry.reserved_bytes = entry.reserved_bytes.saturating_sub(released);
            }
        }
    }

    /// Reconcile all block grants belonging to `tenant_id` after a recursive
    /// directory delete, releasing only grants whose inode no longer exists or
    /// whose block was removed/committed.
    ///
    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn reconcile_tenant_orphaned_grants_locked(&self, tenant_id: &str) {
        let inode_ids: Vec<i64> = {
            let state = self.state.read();
            let mut set = HashSet::new();
            for (&bid, grant) in &state.block_grants {
                if grant.tenant_id == tenant_id {
                    set.insert(InodeId::get_id(bid));
                }
            }
            set.into_iter().collect()
        };
        for inode_id in inode_ids {
            self.reconcile_inode_block_grants_locked(tenant_id, inode_id);
        }
    }

    /// Release all uncommitted block reservations belonging to a single inode
    /// unconditionally (use only when the inode is known to be deleted or
    /// truncated).
    ///
    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn release_inode_blocks_locked(&self, tenant_id: &str, inode_id: i64) {
        if inode_id <= 0 {
            return;
        }
        let mut state = self.state.write();
        let mut released: u64 = 0;
        state.block_grants.retain(|&bid, grant| {
            if grant.tenant_id == tenant_id && InodeId::get_id(bid) == inode_id {
                released = released.saturating_add(grant.max_bytes);
                false
            } else {
                true
            }
        });
        if released > 0 {
            if let Some(entry) = state.tenants.get_mut(tenant_id) {
                entry.reserved_bytes = entry.reserved_bytes.saturating_sub(released);
            }
        }
    }

    /// Authorize a Worker data-plane `ReadBlock` / `WriteBlock` /
    /// `WriteBlocksBatch` request for `tenant_id` on `block_id`.
    ///
    /// Enforces:
    /// 1. Tenant exists and is NOT suspended (instant revocation even on
    ///    long-lived keep-alive Worker TCP connections).
    /// 2. Write rejected if `policy.read_only`.
    /// 3. `block_id` deterministically maps via `InodeId::get_id(block_id)` to
    ///    an inode strictly inside `policy.root_prefix` (zero cross-tenant
    ///    block read or overwrite).
    /// 4. Returns the hard maximum bytes the Worker may accept for this block.
    pub fn authorize_block(&self, tenant_id: &str, block_id: i64, is_write: bool) -> FsResult<u64> {
        let policy = self.active_policy(tenant_id)?;
        if is_write && policy.read_only {
            return Err(FsError::read_only_msg(format!(
                "tenant '{}' is read-only",
                tenant_id
            )));
        }
        let inode_id = InodeId::get_id(block_id);
        if inode_id <= 0 {
            return Err(permission_denied(format!(
                "invalid block_id {} for tenant '{}'",
                block_id, tenant_id
            )));
        }
        self.check_inode_within_root(&policy.root_prefix, Some(inode_id))?;

        // Cross-check in-memory block grants first.
        if let Some(grant) = self.state.read().block_grants.get(&block_id) {
            if grant.tenant_id != tenant_id {
                return Err(permission_denied(format!(
                    "block {} does not belong to tenant '{}'",
                    block_id, tenant_id
                )));
            }
            return Ok(grant.max_bytes);
        }

        // Committed or post-restart block: verify the inode actually exists in
        // FsDir and derive the safe byte cap from remaining tenant quota.
        let file_block_size = {
            let fs_dir = self.fs.fs_dir.read();
            let inode = fs_dir.store.get_inode(inode_id, None)?.ok_or_else(|| {
                permission_denied(format!(
                    "inode {} for block {} not found",
                    inode_id, block_id
                ))
            })?;
            let file = inode.as_file_ref()?;
            if !file.blocks.iter().any(|b| b.id == block_id) {
                return Err(permission_denied(format!(
                    "block {} is not allocated to inode {}",
                    block_id, inode_id
                )));
            }
            if !is_write {
                return Ok(file.block_size as u64);
            }
            file.block_size as u64
        };

        // Write path without an active in-memory grant (e.g. Master restarted
        // mid-write): bound by remaining tenant quota.
        let lock = self.tenant_lock(tenant_id);
        let _guard = lock.lock();
        self.reserve_block_locked(tenant_id, block_id, file_block_size)
    }

    /// Create or update a tenant, create its isolated namespace root directory,
    /// replicate via Raft + RocksDB, and sync live `AuthRegistry` credentials.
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

        // Global admin_lock prevents concurrent `upsert_tenant` calls from
        // racing past the `roots_overlap` check.
        let _admin_guard = self.admin_lock.lock();
        let lock = self.tenant_lock(&tenant_id);
        let _tenant_guard = lock.lock();

        let existing_record = {
            let state = self.state.read();
            for (other_id, entry) in state.tenants.iter() {
                if other_id != &tenant_id
                    && roots_overlap(&entry.record.policy.root_prefix, &root_prefix)
                {
                    return Err(FsError::invalid_argument(format!(
                        "tenant root_prefix '{}' overlaps with existing tenant '{}' ('{}')",
                        root_prefix, other_id, entry.record.policy.root_prefix
                    )));
                }
            }
            state.tenants.get(&tenant_id).map(|e| e.record.clone())
        };

        if let Some(existing) = &existing_record {
            if existing.policy.root_prefix != root_prefix {
                return Err(FsError::invalid_argument(format!(
                    "cannot change root_prefix for existing tenant '{}' from '{}' to '{}'",
                    tenant_id, existing.policy.root_prefix, root_prefix
                )));
            }
            // A suspended tenant (including a durable cancellation tombstone)
            // may NEVER be reactivated via `upsert_tenant`; reactivation must
            // go through the explicit `resume_tenant` endpoint.
            if existing.policy.suspended && !req.suspended {
                return Err(FsError::invalid_argument(format!(
                    "fencing_conflict: suspended tenant '{}' cannot be reactivated via upsert_tenant; use resume endpoint",
                    tenant_id
                )));
            }
            if let Some(incoming_epoch) = req.fencing_epoch {
                if incoming_epoch < existing.policy.fencing_epoch {
                    return Err(FsError::invalid_argument(format!(
                        "fencing_conflict: stale fencing_epoch {} < current {} for tenant '{}'",
                        incoming_epoch, existing.policy.fencing_epoch, tenant_id
                    )));
                }
            }
        }

        // Ensure the tenant root directory exists in the filesystem.
        // Refuse creating a brand-new tenant on a non-empty existing directory
        // so a newly provisioned tenant can never silently inherit retained
        // data from a previously deleted tenant.
        if !self.fs.exists(&root_prefix)? {
            let _ = self.fs.mkdir(&root_prefix, true)?;
        } else if existing_record.is_none() && !self.fs.list_status(&root_prefix)?.is_empty() {
            return Err(FsError::invalid_argument(format!(
                "refusing to create new tenant '{}' on non-empty directory '{}'",
                tenant_id, root_prefix
            )));
        }

        let now_ms = LocalTime::mills() as i64;
        let created_at_ms = existing_record
            .as_ref()
            .map(|r| r.policy.created_at_ms)
            .unwrap_or(now_ms);
        let next_epoch = match (&existing_record, req.fencing_epoch) {
            (Some(existing), Some(incoming)) => existing.policy.fencing_epoch.max(incoming),
            (Some(existing), None) => existing.policy.fencing_epoch,
            (None, Some(incoming)) => incoming,
            (None, None) => 0,
        };

        let (stored_hash_hex, stored_hash_bytes, returned_token) =
            match (&existing_record, req.token) {
                (_, Some(explicit)) => {
                    let bytes = hash_token_sha256(&explicit);
                    (
                        Some(hash_token_sha256_hex(&explicit)),
                        Some(bytes),
                        Some(explicit),
                    )
                }
                (Some(existing), None) => {
                    let bytes = existing
                        .token_sha256
                        .as_deref()
                        .and_then(decode_token_sha256_hex);
                    (existing.token_sha256.clone(), bytes, None)
                }
                (None, None) => {
                    let generated = generate_tenant_token();
                    let bytes = hash_token_sha256(&generated);
                    (
                        Some(hash_token_sha256_hex(&generated)),
                        Some(bytes),
                        Some(generated),
                    )
                }
            };

        let policy = TenantPolicy {
            tenant_id: tenant_id.clone(),
            root_prefix: root_prefix.clone(),
            max_bytes: req.max_bytes,
            max_inodes: req.max_inodes,
            read_only: req.read_only,
            suspended: req.suspended,
            fencing_epoch: next_epoch,
            created_at_ms,
            updated_at_ms: now_ms,
        };
        let record = PersistedTenantRecord {
            policy: policy.clone(),
            token_sha256: stored_hash_hex,
        };

        // Validate credential uniqueness BEFORE persisting so a duplicate token
        // cannot write a half-active record to Raft/RocksDB.
        if !policy.suspended {
            if let Some(digest) = stored_hash_bytes {
                self.auth_registry
                    .upsert_principal_hash(
                        tenant_principal_name(&tenant_id),
                        digest,
                        AuthRole::Tenant,
                        Some(tenant_id.clone()),
                    )
                    .map_err(|e| FsError::invalid_argument(e.to_string()))?;
            }
        }

        if let Err(err) = self.persist_record(&record) {
            // Roll back auth_registry on persistence failure.
            if let Some(prev) = &existing_record {
                if prev.policy.suspended {
                    let _ = self.auth_registry.revoke_tenant(&tenant_id);
                } else if let Some(prev_bytes) = prev
                    .token_sha256
                    .as_deref()
                    .and_then(decode_token_sha256_hex)
                {
                    let _ = self.auth_registry.upsert_principal_hash(
                        tenant_principal_name(&tenant_id),
                        prev_bytes,
                        AuthRole::Tenant,
                        Some(tenant_id.clone()),
                    );
                }
            } else {
                let _ = self.auth_registry.revoke_tenant(&tenant_id);
            }
            return Err(err);
        }

        if policy.suspended {
            self.auth_registry
                .revoke_tenant(&tenant_id)
                .map_err(|e| FsError::common(e.to_string()))?;
        }

        let usage = Self::compute_subtree_usage(&self.fs, &root_prefix)?;
        let mut state = self.state.write();
        let prev_reserved = if policy.suspended {
            state
                .block_grants
                .retain(|_, grant| grant.tenant_id != tenant_id);
            0
        } else {
            state
                .tenants
                .get(&tenant_id)
                .map(|e| e.reserved_bytes)
                .unwrap_or(0)
        };
        state.tenants.insert(
            tenant_id,
            TenantEntry {
                record,
                usage: usage.clone(),
                reserved_bytes: prev_reserved,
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
        self.suspend_tenant_fenced(tenant_id, SuspendTenantRequest::default())
    }

    pub fn suspend_tenant_fenced(
        &self,
        tenant_id: &str,
        req: SuspendTenantRequest,
    ) -> FsResult<Option<TenantSnapshot>> {
        let tenant_id = validate_tenant_id(tenant_id)?.to_string();
        let _admin_guard = self.admin_lock.lock();
        let lock = self.tenant_lock(&tenant_id);
        let _tenant_guard = lock.lock();

        let existing = self
            .state
            .read()
            .tenants
            .get(&tenant_id)
            .map(|entry| entry.record.clone());

        let Some(mut record) = existing else {
            // When cancellation arrives before a delayed `upsert_tenant`
            // reaches Master (`min_epoch.is_some()`), persist a durable
            // suspended tombstone without creating any filesystem directory so
            // delayed provisioning calls can never resurrect the tenant.
            let Some(min_ep) = req.min_epoch else {
                return Ok(None);
            };
            let root_prefix = normalize_tenant_root(&format!("/tenants/{tenant_id}"))?;
            {
                let state = self.state.read();
                for (other_id, entry) in state.tenants.iter() {
                    if other_id != &tenant_id
                        && roots_overlap(&entry.record.policy.root_prefix, &root_prefix)
                    {
                        return Err(FsError::invalid_argument(format!(
                            "tenant tombstone root_prefix '{}' overlaps with existing tenant '{}' ('{}')",
                            root_prefix, other_id, entry.record.policy.root_prefix
                        )));
                    }
                }
            }
            let now_ms = LocalTime::mills() as i64;
            let policy = TenantPolicy {
                tenant_id: tenant_id.clone(),
                root_prefix,
                max_bytes: 0,
                max_inodes: 0,
                read_only: true,
                suspended: true,
                fencing_epoch: min_ep.saturating_add(1),
                created_at_ms: now_ms,
                updated_at_ms: now_ms,
            };
            let tombstone = PersistedTenantRecord {
                policy: policy.clone(),
                token_sha256: None,
            };
            self.persist_record(&tombstone)?;
            self.auth_registry
                .revoke_tenant(&tenant_id)
                .map_err(|e| FsError::common(e.to_string()))?;
            let usage = TenantUsage::default();
            let mut state = self.state.write();
            state
                .block_grants
                .retain(|_, grant| grant.tenant_id != tenant_id);
            state.tenants.insert(
                tenant_id,
                TenantEntry {
                    record: tombstone,
                    usage: usage.clone(),
                    reserved_bytes: 0,
                },
            );
            return Ok(Some(TenantSnapshot { policy, usage }));
        };

        if let Some(expected) = req.expected_epoch {
            if record.policy.fencing_epoch > expected {
                return Err(FsError::invalid_argument(format!(
                    "fencing_conflict: stale rollback expected_epoch {} < current {} for tenant '{}'",
                    expected, record.policy.fencing_epoch, tenant_id
                )));
            }
        }
        record.policy.suspended = true;
        record.policy.fencing_epoch = record
            .policy
            .fencing_epoch
            .max(req.min_epoch.unwrap_or(0))
            .saturating_add(1);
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
        let mut state = self.state.write();
        state
            .block_grants
            .retain(|_, grant| grant.tenant_id != tenant_id);
        state.tenants.insert(
            tenant_id,
            TenantEntry {
                record,
                usage,
                reserved_bytes: 0,
            },
        );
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
        let _admin_guard = self.admin_lock.lock();
        let lock = self.tenant_lock(&tenant_id);
        let _tenant_guard = lock.lock();

        let mut record = match self.state.read().tenants.get(&tenant_id) {
            Some(entry) => entry.record.clone(),
            None => return Ok(None),
        };
        if !self.fs.exists(&record.policy.root_prefix)? {
            let _ = self.fs.mkdir(&record.policy.root_prefix, true)?;
        }
        record.policy.suspended = false;
        record.policy.fencing_epoch = record.policy.fencing_epoch.saturating_add(1);
        record.policy.updated_at_ms = LocalTime::mills() as i64;
        let (returned_token, hash_bytes) = if let Some(tok) = new_token {
            let bytes = hash_token_sha256(&tok);
            record.token_sha256 = Some(hash_token_sha256_hex(&tok));
            (Some(tok), Some(bytes))
        } else {
            let bytes = record
                .token_sha256
                .as_deref()
                .and_then(decode_token_sha256_hex);
            (None, bytes)
        };
        if let Some(digest) = hash_bytes {
            self.auth_registry
                .upsert_principal_hash(
                    tenant_principal_name(&tenant_id),
                    digest,
                    AuthRole::Tenant,
                    Some(tenant_id.clone()),
                )
                .map_err(|e| FsError::invalid_argument(e.to_string()))?;
        }
        if let Err(err) = self.persist_record(&record) {
            let _ = self.auth_registry.revoke_tenant(&tenant_id);
            return Err(err);
        }

        let usage = Self::compute_subtree_usage(&self.fs, &record.policy.root_prefix)?;
        let resp = UpsertTenantResponse {
            policy: record.policy.clone(),
            usage: usage.clone(),
            token: returned_token,
        };
        self.state.write().tenants.insert(
            tenant_id,
            TenantEntry {
                record,
                usage,
                reserved_bytes: 0,
            },
        );
        Ok(Some(resp))
    }

    /// Remove tenant policy & revoke its credentials (data is retained on disk
    /// for safety / audit / customer export).
    ///
    /// Persists deletion to RocksDB + Raft FIRST before removing in-memory
    /// state so a storage failure never produces split-brain revival on restart.
    pub fn delete_tenant(&self, tenant_id: &str) -> FsResult<bool> {
        let tenant_id = validate_tenant_id(tenant_id)?.to_string();
        let _admin_guard = self.admin_lock.lock();
        let lock = self.tenant_lock(&tenant_id);
        let _tenant_guard = lock.lock();

        if !self.state.read().tenants.contains_key(&tenant_id) {
            return Ok(false);
        }
        {
            let fs_dir = self.fs.fs_dir.write();
            fs_dir.store.delete_tenant_raw(&tenant_id)?;
            fs_dir
                .journal_writer
                .log_tenant_state(&fs_dir, tenant_id.clone(), None)?;
        }
        self.auth_registry
            .revoke_tenant(&tenant_id)
            .map_err(|e| FsError::common(e.to_string()))?;
        let mut state = self.state.write();
        state
            .block_grants
            .retain(|_, grant| grant.tenant_id != tenant_id);
        state.tenants.remove(&tenant_id);
        Ok(true)
    }

    /// Return authoritative ground-truth tenant usage reconciled directly from
    /// `FsDir` (safe for hourly billing/metering).
    pub fn get_tenant_reconciled(&self, tenant_id: &str) -> FsResult<Option<TenantSnapshot>> {
        let tenant_id = validate_tenant_id(tenant_id)?.to_string();
        let lock = self.tenant_lock(&tenant_id);
        let _tenant_guard = lock.lock();

        let root_prefix = match self.state.read().tenants.get(&tenant_id) {
            Some(entry) => entry.record.policy.root_prefix.clone(),
            None => return Ok(None),
        };
        let usage = Self::compute_subtree_usage(&self.fs, &root_prefix)?;
        let mut state = self.state.write();
        if let Some(entry) = state.tenants.get_mut(&tenant_id) {
            entry.usage = usage.clone();
            return Ok(Some(TenantSnapshot {
                policy: entry.record.policy.clone(),
                usage,
            }));
        }
        Ok(None)
    }

    pub fn list_tenants_reconciled(&self) -> FsResult<Vec<TenantSnapshot>> {
        let mut ids: Vec<String> = self.state.read().tenants.keys().cloned().collect();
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
        let state = self.state.read();
        let entry = state.tenants.get(tenant_id).ok_or_else(|| {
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

    /// Verify that a tenant has enough remaining quota to commit `add_bytes`
    /// (releasing reservations for `committing_block_ids`) AND still has at
    /// least 1 byte of headroom left to allocate a new block.
    ///
    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn check_add_block_headroom_locked(
        &self,
        tenant_id: &str,
        add_bytes: u64,
        committing_block_ids: &[i64],
    ) -> FsResult<()> {
        let state = self.state.read();
        let entry = state.tenants.get(tenant_id).ok_or_else(|| {
            permission_denied(format!("tenant '{}' is not registered", tenant_id))
        })?;
        let max_bytes = entry.record.policy.max_bytes;
        let projected_used = entry.usage.used_bytes.saturating_add(add_bytes);
        if projected_used > max_bytes {
            return Err(quota_exceeded(format!(
                "tenant '{}' storage quota exceeded: used_bytes={} + delta={} > max_bytes={}",
                tenant_id, entry.usage.used_bytes, add_bytes, max_bytes
            )));
        }
        let mut seen = HashSet::with_capacity(committing_block_ids.len());
        let mut releasing = 0u64;
        for &bid in committing_block_ids {
            if !seen.insert(bid) {
                continue;
            }
            if let Some(grant) = state.block_grants.get(&bid) {
                if grant.tenant_id == tenant_id {
                    releasing = releasing.saturating_add(grant.max_bytes);
                }
            }
        }
        let remaining_reserved = entry.reserved_bytes.saturating_sub(releasing);
        if projected_used.saturating_add(remaining_reserved) >= max_bytes {
            return Err(quota_exceeded(format!(
                "tenant '{}' storage quota exhausted: used={} + delta={} + reserved={} >= max_bytes={}",
                tenant_id, entry.usage.used_bytes, add_bytes, remaining_reserved, max_bytes
            )));
        }
        Ok(())
    }

    /// Compute exact `(bytes, inodes)` removed by deleting `target_path`
    /// without scanning the entire tenant root. Returns `Ok(None)` if any
    /// entry inside the subtree has `nlink > 1` (hard-linked file whose
    /// bytes might still be referenced elsewhere in the tenant namespace),
    /// signaling the caller to fall back to `reconcile_locked`.
    pub fn compute_deleted_subtree_delta(
        fs: &MasterFilesystem,
        target_path: &str,
    ) -> FsResult<Option<(u64, u64)>> {
        let root_status = match fs.file_status(target_path) {
            Ok(st) => st,
            Err(e) if matches!(e.kind(), curvine_error::ErrorKind::FileNotFound) => {
                return Ok(Some((0, 0)));
            }
            Err(e) => return Err(e),
        };
        if !root_status.is_dir || root_status.file_type == FileType::Link {
            if root_status.nlink > 1 {
                return Ok(None);
            }
            let bytes = if root_status.file_type == FileType::Link {
                0
            } else {
                root_status.len.max(0) as u64
            };
            return Ok(Some((bytes, 1)));
        }

        let mut queue = VecDeque::new();
        queue.push_back(root_status.path);
        let mut bytes: u64 = 0;
        let mut inodes: u64 = 1; // the directory itself
        while let Some(dir) = queue.pop_front() {
            let children = fs.list_status(&dir)?;
            for child in children {
                inodes = inodes.saturating_add(1);
                if child.is_dir && child.file_type != FileType::Link {
                    queue.push_back(child.path);
                } else if child.file_type != FileType::Link {
                    if child.nlink > 1 {
                        return Ok(None);
                    }
                    if child.len > 0 {
                        bytes = bytes.saturating_add(child.len as u64);
                    }
                }
            }
        }
        Ok(Some((bytes, inodes)))
    }

    /// Verify storage quota headroom including active uncommitted
    /// `reserved_bytes` (minus grants for `releasing_block_ids` being
    /// committed in this exact operation).
    ///
    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn check_bytes_locked(
        &self,
        tenant_id: &str,
        add_bytes: u64,
        require_headroom_when_zero: bool,
        releasing_block_ids: &[i64],
    ) -> FsResult<()> {
        let state = self.state.read();
        let entry = state.tenants.get(tenant_id).ok_or_else(|| {
            permission_denied(format!("tenant '{}' is not registered", tenant_id))
        })?;
        let max_bytes = entry.record.policy.max_bytes;
        let used_bytes = entry.usage.used_bytes;
        let mut seen = HashSet::with_capacity(releasing_block_ids.len());
        let mut releasing = 0u64;
        for &bid in releasing_block_ids {
            if !seen.insert(bid) {
                continue;
            }
            if let Some(grant) = state.block_grants.get(&bid) {
                if grant.tenant_id == tenant_id {
                    releasing = releasing.saturating_add(grant.max_bytes);
                }
            }
        }
        let effective_reserved = entry.reserved_bytes.saturating_sub(releasing);
        if add_bytes == 0 {
            if require_headroom_when_zero
                && used_bytes.saturating_add(effective_reserved) >= max_bytes
            {
                return Err(quota_exceeded(format!(
                    "tenant '{}' storage quota reached: used_bytes={} + reserved={} >= max_bytes={}",
                    tenant_id, used_bytes, effective_reserved, max_bytes
                )));
            }
            return Ok(());
        }
        let projected = used_bytes
            .saturating_add(effective_reserved)
            .saturating_add(add_bytes);
        if projected > max_bytes {
            return Err(quota_exceeded(format!(
                "tenant '{}' storage quota exceeded: used_bytes={} + reserved={} + delta={} > max_bytes={}",
                tenant_id, used_bytes, effective_reserved, add_bytes, max_bytes
            )));
        }
        Ok(())
    }

    /// Caller MUST hold `self.tenant_lock(tenant_id)`.
    pub fn apply_usage_delta_locked(&self, tenant_id: &str, bytes_delta: i128, inodes_delta: i128) {
        let mut state = self.state.write();
        if let Some(entry) = state.tenants.get_mut(tenant_id) {
            entry.usage.used_bytes = apply_signed_delta(entry.usage.used_bytes, bytes_delta);
            entry.usage.used_inodes = apply_signed_delta(entry.usage.used_inodes, inodes_delta);
        }
    }

    /// Recompute and cache exact subtree usage while caller already holds
    /// `self.tenant_lock(tenant_id)`.
    pub fn reconcile_locked(&self, tenant_id: &str, root_prefix: &str) -> FsResult<TenantUsage> {
        let usage = Self::compute_subtree_usage(&self.fs, root_prefix)?;
        if let Some(entry) = self.state.write().tenants.get_mut(tenant_id) {
            entry.usage = usage.clone();
        }
        Ok(usage)
    }

    /// Count how many missing directory/file segments under `root_prefix` will
    /// be created by a `mkdir`, `create_file`, or `link`.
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
    /// Fails closed on metadata errors (never silently skips subtrees).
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
            let children = fs.list_status(&dir)?;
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
        let fs_dir = self.fs.fs_dir.write();
        fs_dir
            .store
            .put_tenant_raw(&record.policy.tenant_id, &payload)?;
        fs_dir.journal_writer.log_tenant_state(
            &fs_dir,
            record.policy.tenant_id.clone(),
            Some(payload),
        )?;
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
        assert!(check_tenant_symlink_target(root, "/tenants/alpha/d/l", "sub/f").is_ok());
        // Relative '..' is rejected so Rename/Link to shallower depth can never escape.
        assert!(check_tenant_symlink_target(root, "/tenants/alpha/d/l", "../f").is_err());
        assert!(check_tenant_symlink_target(root, "/tenants/alpha/l", "../beta/f").is_err());
        assert!(check_tenant_symlink_target(root, "/tenants/alpha/l", "/tenants/beta/f").is_err());
        assert!(
            check_tenant_symlink_target(root, "/tenants/alpha/l", "/tenants/alpha2/f").is_err()
        );

        assert!(normalize_tenant_root("/tenants/alpha*").is_err());
        assert!(normalize_tenant_root("/tenants/alpha?").is_err());
        assert!(normalize_tenant_root("/tenants/[a]").is_err());

        assert!(check_tenant_glob_pattern(root, "/tenants/alpha/*.parquet").is_ok());
        assert!(check_tenant_glob_pattern(root, "/tenants/alpha/sub/*").is_ok());
        assert!(check_tenant_glob_pattern(root, "/tenants/*").is_err());
        assert!(check_tenant_glob_pattern(root, "/tenants/alpha*/f").is_err());
        assert!(check_tenant_glob_pattern(root, "/tenants/alpha/../beta/*").is_err());
    }
}
