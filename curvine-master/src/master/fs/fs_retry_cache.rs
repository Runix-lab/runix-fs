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

// Modification notice: Runix Lab scoped FsRetryCache keys by (caller scope,
// rpc_code, req_id, sub_index) with atomic reservation so tenants cannot
// collide with each other or exploit retry hits to double-reclaim quota,
// 2026-12-23.
use curvine_config::MasterConf;
use curvine_core_error::err_ext;
use curvine_core_error::ErrorExt;
use curvine_error::FsError;
use curvine_error::FsResult;
use curvine_runtime::common::DurationUnit;
use mini_moka::sync::{Cache, CacheBuilder};
use num_enum::{FromPrimitive, IntoPrimitive};
use parking_lot::Mutex;
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

// Caching the client request, in the case of retry with the same request ID,
// the previous response is returned, which is thread-safe.
#[repr(i8)]
#[derive(Debug, IntoPrimitive, FromPrimitive, Copy, Clone, PartialEq)]
pub enum OperationStatus {
    #[num_enum(default)]
    Init,

    Success,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ScopedRetryKey {
    pub scope: String,
    pub rpc_code: i8,
    pub req_id: i64,
    pub sub_index: usize,
}

#[derive(Clone)]
pub struct FsRetryCache {
    legacy: Arc<Cache<i64, OperationStatus>>,
    scoped: Arc<Cache<ScopedRetryKey, OperationStatus>>,
    gate: Arc<Mutex<()>>,
}

impl FsRetryCache {
    pub fn new(capacity: u64, ttl: Duration) -> Self {
        let legacy = CacheBuilder::new(capacity).time_to_live(ttl).build();
        let scoped = CacheBuilder::new(capacity).time_to_live(ttl).build();
        Self {
            legacy: Arc::new(legacy),
            scoped: Arc::new(scoped),
            gate: Arc::new(Mutex::new(())),
        }
    }

    pub fn with_conf(conf: &MasterConf) -> FsResult<Option<FsRetryCache>> {
        if conf.retry_cache_enable {
            let ttl = DurationUnit::from_str(&conf.retry_cache_ttl)
                .map_err(FsError::from)
                .map_err(|e| {
                    e.ctx(format!(
                        "invalid master retry_cache_ttl: {}",
                        conf.retry_cache_ttl
                    ))
                })?
                .as_duration();
            let cache = Self::new(conf.retry_cache_size, ttl);
            Ok(Some(cache))
        } else {
            Ok(None)
        }
    }

    // Legacy unscoped retry check (preserved for backward compatibility in unit tests).
    pub fn check_is_retry(&self, req_id: i64) -> FsResult<bool> {
        let _guard = self.gate.lock();
        match self.legacy.get(&req_id) {
            None => {
                self.legacy.insert(req_id, OperationStatus::Init);
                Ok(false)
            }
            Some(OperationStatus::Init) => err_ext!(FsError::in_progress(req_id)),
            Some(OperationStatus::Success) => Ok(true),
            Some(OperationStatus::Failed) => {
                self.legacy.insert(req_id, OperationStatus::Init);
                Ok(false)
            }
        }
    }

    pub fn set_status(&self, req_id: i64, success: bool) {
        let _guard = self.gate.lock();
        let status = if success {
            OperationStatus::Success
        } else {
            OperationStatus::Failed
        };
        self.legacy.insert(req_id, status);
    }

    /// Atomically check & reserve a retry entry scoped by caller identity,
    /// RPC code, request ID, and batch sub-index.
    pub fn check_is_retry_scoped(
        &self,
        scope: &str,
        rpc_code: i8,
        req_id: i64,
        sub_index: usize,
    ) -> FsResult<bool> {
        let key = ScopedRetryKey {
            scope: scope.to_string(),
            rpc_code,
            req_id,
            sub_index,
        };
        let _guard = self.gate.lock();
        match self.scoped.get(&key) {
            None => {
                self.scoped.insert(key, OperationStatus::Init);
                Ok(false)
            }
            Some(OperationStatus::Init) => err_ext!(FsError::in_progress(req_id)),
            Some(OperationStatus::Success) => Ok(true),
            Some(OperationStatus::Failed) => {
                self.scoped.insert(key, OperationStatus::Init);
                Ok(false)
            }
        }
    }

    pub fn set_status_scoped(
        &self,
        scope: &str,
        rpc_code: i8,
        req_id: i64,
        sub_index: usize,
        success: bool,
    ) {
        let key = ScopedRetryKey {
            scope: scope.to_string(),
            rpc_code,
            req_id,
            sub_index,
        };
        let _guard = self.gate.lock();
        let status = if success {
            OperationStatus::Success
        } else {
            OperationStatus::Failed
        };
        self.scoped.insert(key, status);
    }
}

impl Deref for FsRetryCache {
    type Target = Cache<i64, OperationStatus>;

    fn deref(&self) -> &Self::Target {
        &self.legacy
    }
}
