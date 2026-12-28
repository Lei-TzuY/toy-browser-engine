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
//! - No write ever evicts another origin's or another tab's bucket: once the
//!   per-origin, per-tab, or global limit is reached the write fails with
//!   `QuotaExceeded` and every existing bucket is left untouched.
//! - Stale `document_generation` fails closed with `SecurityError` so a
//!   request from an outgoing document never touches the new origin's data.
//! - Wrong tab, wrong epoch, zero/non-increasing request id, or per-turn flood
//!   returns `Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))`, causing
//!   the Broker to fail the hostile Worker closed.

use std::collections::HashMap;
use std::net::Ipv6Addr;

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
}

impl StorageBucket {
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
    ) -> Result<(), IpcStorageStatus> {
        let (_, next_total) = self.preview_set_item(&key, &value, quota)?;
        if let Some(idx) = self.entries.iter().position(|(k, _)| k == &key) {
            self.entries[idx].1 = value;
        } else {
            self.entries.push((key, value));
        }
        self.total_bytes = next_total;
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
        }
    }

    pub fn quota(&self) -> &StorageQuotaConfig {
        &self.quota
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
                let value = match self.get_bucket_mut(request.area, tab_id, &origin) {
                    Some(bucket) => match bucket.get_item(key) {
                        Some(v) => IpcStorageValue::String(v.to_string()),
                        None => IpcStorageValue::Missing,
                    },
                    None => IpcStorageValue::Missing,
                };
                ok_response(request, value)
            }
            IpcStorageOp::Key { index } => {
                let value = match self.get_bucket_mut(request.area, tab_id, &origin) {
                    Some(bucket) => match bucket.key(*index) {
                        Some(k) => IpcStorageValue::String(k.to_string()),
                        None => IpcStorageValue::Missing,
                    },
                    None => IpcStorageValue::Missing,
                };
                ok_response(request, value)
            }
            IpcStorageOp::Length => {
                let len = match self.get_bucket_mut(request.area, tab_id, &origin) {
                    Some(bucket) => bucket.len(),
                    None => 0,
                };
                ok_response(request, IpcStorageValue::Length(len))
            }
            IpcStorageOp::RemoveItem { key } => {
                match request.area {
                    IpcStorageArea::Local => {
                        let empty = if let Some(bucket) = self.local.get_mut(&origin) {
                            bucket.remove_item(key);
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
                // global RAM caps before allocating any bucket.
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

                // Never evict another origin's or another tab's bucket to make
                // room: once the origin, tab, or global limit is reached the
                // write fails with QuotaExceeded and existing data stays intact.
                let bucket_limit_reached = match request.area {
                    IpcStorageArea::Local => {
                        !self.local.contains_key(&origin)
                            && self.local.len() >= self.quota.max_local_buckets
                    }
                    IpcStorageArea::Session => {
                        !self.session.contains_key(&(tab_id, origin.clone()))
                            && (self.tab_session_bucket_count(tab_id)
                                >= self.quota.max_session_buckets_per_tab
                                || self.session.len() >= self.quota.max_session_buckets)
                    }
                };
                if bucket_limit_reached {
                    return error_response(request, IpcStorageStatus::QuotaExceeded);
                }
                if self.total_used_bytes().saturating_add(delta_bytes) > self.quota.max_total_bytes
                {
                    return error_response(request, IpcStorageStatus::QuotaExceeded);
                }

                let result = match request.area {
                    IpcStorageArea::Local => {
                        let bucket = self.local.entry(origin.clone()).or_default();
                        let res = bucket.set_item(key.clone(), value.clone(), &self.quota);
                        if res.is_err() && bucket.is_empty() {
                            self.local.remove(&origin);
                        }
                        res
                    }
                    IpcStorageArea::Session => {
                        let session_key = (tab_id, origin);
                        let bucket = self.session.entry(session_key.clone()).or_default();
                        let res = bucket.set_item(key.clone(), value.clone(), &self.quota);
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
        // Bucket count cap refuses a new origin instead of evicting another
        // origin's saved data.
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
            IpcStorageStatus::QuotaExceeded
        );
        assert_eq!(store.local_bucket_count(), 1);
        assert_eq!(store.local_get(&origin_a, "a"), Some("123"));
        assert_eq!(store.local_get(&origin_b, "x"), None);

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

    fn set_status(
        store: &mut BrokerStorageStore,
        ctx: &TabSecurityContext,
        request_id: u64,
        area: IpcStorageArea,
        key: &str,
        value: &str,
    ) -> IpcStorageStatus {
        store
            .execute(
                ctx.tab_id,
                ctx,
                &make_req(
                    ctx.tab_id,
                    ctx.document_generation,
                    request_id,
                    area,
                    IpcStorageOp::SetItem {
                        key: key.into(),
                        value: value.into(),
                    },
                ),
            )
            .status
    }

    fn key_of(ctx: &TabSecurityContext) -> StorageOriginKey {
        StorageOriginKey::from_security_context(ctx).unwrap()
    }

    #[test]
    fn spray_1024_origins_empty_entries_never_evicts_saved_data() {
        let mut store = BrokerStorageStore::new();
        let victim = ctx_for(1, "https://victim.example/", 1);
        assert_eq!(
            set_status(
                &mut store,
                &victim,
                1,
                IpcStorageArea::Local,
                "keep",
                "safe"
            ),
            IpcStorageStatus::Ok
        );
        let mut accepted = 0usize;
        let mut refused = 0usize;
        for i in 0..1100usize {
            let attacker = ctx_for(2, &format!("https://s{i}.attacker.test/"), 1);
            match set_status(&mut store, &attacker, 1, IpcStorageArea::Local, "", "") {
                IpcStorageStatus::Ok => accepted += 1,
                IpcStorageStatus::QuotaExceeded => refused += 1,
                other => panic!("unexpected status {other:?}"),
            }
        }
        // The global bucket limit fails closed with QuotaExceeded once reached;
        // the victim's saved data is never evicted to make room.
        assert_eq!(accepted, DEFAULT_MAX_LOCAL_BUCKETS - 1);
        assert_eq!(refused, 1100 - accepted);
        assert_eq!(store.local_bucket_count(), DEFAULT_MAX_LOCAL_BUCKETS);
        assert_eq!(store.local_get(&key_of(&victim), "keep"), Some("safe"));
        // Empty entries still charge the non-zero overhead floor.
        assert_eq!(storage_entry_bytes("", ""), MIN_STORAGE_ENTRY_BYTES);
        assert_eq!(
            store.total_used_bytes(),
            storage_entry_bytes("keep", "safe") + accepted * MIN_STORAGE_ENTRY_BYTES
        );
        // The victim origin can still update its existing bucket.
        assert_eq!(
            set_status(
                &mut store,
                &victim,
                2,
                IpcStorageArea::Local,
                "keep",
                "still-safe"
            ),
            IpcStorageStatus::Ok
        );
    }

    #[test]
    fn local_and_session_pools_isolated_and_per_tab_session_cap_refuses() {
        let mut store = BrokerStorageStore::with_quota(StorageQuotaConfig {
            max_local_buckets: 2,
            max_session_buckets_per_tab: 2,
            max_session_buckets: 4,
            ..StorageQuotaConfig::default()
        });

        // Fill localStorage pool completely.
        for host in ["http://l1.test/", "http://l2.test/"] {
            let ctx = ctx_for(1, host, 1);
            assert_eq!(
                set_status(&mut store, &ctx, 1, IpcStorageArea::Local, "k", "v"),
                IpcStorageStatus::Ok
            );
        }
        assert_eq!(store.local_bucket_count(), 2);

        // sessionStorage pool is independent of the full localStorage pool.
        let s1 = ctx_for(1, "http://s1.test/", 1);
        let s2 = ctx_for(1, "http://s2.test/", 2);
        let s3 = ctx_for(1, "http://s3.test/", 3);
        for ctx in [&s1, &s2] {
            assert_eq!(
                set_status(&mut store, ctx, 1, IpcStorageArea::Session, "k", "v"),
                IpcStorageStatus::Ok
            );
        }
        // The per-tab limit refuses a third origin instead of evicting one.
        assert_eq!(
            set_status(&mut store, &s3, 1, IpcStorageArea::Session, "k", "v"),
            IpcStorageStatus::QuotaExceeded
        );
        assert_eq!(store.tab_session_bucket_count(1), 2);
        assert_eq!(store.session_get(1, &key_of(&s1), "k"), Some("v"));
        assert_eq!(store.session_get(1, &key_of(&s2), "k"), Some("v"));
        assert_eq!(store.session_get(1, &key_of(&s3), "k"), None);

        // Another tab still has its own per-tab allowance, up to the global limit.
        for (i, host) in ["http://t1.test/", "http://t2.test/"].iter().enumerate() {
            let ctx = ctx_for(2, host, i as u64 + 1);
            assert_eq!(
                set_status(&mut store, &ctx, 1, IpcStorageArea::Session, "k", "v"),
                IpcStorageStatus::Ok
            );
        }
        // Global session limit (4) reached: a third tab is refused, nothing evicted.
        let t3 = ctx_for(3, "http://u1.test/", 1);
        assert_eq!(
            set_status(&mut store, &t3, 1, IpcStorageArea::Session, "k", "v"),
            IpcStorageStatus::QuotaExceeded
        );
        assert_eq!(store.session_bucket_count(), 4);
        assert_eq!(store.local_bucket_count(), 2);
    }

    #[test]
    fn global_ram_cap_refuses_without_evicting_and_enforces_entry_floor() {
        let mut store = BrokerStorageStore::with_quota(StorageQuotaConfig {
            max_bucket_bytes: 32,
            max_key_bytes: 16,
            max_value_bytes: 16,
            max_keys_per_bucket: 4,
            max_local_buckets: 10,
            max_session_buckets_per_tab: 10,
            max_session_buckets: 10,
            max_total_bytes: 24,
        });
        let a = ctx_for(1, "http://a.test/", 1);
        let b = ctx_for(2, "http://b.test/", 1);
        // 2 + 12 = 14 bytes.
        assert_eq!(
            set_status(&mut store, &a, 1, IpcStorageArea::Local, "k", "123456"),
            IpcStorageStatus::Ok
        );
        // Another origin (local) and another tab (session) are refused at the
        // global cap; the first origin's data is never evicted.
        assert_eq!(
            set_status(&mut store, &b, 1, IpcStorageArea::Local, "k", "123456"),
            IpcStorageStatus::QuotaExceeded
        );
        assert_eq!(
            set_status(&mut store, &b, 2, IpcStorageArea::Session, "k", "123456"),
            IpcStorageStatus::QuotaExceeded
        );
        assert_eq!(store.local_get(&key_of(&a), "k"), Some("123456"));
        assert_eq!(store.local_get(&key_of(&b), "k"), None);
        assert_eq!(store.session_bucket_count(), 0);
        // A small write that fits the remaining 10 bytes still succeeds.
        assert_eq!(
            set_status(&mut store, &b, 3, IpcStorageArea::Local, "k", "1234"),
            IpcStorageStatus::Ok
        );
        assert_eq!(store.total_used_bytes(), 14 + 10);
        // Empty entries are charged the floor: the store is now full.
        assert_eq!(
            set_status(&mut store, &a, 2, IpcStorageArea::Local, "", ""),
            IpcStorageStatus::QuotaExceeded
        );
        assert_eq!(store.local_get(&key_of(&a), "k"), Some("123456"));
        assert_eq!(store.local_get(&key_of(&b), "k"), Some("1234"));
    }

    #[test]
    fn multi_label_suffix_neighbours_cannot_evict_saved_data() {
        // Regression: a naive last-two-label grouping put every *.co.uk and
        // *.github.io site in one eviction pool, so 16 tiny writes from
        // unrelated sites evicted victim.co.uk's saved data.
        for suffix in ["co.uk", "github.io", "com.au"] {
            let mut store = BrokerStorageStore::new();
            let victim = ctx_for(1, &format!("https://victim.{suffix}/"), 1);
            assert_eq!(
                set_status(
                    &mut store,
                    &victim,
                    1,
                    IpcStorageArea::Local,
                    "token",
                    "keep-me"
                ),
                IpcStorageStatus::Ok
            );
            for i in 0..64u64 {
                let attacker = ctx_for(2, &format!("https://attacker{i}.{suffix}/"), 1);
                assert_eq!(
                    set_status(&mut store, &attacker, 1, IpcStorageArea::Local, "x", "1"),
                    IpcStorageStatus::Ok,
                    "unrelated {suffix} sites are not grouped into one pool"
                );
            }
            assert_eq!(
                store.local_get(&key_of(&victim), "token"),
                Some("keep-me"),
                "victim.{suffix} data must survive neighbouring sites' writes"
            );
            assert_eq!(store.local_bucket_count(), 65);
        }
    }

    #[test]
    fn subdomain_spray_cannot_wipe_other_site_local_or_other_tab_session() {
        // Regression: one site spraying ~13-16 subdomains past the 64 MiB
        // global cap evicted another site's localStorage and another tab's
        // sessionStorage through a global LRU.
        let mut store = BrokerStorageStore::new();
        let bank = ctx_for(1, "https://bank.victim.test/", 1);
        let mail = ctx_for(2, "https://mail.victim2.test/", 1);
        assert_eq!(
            set_status(
                &mut store,
                &bank,
                1,
                IpcStorageArea::Local,
                "token",
                "keep-me"
            ),
            IpcStorageStatus::Ok
        );
        assert_eq!(
            set_status(
                &mut store,
                &mail,
                1,
                IpcStorageArea::Session,
                "draft",
                "keep-me-too"
            ),
            IpcStorageStatus::Ok
        );
        let victims_bytes = store.total_used_bytes();

        // ~1 MiB of ASCII is accounted as ~2 MiB (UTF-16 units x 2).
        let chunk = "A".repeat(1024 * 1024 - 64);
        let half = "B".repeat(512 * 1024 - 64);
        let mut refused = 0usize;
        // localStorage spray from one site in tab 3.
        for i in 0..16u64 {
            let attacker = ctx_for(3, &format!("https://s{i}.attacker.test/"), i + 1);
            for (id, (key, value)) in [("a", &chunk), ("b", &chunk), ("c", &half)]
                .into_iter()
                .enumerate()
            {
                match set_status(
                    &mut store,
                    &attacker,
                    id as u64 + 1,
                    IpcStorageArea::Local,
                    key,
                    value,
                ) {
                    IpcStorageStatus::Ok => {}
                    IpcStorageStatus::QuotaExceeded => refused += 1,
                    other => panic!("unexpected status {other:?}"),
                }
            }
        }
        // sessionStorage spray from the same site in tab 4.
        for i in 0..17u64 {
            let attacker = ctx_for(4, &format!("https://x{i}.attacker.test/"), i + 1);
            for (id, key) in ["a", "b"].into_iter().enumerate() {
                match set_status(
                    &mut store,
                    &attacker,
                    id as u64 + 1,
                    IpcStorageArea::Session,
                    key,
                    &chunk,
                ) {
                    IpcStorageStatus::Ok => {}
                    IpcStorageStatus::QuotaExceeded => refused += 1,
                    other => panic!("unexpected status {other:?}"),
                }
            }
        }
        assert!(
            refused > 0,
            "the spray must hit the global limit and be refused"
        );
        assert!(store.total_used_bytes() <= DEFAULT_MAX_TOTAL_STORAGE_BYTES);
        assert!(store.total_used_bytes() > victims_bytes);
        assert_eq!(store.local_get(&key_of(&bank), "token"), Some("keep-me"));
        assert_eq!(
            store.session_get(2, &key_of(&mail), "draft"),
            Some("keep-me-too")
        );
    }
}
