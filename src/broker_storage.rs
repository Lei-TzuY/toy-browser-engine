//! Broker-authoritative Web Storage (`localStorage` & `sessionStorage`) store,
//! quota enforcement, and per-Worker IPC request validation.
//!
//! Security invariants:
//! - The Renderer never chooses or spoofs an origin/partition key. Every bucket
//!   key is derived solely from the tab's Broker-owned [`TabSecurityContext`].
//! - Opaque or disallowed origins (`data:`, `about:blank`, `file:`, `demo:`,
//!   `blob:`, sandboxed/opaque contexts, and `COEP: credentialless` documents)
//!   fail closed with [`IpcStorageStatus::SecurityError`] and never allocate a
//!   shared bucket.
//! - `localStorage` is partitioned by `(scheme, host, port)` across tabs in the
//!   same Broker session (in-memory only; zero filesystem writes).
//! - `sessionStorage` is partitioned by `(tab_id, scheme, host, port)` and
//!   cleared when the tab closes.
//! - Byte/UTF-16-unit, single-item, key-count, and bucket-count quotas are
//!   enforced strictly before mutating state; a failed overwrite leaves the
//!   existing value intact.
//! - Stale `document_generation` fails closed with `SecurityError` so a
//!   request from an outgoing document never touches the new origin's data.
//! - Wrong tab, wrong epoch, zero/non-increasing request id, or per-turn flood
//!   returns `Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))`, causing
//!   the Broker to fail the hostile Worker closed.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::broker::TabSecurityContext;
use crate::cross_origin_resource_policy::CrossOriginEmbedderPolicy;
use crate::ipc::{
    IpcError, IpcStorageArea, IpcStorageOp, IpcStorageRequest, IpcStorageResponse,
    IpcStorageStatus, IpcStorageValue, MAX_IPC_STORAGE_KEY_BYTES, MAX_IPC_STORAGE_VALUE_BYTES,
    MSG_STORAGE_REQUEST,
};
use crate::net::Origin;

/// Default maximum accounted bytes per storage partition (`5 MiB`).
pub const DEFAULT_STORAGE_QUOTA_BYTES: usize = 5 * 1024 * 1024;
/// Default maximum UTF-8 bytes accepted for a single key (`64 KiB`).
pub const DEFAULT_MAX_STORAGE_KEY_BYTES: usize = MAX_IPC_STORAGE_KEY_BYTES;
/// Default maximum UTF-8 bytes accepted for a single value (`1 MiB`).
pub const DEFAULT_MAX_STORAGE_VALUE_BYTES: usize = MAX_IPC_STORAGE_VALUE_BYTES;
/// Default maximum distinct keys per storage partition.
pub const DEFAULT_MAX_STORAGE_KEYS_PER_BUCKET: usize = 4096;
/// Default maximum `localStorage` origin buckets kept in memory.
pub const DEFAULT_MAX_LOCAL_BUCKETS: usize = 1024;
/// Default maximum `localStorage` buckets kept per registrable site.
pub const DEFAULT_MAX_LOCAL_BUCKETS_PER_SITE: usize = 16;
/// Default maximum `sessionStorage` origin buckets kept per tab.
pub const DEFAULT_MAX_SESSION_BUCKETS_PER_TAB: usize = 64;
/// Default maximum `sessionStorage` buckets kept across all tabs.
pub const DEFAULT_MAX_SESSION_BUCKETS: usize = 1024;
/// Default aggregate accounted RAM cap across all storage buckets (`64 MiB`).
pub const DEFAULT_MAX_TOTAL_STORAGE_BYTES: usize = 64 * 1024 * 1024;
/// Minimum accounted byte overhead charged per entry so empty entries cannot
/// bypass aggregate RAM accounting.
pub const MIN_STORAGE_ENTRY_BYTES: usize = 8;
/// Maximum `StorageRequest` messages a Worker may send during one IPC turn.
pub const MAX_STORAGE_REQUESTS_PER_TURN: usize = 2048;

/// Quota limits enforced by the Broker before storing any entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageQuotaConfig {
    pub max_bucket_bytes: usize,
    pub max_key_bytes: usize,
    pub max_value_bytes: usize,
    pub max_keys_per_bucket: usize,
    pub max_local_buckets: usize,
    pub max_local_buckets_per_site: usize,
    pub max_session_buckets_per_tab: usize,
    pub max_session_buckets: usize,
    pub max_total_bytes: usize,
}

impl Default for StorageQuotaConfig {
    fn default() -> Self {
        Self {
            max_bucket_bytes: DEFAULT_STORAGE_QUOTA_BYTES,
            max_key_bytes: DEFAULT_MAX_STORAGE_KEY_BYTES,
            max_value_bytes: DEFAULT_MAX_STORAGE_VALUE_BYTES,
            max_keys_per_bucket: DEFAULT_MAX_STORAGE_KEYS_PER_BUCKET,
            max_local_buckets: DEFAULT_MAX_LOCAL_BUCKETS,
            max_local_buckets_per_site: DEFAULT_MAX_LOCAL_BUCKETS_PER_SITE,
            max_session_buckets_per_tab: DEFAULT_MAX_SESSION_BUCKETS_PER_TAB,
            max_session_buckets: DEFAULT_MAX_SESSION_BUCKETS,
            max_total_bytes: DEFAULT_MAX_TOTAL_STORAGE_BYTES,
        }
    }
}

/// Conservative byte cost for a stored string: `max(utf8_bytes, utf16_units * 2)`.
pub fn storage_string_bytes(s: &str) -> usize {
    s.len().max(s.encode_utf16().count().saturating_mul(2))
}

/// Conservative byte cost for one `(key, value)` pair, with a non-zero floor.
pub fn storage_entry_bytes(key: &str, value: &str) -> usize {
    storage_string_bytes(key)
        .saturating_add(storage_string_bytes(value))
        .max(MIN_STORAGE_ENTRY_BYTES)
}

fn canonicalize_storage_host(host: &str) -> Result<String, IpcStorageStatus> {
    if host.is_empty() {
        return Err(IpcStorageStatus::SecurityError);
    }
    if host.contains('[') || host.contains(']') {
        let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
            return Err(IpcStorageStatus::SecurityError);
        };
        let addr: Ipv6Addr = inner.parse().map_err(|_| IpcStorageStatus::SecurityError)?;
        return Ok(format!("[{addr}]"));
    }
    if host.contains(':') || host.chars().any(char::is_whitespace) {
        return Err(IpcStorageStatus::SecurityError);
    }
    Ok(host.to_ascii_lowercase())
}

/// Coarse site grouping key used for per-site `localStorage` bucket caps so
/// subdomain spraying from one site cannot evict unrelated origins.
fn site_key(origin: &StorageOriginKey) -> String {
    if origin.host.starts_with('[')
        || origin.host.parse::<Ipv4Addr>().is_ok()
        || !origin.host.contains('.')
    {
        return format!("{}://{}", origin.scheme, origin.host);
    }
    let mut labels = origin.host.rsplit('.').filter(|label| !label.is_empty());
    match (labels.next(), labels.next()) {
        (Some(tld), Some(sld)) => format!("{}://{sld}.{tld}", origin.scheme),
        _ => format!("{}://{}", origin.scheme, origin.host),
    }
}

/// Canonical tuple-origin partition key derived strictly by the Broker.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StorageOriginKey {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

impl StorageOriginKey {
    /// Derive the authoritative storage partition key from a tab's committed
    /// Broker security context, failing closed for opaque or disallowed origins.
    pub fn from_security_context(ctx: &TabSecurityContext) -> Result<Self, IpcStorageStatus> {
        if ctx.storage_opaque {
            return Err(IpcStorageStatus::SecurityError);
        }
        if ctx.policy_container.embedder_policy.policy == CrossOriginEmbedderPolicy::Credentialless
        {
            return Err(IpcStorageStatus::SecurityError);
        }
        let Origin::Tuple { scheme, host, port } = &ctx.committed_origin else {
            return Err(IpcStorageStatus::SecurityError);
        };
        if scheme != "http" && scheme != "https" {
            return Err(IpcStorageStatus::SecurityError);
        }
        if *port == 0 {
            return Err(IpcStorageStatus::SecurityError);
        }
        if Origin::of(&ctx.committed_url) != ctx.committed_origin {
            return Err(IpcStorageStatus::SecurityError);
        }
        let canonical_host = canonicalize_storage_host(host)?;
        Ok(Self {
            scheme: scheme.clone(),
            host: canonical_host,
            port: *port,
        })
    }
}

/// Insertion-ordered key-value store for a single origin (or `(tab_id, origin)`).
#[derive(Debug, Clone, Default)]
struct StorageBucket {
    entries: Vec<(String, String)>,
    total_bytes: usize,
    last_access: u64,
}

impl StorageBucket {
    fn touch(&mut self, seq: u64) {
        self.last_access = seq;
    }

    fn get_item(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn preview_set_item(
        &self,
        key: &str,
        value: &str,
        quota: &StorageQuotaConfig,
    ) -> Result<(usize, usize), IpcStorageStatus> {
        if key.len() > quota.max_key_bytes || value.len() > quota.max_value_bytes {
            return Err(IpcStorageStatus::QuotaExceeded);
        }
        let new_bytes = storage_entry_bytes(key, value);
        let next_total = if let Some(idx) = self.entries.iter().position(|(k, _)| k == key) {
            let old_bytes = storage_entry_bytes(&self.entries[idx].0, &self.entries[idx].1);
            self.total_bytes
                .saturating_sub(old_bytes)
                .checked_add(new_bytes)
                .ok_or(IpcStorageStatus::QuotaExceeded)?
        } else {
            if self.entries.len() >= quota.max_keys_per_bucket {
                return Err(IpcStorageStatus::QuotaExceeded);
            }
            self.total_bytes
                .checked_add(new_bytes)
                .ok_or(IpcStorageStatus::QuotaExceeded)?
        };
        if next_total > quota.max_bucket_bytes || next_total > quota.max_total_bytes {
            return Err(IpcStorageStatus::QuotaExceeded);
        }
        Ok((self.total_bytes, next_total))
    }

    fn set_item(
        &mut self,
        key: String,
        value: String,
        quota: &StorageQuotaConfig,
        seq: u64,
    ) -> Result<(), IpcStorageStatus> {
        let (_, next_total) = self.preview_set_item(&key, &value, quota)?;
        if let Some(idx) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries[idx].1 = value;
        } else {
            self.entries.push((key, value));
        }
        self.total_bytes = next_total;
        self.last_access = seq;
        Ok(())
    }

    fn remove_item(&mut self, key: &str) {
        if let Some(idx) = self.entries.iter().position(|(k, _)| k == key) {
            let (removed_k, removed_v) = self.entries.remove(idx);
            let removed_bytes = storage_entry_bytes(&removed_k, &removed_v);
            self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    fn key(&self, index: u32) -> Option<&str> {
        self.entries.get(index as usize).map(|(k, _)| k.as_str())
    }

    fn len(&self) -> u32 {
        u32::try_from(self.entries.len()).unwrap_or(u32::MAX)
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn used_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// In-memory Broker store holding all `localStorage` and `sessionStorage`
/// partitions for one browser session.
#[derive(Debug, Clone)]
pub struct BrokerStorageStore {
    quota: StorageQuotaConfig,
    local: HashMap<StorageOriginKey, StorageBucket>,
    session: HashMap<(u64, StorageOriginKey), StorageBucket>,
    access_seq: u64,
}

impl Default for BrokerStorageStore {
    fn default() -> Self {
        Self::new()
    }
}

impl BrokerStorageStore {
    pub fn new() -> Self {
        Self::with_quota(StorageQuotaConfig::default())
    }

    pub fn with_quota(quota: StorageQuotaConfig) -> Self {
        Self {
            quota,
            local: HashMap::new(),
            session: HashMap::new(),
            access_seq: 0,
        }
    }

    pub fn quota(&self) -> &StorageQuotaConfig {
        &self.quota
    }

    fn next_access_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        self.access_seq
    }

    /// Aggregate accounted bytes held across all `localStorage` and
    /// `sessionStorage` buckets.
    pub fn total_used_bytes(&self) -> usize {
        let local_bytes = self
            .local
            .values()
            .fold(0usize, |acc, b| acc.saturating_add(b.used_bytes()));
        let session_bytes = self
            .session
            .values()
            .fold(0usize, |acc, b| acc.saturating_add(b.used_bytes()));
        local_bytes.saturating_add(session_bytes)
    }

    fn evict_lru_local_in_site(&mut self, site: &str) -> bool {
        let victim = self
            .local
            .iter()
            .filter(|(k, _)| site_key(k) == site)
            .min_by_key(|(_, b)| b.last_access)
            .map(|(k, _)| k.clone());
        if let Some(key) = victim {
            self.local.remove(&key);
            true
        } else {
            false
        }
    }

    fn evict_lru_local(&mut self) -> bool {
        let victim = self
            .local
            .iter()
            .min_by_key(|(_, b)| b.last_access)
            .map(|(k, _)| k.clone());
        if let Some(key) = victim {
            self.local.remove(&key);
            true
        } else {
            false
        }
    }

    fn evict_lru_session_for_tab(&mut self, tab_id: u64) -> bool {
        let victim = self
            .session
            .iter()
            .filter(|((tid, _), _)| *tid == tab_id)
            .min_by_key(|(_, b)| b.last_access)
            .map(|(k, _)| k.clone());
        if let Some(key) = victim {
            self.session.remove(&key);
            true
        } else {
            false
        }
    }

    fn evict_lru_session(&mut self) -> bool {
        let victim = self
            .session
            .iter()
            .min_by_key(|(_, b)| b.last_access)
            .map(|(k, _)| k.clone());
        if let Some(key) = victim {
            self.session.remove(&key);
            true
        } else {
            false
        }
    }

    fn evict_global_lru_excluding(
        &mut self,
        area: IpcStorageArea,
        tab_id: u64,
        origin: &StorageOriginKey,
    ) -> bool {
        let local_victim = self
            .local
            .iter()
            .filter(|(k, _)| !(area == IpcStorageArea::Local && *k == origin))
            .min_by_key(|(_, b)| b.last_access)
            .map(|(k, b)| (b.last_access, k.clone()));
        let session_victim = self
            .session
            .iter()
            .filter(|((tid, k), _)| {
                !(area == IpcStorageArea::Session && *tid == tab_id && k == origin)
            })
            .min_by_key(|(_, b)| b.last_access)
            .map(|(k, b)| (b.last_access, k.clone()));

        match (local_victim, session_victim) {
            (Some((la, lk)), Some((sa, sk))) => {
                if la <= sa {
                    self.local.remove(&lk);
                } else {
                    self.session.remove(&sk);
                }
                true
            }
            (Some((_, lk)), None) => {
                self.local.remove(&lk);
                true
            }
            (None, Some((_, sk))) => {
                self.session.remove(&sk);
                true
            }
            (None, None) => false,
        }
    }

    /// Execute one already-IPC-validated storage request strictly under the
    /// Broker's authoritative `ctx` origin and `tab_id`.
    pub fn execute(
        &mut self,
        tab_id: u64,
        ctx: &TabSecurityContext,
        request: &IpcStorageRequest,
    ) -> IpcStorageResponse {
        let origin = match StorageOriginKey::from_security_context(ctx) {
            Ok(origin) => origin,
            Err(status) => return error_response(request, status),
        };

        let op = &request.op;
        match op {
            IpcStorageOp::CheckAccess => ok_response(request, IpcStorageValue::None),
            IpcStorageOp::GetItem { key } => {
                let seq = self.next_access_seq();
                let value = match self.get_bucket_mut(request.area, tab_id, &origin) {
                    Some(bucket) => {
                        bucket.touch(seq);
                        match bucket.get_item(key) {
                            Some(v) => IpcStorageValue::String(v.to_string()),
                            None => IpcStorageValue::Missing,
                        }
                    }
                    None => IpcStorageValue::Missing,
                };
                ok_response(request, value)
            }
            IpcStorageOp::Key { index } => {
                let seq = self.next_access_seq();
                let value = match self.get_bucket_mut(request.area, tab_id, &origin) {
                    Some(bucket) => {
                        bucket.touch(seq);
                        match bucket.key(*index) {
                            Some(k) => IpcStorageValue::String(k.to_string()),
                            None => IpcStorageValue::Missing,
                        }
                    }
                    None => IpcStorageValue::Missing,
                };
                ok_response(request, value)
            }
            IpcStorageOp::Length => {
                let seq = self.next_access_seq();
                let len = match self.get_bucket_mut(request.area, tab_id, &origin) {
                    Some(bucket) => {
                        bucket.touch(seq);
                        bucket.len()
                    }
                    None => 0,
                };
                ok_response(request, IpcStorageValue::Length(len))
            }
            IpcStorageOp::RemoveItem { key } => {
                let seq = self.next_access_seq();
                match request.area {
                    IpcStorageArea::Local => {
                        let empty = if let Some(bucket) = self.local.get_mut(&origin) {
                            bucket.remove_item(key);
                            bucket.touch(seq);
                            bucket.is_empty()
                        } else {
                            false
                        };
                        if empty {
                            self.local.remove(&origin);
                        }
                    }
                    IpcStorageArea::Session => {
                        let session_key = (tab_id, origin);
                        let empty = if let Some(bucket) = self.session.get_mut(&session_key) {
                            bucket.remove_item(key);
                            bucket.touch(seq);
                            bucket.is_empty()
                        } else {
                            false
                        };
                        if empty {
                            self.session.remove(&session_key);
                        }
                    }
                }
                ok_response(request, IpcStorageValue::None)
            }
            IpcStorageOp::Clear => {
                match request.area {
                    IpcStorageArea::Local => {
                        if let Some(bucket) = self.local.get_mut(&origin) {
                            bucket.clear();
                        }
                        self.local.remove(&origin);
                    }
                    IpcStorageArea::Session => {
                        let session_key = (tab_id, origin);
                        if let Some(bucket) = self.session.get_mut(&session_key) {
                            bucket.clear();
                        }
                        self.session.remove(&session_key);
                    }
                }
                ok_response(request, IpcStorageValue::None)
            }
            IpcStorageOp::SetItem { key, value } => {
                // Pre-check feasibility against single-item, per-bucket, and
                // global RAM caps before evicting or allocating any bucket.
                let (old_bytes, next_bytes) = match self.get_bucket(request.area, tab_id, &origin) {
                    Some(bucket) => match bucket.preview_set_item(key, value, &self.quota) {
                        Ok(pair) => pair,
                        Err(status) => return error_response(request, status),
                    },
                    None => {
                        let empty = StorageBucket::default();
                        match empty.preview_set_item(key, value, &self.quota) {
                            Ok(pair) => pair,
                            Err(status) => return error_response(request, status),
                        }
                    }
                };
                let delta_bytes = next_bytes.saturating_sub(old_bytes);

                match request.area {
                    IpcStorageArea::Local => {
                        if !self.local.contains_key(&origin) {
                            if self.quota.max_local_buckets == 0
                                || self.quota.max_local_buckets_per_site == 0
                            {
                                return error_response(request, IpcStorageStatus::QuotaExceeded);
                            }
                            let site = site_key(&origin);
                            while self.local.keys().filter(|k| site_key(k) == site).count()
                                >= self.quota.max_local_buckets_per_site
                            {
                                if !self.evict_lru_local_in_site(&site) {
                                    return error_response(
                                        request,
                                        IpcStorageStatus::QuotaExceeded,
                                    );
                                }
                            }
                            while self.local.len() >= self.quota.max_local_buckets {
                                if !self.evict_lru_local() {
                                    return error_response(
                                        request,
                                        IpcStorageStatus::QuotaExceeded,
                                    );
                                }
                            }
                        }
                    }
                    IpcStorageArea::Session => {
                        let session_key = (tab_id, origin.clone());
                        if !self.session.contains_key(&session_key) {
                            if self.quota.max_session_buckets == 0
                                || self.quota.max_session_buckets_per_tab == 0
                            {
                                return error_response(request, IpcStorageStatus::QuotaExceeded);
                            }
                            while self.tab_session_bucket_count(tab_id)
                                >= self.quota.max_session_buckets_per_tab
                            {
                                if !self.evict_lru_session_for_tab(tab_id) {
                                    return error_response(
                                        request,
                                        IpcStorageStatus::QuotaExceeded,
                                    );
                                }
                            }
                            while self.session.len() >= self.quota.max_session_buckets {
                                if !self.evict_lru_session() {
                                    return error_response(
                                        request,
                                        IpcStorageStatus::QuotaExceeded,
                                    );
                                }
                            }
                        }
                    }
                }

                while self.total_used_bytes().saturating_add(delta_bytes)
                    > self.quota.max_total_bytes
                {
                    if !self.evict_global_lru_excluding(request.area, tab_id, &origin) {
                        return error_response(request, IpcStorageStatus::QuotaExceeded);
                    }
                }

                let seq = self.next_access_seq();
                let result = match request.area {
                    IpcStorageArea::Local => {
                        let bucket = self.local.entry(origin.clone()).or_default();
                        let res = bucket.set_item(key.clone(), value.clone(), &self.quota, seq);
                        if res.is_err() && bucket.is_empty() {
                            self.local.remove(&origin);
                        }
                        res
                    }
                    IpcStorageArea::Session => {
                        let session_key = (tab_id, origin);
                        let bucket = self.session.entry(session_key.clone()).or_default();
                        let res = bucket.set_item(key.clone(), value.clone(), &self.quota, seq);
                        if res.is_err() && bucket.is_empty() {
                            self.session.remove(&session_key);
                        }
                        res
                    }
                };
                match result {
                    Ok(()) => ok_response(request, IpcStorageValue::None),
                    Err(status) => error_response(request, status),
                }
            }
        }
    }

    fn get_bucket(
        &self,
        area: IpcStorageArea,
        tab_id: u64,
        origin: &StorageOriginKey,
    ) -> Option<&StorageBucket> {
        match area {
            IpcStorageArea::Local => self.local.get(origin),
            IpcStorageArea::Session => self.session.get(&(tab_id, origin.clone())),
        }
    }

    fn get_bucket_mut(
        &mut self,
        area: IpcStorageArea,
        tab_id: u64,
        origin: &StorageOriginKey,
    ) -> Option<&mut StorageBucket> {
        match area {
            IpcStorageArea::Local => self.local.get_mut(origin),
            IpcStorageArea::Session => self.session.get_mut(&(tab_id, origin.clone())),
        }
    }

    /// Remove every `sessionStorage` partition belonging to `tab_id`.
    /// `localStorage` partitions are unaffected.
    pub fn clear_tab_session_storage(&mut self, tab_id: u64) {
        self.session.retain(|(tid, _), _| *tid != tab_id);
    }

    /// Number of allocated `localStorage` origin buckets.
    pub fn local_bucket_count(&self) -> usize {
        self.local.len()
    }

    /// Number of allocated `sessionStorage` `(tab_id, origin)` buckets.
    pub fn session_bucket_count(&self) -> usize {
        self.session.len()
    }

    /// Number of allocated `sessionStorage` buckets belonging to `tab_id`.
    pub fn tab_session_bucket_count(&self, tab_id: u64) -> usize {
        self.session
            .keys()
            .filter(|(tid, _)| *tid == tab_id)
            .count()
    }

    /// Inspect a stored `localStorage` value (for Broker tests/diagnostics).
    pub fn local_get(&self, origin: &StorageOriginKey, key: &str) -> Option<&str> {
        self.local.get(origin).and_then(|b| b.get_item(key))
    }

    /// Inspect a stored `sessionStorage` value (for Broker tests/diagnostics).
    pub fn session_get(&self, tab_id: u64, origin: &StorageOriginKey, key: &str) -> Option<&str> {
        self.session
            .get(&(tab_id, origin.clone()))
            .and_then(|b| b.get_item(key))
    }

    /// Accounted bytes currently held in an origin's `localStorage` bucket.
    pub fn local_used_bytes(&self, origin: &StorageOriginKey) -> usize {
        self.local.get(origin).map_or(0, StorageBucket::used_bytes)
    }

    /// Accounted bytes currently held in a tab's `sessionStorage` bucket.
    pub fn session_used_bytes(&self, tab_id: u64, origin: &StorageOriginKey) -> usize {
        self.session
            .get(&(tab_id, origin.clone()))
            .map_or(0, StorageBucket::used_bytes)
    }
}

fn ok_response(request: &IpcStorageRequest, value: IpcStorageValue) -> IpcStorageResponse {
    IpcStorageResponse {
        tab_id: request.tab_id,
        document_epoch: request.document_epoch,
        request_id: request.request_id,
        status: IpcStorageStatus::Ok,
        value,
    }
}

fn error_response(request: &IpcStorageRequest, status: IpcStorageStatus) -> IpcStorageResponse {
    IpcStorageResponse {
        tab_id: request.tab_id,
        document_epoch: request.document_epoch,
        request_id: request.request_id,
        status,
        value: IpcStorageValue::None,
    }
}

/// Per-Worker Broker validator tracking document epoch, committed generation,
/// monotonic request ids, and per-turn request budgets.
#[derive(Debug, Clone, Default)]
pub struct RendererStorageHost {
    document_epoch: u64,
    document_generation: u64,
    last_request_id: u64,
    turn_requests: usize,
}

impl RendererStorageHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind this host to a newly sent `RenderDocument` epoch and Broker
    /// document generation, resetting per-document request id tracking.
    pub fn begin_document(&mut self, document_epoch: u64, document_generation: u64) {
        self.document_epoch = document_epoch;
        self.document_generation = document_generation;
        self.last_request_id = 0;
    }

    /// Reset the per-turn request counter before a new Broker→Worker turn.
    pub fn begin_turn(&mut self) {
        self.turn_requests = 0;
    }

    /// Validate a Renderer storage request and execute it against `store`.
    ///
    /// Returns `Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))` for
    /// protocol violations (out-of-turn, wrong tab, wrong epoch, zero or
    /// non-increasing request id, or per-turn flood) so the caller terminates
    /// the Worker cleanly. A stale `document_generation` fails closed with
    /// [`IpcStorageStatus::SecurityError`] without touching storage.
    pub fn validate_and_handle(
        &mut self,
        expected_tab_id: u64,
        ctx: &TabSecurityContext,
        store: &mut BrokerStorageStore,
        request: &IpcStorageRequest,
    ) -> Result<IpcStorageResponse, IpcError> {
        if self.document_epoch == 0
            || request.tab_id != expected_tab_id
            || expected_tab_id != ctx.tab_id
            || request.document_epoch != self.document_epoch
            || request.request_id == 0
            || request.request_id <= self.last_request_id
            || self.turn_requests >= MAX_STORAGE_REQUESTS_PER_TURN
        {
            return Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST));
        }

        self.last_request_id = request.request_id;
        self.turn_requests += 1;

        if ctx.document_generation != self.document_generation {
            return Ok(error_response(request, IpcStorageStatus::SecurityError));
        }

        Ok(store.execute(expected_tab_id, ctx, request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    use crate::cookie::CookieJar;
    use crate::cross_origin_embedder_policy::ParsedCrossOriginEmbedderPolicy;
    use crate::document_policy_container::DocumentPolicyContainer;
    use crate::hsts::HstsCache;
    use crate::net::Url;

    fn ctx_for(tab_id: u64, url_str: &str, generation: u64) -> TabSecurityContext {
        let url = Url::parse(url_str).unwrap();
        TabSecurityContext::from_document_url(
            tab_id,
            url,
            None,
            Rc::new(RefCell::new(CookieJar::new())),
            Rc::new(RefCell::new(HstsCache::new())),
        )
        .with_document_generation(generation)
    }

    fn make_req(
        tab_id: u64,
        epoch: u64,
        request_id: u64,
        area: IpcStorageArea,
        op: IpcStorageOp,
    ) -> IpcStorageRequest {
        IpcStorageRequest {
            tab_id,
            document_epoch: epoch,
            request_id,
            area,
            op,
        }
    }

    #[test]
    fn origin_key_accepts_http_and_https_tuples_and_rejects_opaque_contexts() {
        let http = ctx_for(1, "http://Example.COM/page", 1);
        assert_eq!(
            StorageOriginKey::from_security_context(&http),
            Ok(StorageOriginKey {
                scheme: "http".into(),
                host: "example.com".into(),
                port: 80,
            })
        );

        let https_port = ctx_for(1, "https://example.com:8443/app", 1);
        assert_eq!(
            StorageOriginKey::from_security_context(&https_port),
            Ok(StorageOriginKey {
                scheme: "https".into(),
                host: "example.com".into(),
                port: 8443,
            })
        );

        for opaque_url in [
            "data:text/html,<script>1</script>",
            "about:blank",
            "file:///tmp/page.html",
            "demo:///index.html",
            "blob:http://example.com/1234",
        ] {
            let ctx = ctx_for(1, opaque_url, 1);
            assert_eq!(
                StorageOriginKey::from_security_context(&ctx),
                Err(IpcStorageStatus::SecurityError),
                "expected opaque rejection for {opaque_url}"
            );
        }

        let sandboxed = ctx_for(1, "http://example.com/", 1).with_storage_opaque(true);
        assert_eq!(
            StorageOriginKey::from_security_context(&sandboxed),
            Err(IpcStorageStatus::SecurityError)
        );

        let mut credentialless = ctx_for(1, "http://example.com/", 1);
        credentialless.policy_container = DocumentPolicyContainer {
            embedder_policy: ParsedCrossOriginEmbedderPolicy {
                policy: CrossOriginEmbedderPolicy::Credentialless,
                report_to: None,
            },
            embedder_policy_report_only: ParsedCrossOriginEmbedderPolicy::default(),
        };
        assert_eq!(
            StorageOriginKey::from_security_context(&credentialless),
            Err(IpcStorageStatus::SecurityError)
        );

        let mut mismatched = ctx_for(1, "http://a.example/", 1);
        mismatched.committed_origin = Origin::Tuple {
            scheme: "http".into(),
            host: "b.example".into(),
            port: 80,
        };
        assert_eq!(
            StorageOriginKey::from_security_context(&mismatched),
            Err(IpcStorageStatus::SecurityError)
        );
    }

    #[test]
    fn crud_insertion_order_and_empty_bucket_pruning() {
        let mut store = BrokerStorageStore::new();
        let ctx = ctx_for(1, "http://127.0.0.1:8080/", 1);
        let origin = StorageOriginKey::from_security_context(&ctx).unwrap();

        // Read-only / delete operations never allocate a bucket.
        for (id, op) in [
            IpcStorageOp::CheckAccess,
            IpcStorageOp::GetItem { key: "k".into() },
            IpcStorageOp::Key { index: 0 },
            IpcStorageOp::Length,
            IpcStorageOp::RemoveItem { key: "k".into() },
            IpcStorageOp::Clear,
        ]
        .into_iter()
        .enumerate()
        {
            let resp = store.execute(
                1,
                &ctx,
                &make_req(1, 1, id as u64 + 1, IpcStorageArea::Local, op),
            );
            assert_eq!(resp.status, IpcStorageStatus::Ok);
        }
        assert_eq!(store.local_bucket_count(), 0);

        let resp = store.execute(
            1,
            &ctx,
            &make_req(
                1,
                1,
                10,
                IpcStorageArea::Local,
                IpcStorageOp::SetItem {
                    key: "first".into(),
                    value: "1".into(),
                },
            ),
        );
        assert_eq!(resp.status, IpcStorageStatus::Ok);
        store.execute(
            1,
            &ctx,
            &make_req(
                1,
                1,
                11,
                IpcStorageArea::Local,
                IpcStorageOp::SetItem {
                    key: "second".into(),
                    value: "2".into(),
                },
            ),
        );
        // Updating "first" preserves insertion order.
        store.execute(
            1,
            &ctx,
            &make_req(
                1,
                1,
                12,
                IpcStorageArea::Local,
                IpcStorageOp::SetItem {
                    key: "first".into(),
                    value: "updated".into(),
                },
            ),
        );
        assert_eq!(store.local_get(&origin, "first"), Some("updated"));
        assert_eq!(
            store
                .execute(
                    1,
                    &ctx,
                    &make_req(
                        1,
                        1,
                        13,
                        IpcStorageArea::Local,
                        IpcStorageOp::Key { index: 0 }
                    ),
                )
                .value,
            IpcStorageValue::String("first".into())
        );
        assert_eq!(
            store
                .execute(
                    1,
                    &ctx,
                    &make_req(
                        1,
                        1,
                        14,
                        IpcStorageArea::Local,
                        IpcStorageOp::Key { index: 1 }
                    ),
                )
                .value,
            IpcStorageValue::String("second".into())
        );
        assert_eq!(
            store
                .execute(
                    1,
                    &ctx,
                    &make_req(
                        1,
                        1,
                        15,
                        IpcStorageArea::Local,
                        IpcStorageOp::Key { index: 2 }
                    ),
                )
                .value,
            IpcStorageValue::Missing
        );
        assert_eq!(
            store
                .execute(
                    1,
                    &ctx,
                    &make_req(1, 1, 16, IpcStorageArea::Local, IpcStorageOp::Length),
                )
                .value,
            IpcStorageValue::Length(2)
        );

        store.execute(
            1,
            &ctx,
            &make_req(
                1,
                1,
                17,
                IpcStorageArea::Local,
                IpcStorageOp::RemoveItem {
                    key: "first".into(),
                },
            ),
        );
        assert_eq!(store.local_bucket_count(), 1);
        store.execute(
            1,
            &ctx,
            &make_req(
                1,
                1,
                18,
                IpcStorageArea::Local,
                IpcStorageOp::RemoveItem {
                    key: "second".into(),
                },
            ),
        );
        assert_eq!(store.local_bucket_count(), 0);
        assert_eq!(store.local_used_bytes(&origin), 0);
    }

    #[test]
    fn cross_origin_and_session_tab_isolation_with_teardown() {
        let mut store = BrokerStorageStore::new();
        let tab1_a = ctx_for(1, "http://127.0.0.1:8080/", 1);
        let tab2_a = ctx_for(2, "http://127.0.0.1:8080/", 1);
        let tab1_b = ctx_for(1, "http://127.0.0.1:8081/", 2);
        let origin_a = StorageOriginKey::from_security_context(&tab1_a).unwrap();
        let origin_b = StorageOriginKey::from_security_context(&tab1_b).unwrap();

        store.execute(
            1,
            &tab1_a,
            &make_req(
                1,
                1,
                1,
                IpcStorageArea::Local,
                IpcStorageOp::SetItem {
                    key: "shared".into(),
                    value: "from-tab1".into(),
                },
            ),
        );
        store.execute(
            1,
            &tab1_a,
            &make_req(
                1,
                1,
                2,
                IpcStorageArea::Session,
                IpcStorageOp::SetItem {
                    key: "tab".into(),
                    value: "one".into(),
                },
            ),
        );
        store.execute(
            2,
            &tab2_a,
            &make_req(
                2,
                1,
                1,
                IpcStorageArea::Session,
                IpcStorageOp::SetItem {
                    key: "tab".into(),
                    value: "two".into(),
                },
            ),
        );

        assert_eq!(store.local_get(&origin_a, "shared"), Some("from-tab1"));
        assert_eq!(store.local_get(&origin_b, "shared"), None);
        assert_eq!(store.session_get(1, &origin_a, "tab"), Some("one"));
        assert_eq!(store.session_get(2, &origin_a, "tab"), Some("two"));

        store.clear_tab_session_storage(1);
        assert_eq!(store.session_get(1, &origin_a, "tab"), None);
        assert_eq!(store.session_get(2, &origin_a, "tab"), Some("two"));
        assert_eq!(store.local_get(&origin_a, "shared"), Some("from-tab1"));
    }

    #[test]
    fn quota_enforces_bytes_utf16_keys_single_item_buckets_and_atomicity() {
        // UTF-16 cost: "é" is 2 UTF-8 bytes and 1 UTF-16 unit (2 bytes);
        // "😀" is 4 UTF-8 bytes and 2 UTF-16 units (4 bytes).
        assert_eq!(storage_string_bytes("abc"), 6);
        assert_eq!(storage_string_bytes("é"), 2);
        assert_eq!(storage_string_bytes("😀"), 4);

        let mut store = BrokerStorageStore::with_quota(StorageQuotaConfig {
            max_bucket_bytes: 16,
            max_key_bytes: 8,
            max_value_bytes: 8,
            max_keys_per_bucket: 2,
            max_local_buckets: 1,
            max_local_buckets_per_site: 1,
            ..StorageQuotaConfig::default()
        });
        let ctx_a = ctx_for(1, "http://a.example/", 1);
        let ctx_b = ctx_for(1, "http://b.example/", 2);
        let origin_a = StorageOriginKey::from_security_context(&ctx_a).unwrap();

        // Single-item cap fails without creating a bucket.
        let resp = store.execute(
            1,
            &ctx_a,
            &make_req(
                1,
                1,
                1,
                IpcStorageArea::Local,
                IpcStorageOp::SetItem {
                    key: "123456789".into(),
                    value: "v".into(),
                },
            ),
        );
        assert_eq!(resp.status, IpcStorageStatus::QuotaExceeded);
        assert_eq!(store.local_bucket_count(), 0);

        // Store "a" -> "123" (2 + 6 = 8 bytes).
        assert_eq!(
            store
                .execute(
                    1,
                    &ctx_a,
                    &make_req(
                        1,
                        1,
                        2,
                        IpcStorageArea::Local,
                        IpcStorageOp::SetItem {
                            key: "a".into(),
                            value: "123".into(),
                        },
                    ),
                )
                .status,
            IpcStorageStatus::Ok
        );
        // Atomic failed overwrite preserves existing value.
        assert_eq!(
            store
                .execute(
                    1,
                    &ctx_a,
                    &make_req(
                        1,
                        1,
                        3,
                        IpcStorageArea::Local,
                        IpcStorageOp::SetItem {
                            key: "a".into(),
                            value: "12345678".into(), // 2 + 16 = 18 > 16
                        },
                    ),
                )
                .status,
            IpcStorageStatus::QuotaExceeded
        );
        assert_eq!(store.local_get(&origin_a, "a"), Some("123"));
        assert_eq!(store.local_used_bytes(&origin_a), 8);

        // Store "b" -> "456" (total 16 bytes, 2 keys).
        assert_eq!(
            store
                .execute(
                    1,
                    &ctx_a,
                    &make_req(
                        1,
                        1,
                        4,
                        IpcStorageArea::Local,
                        IpcStorageOp::SetItem {
                            key: "b".into(),
                            value: "456".into(),
                        },
                    ),
                )
                .status,
            IpcStorageStatus::Ok
        );
        // Key count cap.
        assert_eq!(
            store
                .execute(
                    1,
                    &ctx_a,
                    &make_req(
                        1,
                        1,
                        5,
                        IpcStorageArea::Local,
                        IpcStorageOp::SetItem {
                            key: "c".into(),
                            value: "".into(),
                        },
                    ),
                )
                .status,
            IpcStorageStatus::QuotaExceeded
        );
        // Bucket count cap evicts LRU bucket rather than starving new origins.
        let origin_b = StorageOriginKey::from_security_context(&ctx_b).unwrap();
        assert_eq!(
            store
                .execute(
                    1,
                    &ctx_b,
                    &make_req(
                        1,
                        2,
                        1,
                        IpcStorageArea::Local,
                        IpcStorageOp::SetItem {
                            key: "x".into(),
                            value: "y".into(),
                        },
                    ),
                )
                .status,
            IpcStorageStatus::Ok
        );
        assert_eq!(store.local_bucket_count(), 1);
        assert_eq!(store.local_get(&origin_a, "a"), None);
        assert_eq!(store.local_get(&origin_b, "x"), Some("y"));

        // Default 5 MiB quota check: 5 * 900 KiB fits, 6th overflows.
        let mut default_store = BrokerStorageStore::new();
        let big_val = "a".repeat(450 * 1024); // 450 KiB ASCII = 900 KiB UTF-16
        for i in 1..=5u64 {
            assert_eq!(
                default_store
                    .execute(
                        1,
                        &ctx_a,
                        &make_req(
                            1,
                            1,
                            i,
                            IpcStorageArea::Local,
                            IpcStorageOp::SetItem {
                                key: format!("k{i}"),
                                value: big_val.clone(),
                            },
                        ),
                    )
                    .status,
                IpcStorageStatus::Ok
            );
        }
        assert_eq!(
            default_store
                .execute(
                    1,
                    &ctx_a,
                    &make_req(
                        1,
                        1,
                        6,
                        IpcStorageArea::Local,
                        IpcStorageOp::SetItem {
                            key: "k6".into(),
                            value: big_val,
                        },
                    ),
                )
                .status,
            IpcStorageStatus::QuotaExceeded
        );
    }

    #[test]
    fn host_rejects_protocol_violations_and_stale_generation() {
        let mut store = BrokerStorageStore::new();
        let mut host = RendererStorageHost::new();
        let ctx = ctx_for(3, "http://127.0.0.1:9000/", 10);

        // Before begin_document: epoch 0 fails closed.
        assert!(matches!(
            host.validate_and_handle(
                3,
                &ctx,
                &mut store,
                &make_req(3, 1, 1, IpcStorageArea::Local, IpcStorageOp::Length),
            ),
            Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))
        ));

        host.begin_document(2, 10);
        host.begin_turn();

        // Wrong tab.
        assert!(matches!(
            host.validate_and_handle(
                3,
                &ctx,
                &mut store,
                &make_req(4, 2, 1, IpcStorageArea::Local, IpcStorageOp::Length),
            ),
            Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))
        ));
        // Wrong epoch.
        assert!(matches!(
            host.validate_and_handle(
                3,
                &ctx,
                &mut store,
                &make_req(3, 1, 1, IpcStorageArea::Local, IpcStorageOp::Length),
            ),
            Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))
        ));
        // Valid request id 1.
        assert_eq!(
            host.validate_and_handle(
                3,
                &ctx,
                &mut store,
                &make_req(3, 2, 1, IpcStorageArea::Local, IpcStorageOp::Length),
            )
            .unwrap()
            .status,
            IpcStorageStatus::Ok
        );
        // Duplicate / non-increasing request id.
        assert!(matches!(
            host.validate_and_handle(
                3,
                &ctx,
                &mut store,
                &make_req(3, 2, 1, IpcStorageArea::Local, IpcStorageOp::Length),
            ),
            Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))
        ));
        // Zero request id.
        assert!(matches!(
            host.validate_and_handle(
                3,
                &ctx,
                &mut store,
                &make_req(3, 2, 0, IpcStorageArea::Local, IpcStorageOp::Length),
            ),
            Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))
        ));

        // Stale document generation returns SecurityError without allocating.
        let new_doc_ctx = ctx_for(3, "http://new-origin.example/", 11);
        let stale = host
            .validate_and_handle(
                3,
                &new_doc_ctx,
                &mut store,
                &make_req(
                    3,
                    2,
                    2,
                    IpcStorageArea::Local,
                    IpcStorageOp::SetItem {
                        key: "k".into(),
                        value: "v".into(),
                    },
                ),
            )
            .unwrap();
        assert_eq!(stale.status, IpcStorageStatus::SecurityError);
        assert_eq!(store.local_bucket_count(), 0);

        // Per-turn flood rejected.
        host.begin_turn();
        let mut next_id = 10u64;
        for _ in 0..MAX_STORAGE_REQUESTS_PER_TURN {
            host.validate_and_handle(
                3,
                &ctx,
                &mut store,
                &make_req(3, 2, next_id, IpcStorageArea::Local, IpcStorageOp::Length),
            )
            .unwrap();
            next_id += 1;
        }
        assert!(matches!(
            host.validate_and_handle(
                3,
                &ctx,
                &mut store,
                &make_req(3, 2, next_id, IpcStorageArea::Local, IpcStorageOp::Length),
            ),
            Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))
        ));
    }

    #[test]
    fn ipv6_origin_keys_canonicalize_and_reject_malformed_brackets() {
        let compressed = ctx_for(1, "http://[::1]/page", 1);
        let expanded = ctx_for(1, "http://[0:0:0:0:0:0:0:1]/page", 1);
        let upper = ctx_for(1, "http://[2001:DB8::1]/page", 1);
        let explicit_port = ctx_for(1, "http://[::1]:80/page", 1);

        let key_compressed = StorageOriginKey::from_security_context(&compressed).unwrap();
        let key_expanded = StorageOriginKey::from_security_context(&expanded).unwrap();
        let key_port = StorageOriginKey::from_security_context(&explicit_port).unwrap();
        assert_eq!(key_compressed, key_expanded);
        assert_eq!(key_compressed, key_port);
        assert_eq!(key_compressed.host, "[::1]");
        assert_eq!(key_compressed.port, 80);

        let key_upper = StorageOriginKey::from_security_context(&upper).unwrap();
        assert_eq!(key_upper.host, "[2001:db8::1]");

        // Malformed bracketed host must be rejected with SecurityError (including
        // when Url::parse accepted it, since src/net/url.rs is kept untouched for #321).
        if let Ok(malformed_url) = Url::parse("http://[::1/x") {
            let malformed_ctx = TabSecurityContext::from_document_url(
                1,
                malformed_url,
                None,
                Rc::new(RefCell::new(CookieJar::new())),
                Rc::new(RefCell::new(HstsCache::new())),
            )
            .with_document_generation(1);
            assert_eq!(
                StorageOriginKey::from_security_context(&malformed_ctx),
                Err(IpcStorageStatus::SecurityError)
            );
        }

        // Directly verify canonicalize_storage_host rejects malformed brackets.
        assert_eq!(
            canonicalize_storage_host("[::1"),
            Err(IpcStorageStatus::SecurityError)
        );
        assert_eq!(
            canonicalize_storage_host("::1]"),
            Err(IpcStorageStatus::SecurityError)
        );
        assert_eq!(
            canonicalize_storage_host("[not-an-ip]"),
            Err(IpcStorageStatus::SecurityError)
        );
    }

    #[test]
    fn spray_1024_origins_empty_entries_cannot_starve_unrelated_origin() {
        // 1. Subdomain spray of 1024 hosts under one registrable site with ("", "").
        let mut store = BrokerStorageStore::new();
        let victim = ctx_for(1, "https://victim.example/", 1);
        let victim_key = StorageOriginKey::from_security_context(&victim).unwrap();
        assert_eq!(
            store
                .execute(
                    1,
                    &victim,
                    &make_req(
                        1,
                        1,
                        1,
                        IpcStorageArea::Local,
                        IpcStorageOp::SetItem {
                            key: "keep".into(),
                            value: "safe".into(),
                        },
                    ),
                )
                .status,
            IpcStorageStatus::Ok
        );
        for i in 0..1024usize {
            let attacker = ctx_for(2, &format!("https://s{i}.attacker.test/"), 1);
            assert_eq!(
                store
                    .execute(
                        2,
                        &attacker,
                        &make_req(
                            2,
                            1,
                            i as u64 + 1,
                            IpcStorageArea::Local,
                            IpcStorageOp::SetItem {
                                key: String::new(),
                                value: String::new(),
                            },
                        ),
                    )
                    .status,
                IpcStorageStatus::Ok
            );
        }
        // Per-site cap keeps attacker bounded and victim intact!
        assert_eq!(store.local_get(&victim_key, "keep"), Some("safe"));
        assert!(store.local_bucket_count() <= 1 + DEFAULT_MAX_LOCAL_BUCKETS_PER_SITE);
        // Empty entry still charges the non-zero overhead floor.
        assert_eq!(storage_entry_bytes("", ""), MIN_STORAGE_ENTRY_BYTES);
        assert!(store.total_used_bytes() >= MIN_STORAGE_ENTRY_BYTES);

        // 2. 1024 distinct origins calling setItem("", ""): an unrelated new origin
        // still succeeds via LRU eviction.
        let mut store2 = BrokerStorageStore::new();
        for i in 0..1024usize {
            let attacker = ctx_for(1, &format!("https://evil{i}.test/"), 1);
            assert_eq!(
                store2
                    .execute(
                        1,
                        &attacker,
                        &make_req(
                            1,
                            1,
                            i as u64 + 1,
                            IpcStorageArea::Local,
                            IpcStorageOp::SetItem {
                                key: String::new(),
                                value: String::new(),
                            },
                        ),
                    )
                    .status,
                IpcStorageStatus::Ok
            );
        }
        let fresh_victim = ctx_for(3, "https://fresh.victim/", 1);
        let fresh_key = StorageOriginKey::from_security_context(&fresh_victim).unwrap();
        assert_eq!(
            store2
                .execute(
                    3,
                    &fresh_victim,
                    &make_req(
                        3,
                        1,
                        1,
                        IpcStorageArea::Local,
                        IpcStorageOp::SetItem {
                            key: "hello".into(),
                            value: "world".into(),
                        },
                    ),
                )
                .status,
            IpcStorageStatus::Ok
        );
        assert_eq!(store2.local_bucket_count(), DEFAULT_MAX_LOCAL_BUCKETS);
        assert_eq!(store2.local_get(&fresh_key, "hello"), Some("world"));
    }

    #[test]
    fn local_and_session_pools_isolated_and_per_tab_session_lru_evicts() {
        let mut store = BrokerStorageStore::with_quota(StorageQuotaConfig {
            max_local_buckets: 2,
            max_local_buckets_per_site: 2,
            max_session_buckets_per_tab: 2,
            max_session_buckets: 4,
            ..StorageQuotaConfig::default()
        });

        // Fill localStorage pool completely.
        for host in ["http://l1.test/", "http://l2.test/"] {
            let ctx = ctx_for(1, host, 1);
            assert_eq!(
                store
                    .execute(
                        1,
                        &ctx,
                        &make_req(
                            1,
                            1,
                            1,
                            IpcStorageArea::Local,
                            IpcStorageOp::SetItem {
                                key: "k".into(),
                                value: "v".into(),
                            },
                        ),
                    )
                    .status,
                IpcStorageStatus::Ok
            );
        }
        assert_eq!(store.local_bucket_count(), 2);

        // sessionStorage pool is independent and bounds cross-origin navigation per tab via LRU.
        let s1 = ctx_for(1, "http://s1.test/", 1);
        let s2 = ctx_for(1, "http://s2.test/", 2);
        let s3 = ctx_for(1, "http://s3.test/", 3);
        for (i, ctx) in [&s1, &s2].iter().enumerate() {
            assert_eq!(
                store
                    .execute(
                        1,
                        ctx,
                        &make_req(
                            1,
                            i as u64 + 1,
                            1,
                            IpcStorageArea::Session,
                            IpcStorageOp::SetItem {
                                key: "k".into(),
                                value: "v".into(),
                            },
                        ),
                    )
                    .status,
                IpcStorageStatus::Ok
            );
        }
        // Touch s1 so s2 becomes the LRU bucket.
        store.execute(
            1,
            &s1,
            &make_req(
                1,
                1,
                2,
                IpcStorageArea::Session,
                IpcStorageOp::GetItem { key: "k".into() },
            ),
        );
        assert_eq!(
            store
                .execute(
                    1,
                    &s3,
                    &make_req(
                        1,
                        3,
                        1,
                        IpcStorageArea::Session,
                        IpcStorageOp::SetItem {
                            key: "k".into(),
                            value: "v".into(),
                        },
                    ),
                )
                .status,
            IpcStorageStatus::Ok
        );
        assert_eq!(store.tab_session_bucket_count(1), 2);
        assert_eq!(store.local_bucket_count(), 2);
        assert_eq!(
            store.session_get(
                1,
                &StorageOriginKey::from_security_context(&s1).unwrap(),
                "k"
            ),
            Some("v")
        );
        assert_eq!(
            store.session_get(
                1,
                &StorageOriginKey::from_security_context(&s2).unwrap(),
                "k"
            ),
            None
        );
        assert_eq!(
            store.session_get(
                1,
                &StorageOriginKey::from_security_context(&s3).unwrap(),
                "k"
            ),
            Some("v")
        );
    }

    #[test]
    fn global_ram_cap_evicts_lru_and_enforces_entry_floor() {
        let mut store = BrokerStorageStore::with_quota(StorageQuotaConfig {
            max_bucket_bytes: 32,
            max_key_bytes: 16,
            max_value_bytes: 16,
            max_keys_per_bucket: 4,
            max_local_buckets: 10,
            max_local_buckets_per_site: 10,
            max_session_buckets_per_tab: 10,
            max_session_buckets: 10,
            max_total_bytes: 24,
        });
        let a = ctx_for(1, "http://a.test/", 1);
        let b = ctx_for(1, "http://b.test/", 2);
        let c = ctx_for(1, "http://c.test/", 3);
        let ka = StorageOriginKey::from_security_context(&a).unwrap();
        let kb = StorageOriginKey::from_security_context(&b).unwrap();
        let kc = StorageOriginKey::from_security_context(&c).unwrap();

        for (id, ctx) in [(1u64, &a), (2, &b), (3, &c)] {
            assert_eq!(
                store
                    .execute(
                        1,
                        ctx,
                        &make_req(
                            1,
                            id,
                            1,
                            IpcStorageArea::Local,
                            IpcStorageOp::SetItem {
                                key: "k".into(),
                                value: "123456".into(), // 2 + 12 = 14 bytes
                            },
                        ),
                    )
                    .status,
                IpcStorageStatus::Ok
            );
        }
        assert!(store.total_used_bytes() <= 24);
        assert_eq!(store.local_get(&ka, "k"), None);
        assert_eq!(store.local_get(&kb, "k"), None);
        assert_eq!(store.local_get(&kc, "k"), Some("123456"));

        // Over-global-cap single write fails without evicting existing data.
        let d = ctx_for(1, "http://d.test/", 4);
        assert_eq!(
            store
                .execute(
                    1,
                    &d,
                    &make_req(
                        1,
                        4,
                        1,
                        IpcStorageArea::Local,
                        IpcStorageOp::SetItem {
                            key: "k".into(),
                            value: "123456789012".into(), // 2 + 24 = 26 > 24
                        },
                    ),
                )
                .status,
            IpcStorageStatus::QuotaExceeded
        );
        assert_eq!(store.local_get(&kc, "k"), Some("123456"));
    }
}
