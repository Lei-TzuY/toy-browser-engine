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
/// Default maximum total buckets (local + session) kept in memory.
pub const DEFAULT_MAX_STORAGE_BUCKETS: usize = 1024;
/// Maximum `StorageRequest` messages a Worker may send during one IPC turn.
pub const MAX_STORAGE_REQUESTS_PER_TURN: usize = 2048;

/// Quota limits enforced by the Broker before storing any entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StorageQuotaConfig {
    pub max_bucket_bytes: usize,
    pub max_key_bytes: usize,
    pub max_value_bytes: usize,
    pub max_keys_per_bucket: usize,
    pub max_buckets: usize,
}

impl Default for StorageQuotaConfig {
    fn default() -> Self {
        Self {
            max_bucket_bytes: DEFAULT_STORAGE_QUOTA_BYTES,
            max_key_bytes: DEFAULT_MAX_STORAGE_KEY_BYTES,
            max_value_bytes: DEFAULT_MAX_STORAGE_VALUE_BYTES,
            max_keys_per_bucket: DEFAULT_MAX_STORAGE_KEYS_PER_BUCKET,
            max_buckets: DEFAULT_MAX_STORAGE_BUCKETS,
        }
    }
}

/// Conservative byte cost for a stored string: `max(utf8_bytes, utf16_units * 2)`.
pub fn storage_string_bytes(s: &str) -> usize {
    s.len().max(s.encode_utf16().count().saturating_mul(2))
}

/// Conservative byte cost for one `(key, value)` pair.
pub fn storage_entry_bytes(key: &str, value: &str) -> usize {
    storage_string_bytes(key).saturating_add(storage_string_bytes(value))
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
        if host.is_empty() || *port == 0 {
            return Err(IpcStorageStatus::SecurityError);
        }
        if Origin::of(&ctx.committed_url) != ctx.committed_origin {
            return Err(IpcStorageStatus::SecurityError);
        }
        Ok(Self {
            scheme: scheme.clone(),
            host: host.clone(),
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

    fn set_item(
        &mut self,
        key: String,
        value: String,
        quota: &StorageQuotaConfig,
    ) -> Result<(), IpcStorageStatus> {
        if key.len() > quota.max_key_bytes || value.len() > quota.max_value_bytes {
            return Err(IpcStorageStatus::QuotaExceeded);
        }
        let new_bytes = storage_entry_bytes(&key, &value);
        if let Some(idx) = self.entries.iter().position(|(k, _)| k == &key) {
            let old_bytes = storage_entry_bytes(&self.entries[idx].0, &self.entries[idx].1);
            let next_total = self
                .total_bytes
                .saturating_sub(old_bytes)
                .checked_add(new_bytes)
                .ok_or(IpcStorageStatus::QuotaExceeded)?;
            if next_total > quota.max_bucket_bytes {
                return Err(IpcStorageStatus::QuotaExceeded);
            }
            self.entries[idx].1 = value;
            self.total_bytes = next_total;
            Ok(())
        } else {
            if self.entries.len() >= quota.max_keys_per_bucket {
                return Err(IpcStorageStatus::QuotaExceeded);
            }
            let next_total = self
                .total_bytes
                .checked_add(new_bytes)
                .ok_or(IpcStorageStatus::QuotaExceeded)?;
            if next_total > quota.max_bucket_bytes {
                return Err(IpcStorageStatus::QuotaExceeded);
            }
            self.entries.push((key, value));
            self.total_bytes = next_total;
            Ok(())
        }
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

    fn total_buckets(&self) -> usize {
        self.local.len().saturating_add(self.session.len())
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
                let bucket = self.get_bucket(request.area, tab_id, &origin);
                let value = match bucket.and_then(|b| b.get_item(key)) {
                    Some(v) => IpcStorageValue::String(v.to_string()),
                    None => IpcStorageValue::Missing,
                };
                ok_response(request, value)
            }
            IpcStorageOp::Key { index } => {
                let bucket = self.get_bucket(request.area, tab_id, &origin);
                let value = match bucket.and_then(|b| b.key(*index)) {
                    Some(k) => IpcStorageValue::String(k.to_string()),
                    None => IpcStorageValue::Missing,
                };
                ok_response(request, value)
            }
            IpcStorageOp::Length => {
                let len = self
                    .get_bucket(request.area, tab_id, &origin)
                    .map_or(0, StorageBucket::len);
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
                // Pre-check single-item caps before allocating a new bucket.
                if key.len() > self.quota.max_key_bytes || value.len() > self.quota.max_value_bytes
                {
                    return error_response(request, IpcStorageStatus::QuotaExceeded);
                }
                let result = match request.area {
                    IpcStorageArea::Local => {
                        if !self.local.contains_key(&origin)
                            && self.total_buckets() >= self.quota.max_buckets
                        {
                            return error_response(request, IpcStorageStatus::QuotaExceeded);
                        }
                        let bucket = self.local.entry(origin.clone()).or_default();
                        let res = bucket.set_item(key.clone(), value.clone(), &self.quota);
                        if res.is_err() && bucket.is_empty() {
                            self.local.remove(&origin);
                        }
                        res
                    }
                    IpcStorageArea::Session => {
                        let session_key = (tab_id, origin);
                        if !self.session.contains_key(&session_key)
                            && self.total_buckets() >= self.quota.max_buckets
                        {
                            return error_response(request, IpcStorageStatus::QuotaExceeded);
                        }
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
            max_buckets: 1,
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
        // Bucket count cap.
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
}
