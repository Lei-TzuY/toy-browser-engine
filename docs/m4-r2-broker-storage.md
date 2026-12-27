# M4-R2 — Broker-Mediated `localStorage` and `sessionStorage`

**Base:** `main` at `53038f51736dcdb6791ed458f585cd6c6ac394f5` (M4-R1 merged, PR #322)
**Status:** Draft. Untrusted-Web HOLD and Production HOLD remain **ACTIVE**.
**Scope:** Origin-scoped `window.localStorage` and tab+origin-scoped `window.sessionStorage` inside the OS-confined `renderer_worker`.

## Problem

Under M3 and M4-R1 the confined Renderer had in-process `Vec<(String, String)>` storage instances per document, so values neither persisted across same-origin navigation nor respected cross-tab same-origin sharing, `sessionStorage` teardown, Broker-side quotas, or opaque-origin `SecurityError` rules. The Renderer must never gain direct filesystem access or the authority to pick its own storage partition.

## Design

Every `localStorage` and `sessionStorage` access inside the sandboxed Renderer is forwarded synchronously through a `StorageBridge` over TBIP v11 to the Broker. The Renderer sends **no origin, URL, or partition key** on the wire.

```
Renderer (untrusted)                           Broker (trusted)
─────────────────────                          ────────────────────────────────────────
localStorage / sessionStorage
  WorkerStorageBridge (StorageBridge) ──────►  StorageRequest {tab, epoch, id, area, op}
                                                 RendererStorageHost:
                                                   tab / epoch / monotonic id / turn cap
                                                   stale document_generation -> SecurityError
                                                 BrokerStorageStore (in-memory only):
                                                   StorageOriginKey::from_security_context(ctx)
                                                     opaque / credentialless -> SecurityError
                                                   local:   (scheme, host, port)
                                                   session: (tab_id, scheme, host, port)
                                                   quotas:  5 MiB / bucket, 64 KiB key,
                                                            1 MiB value, 4096 keys, 1024 buckets
  JS value or sanitized DOMException ◄───────  StorageResponse {tab, epoch, id, status, value}
```

### Consistency Model

All Web Storage operations are **synchronous RPC** over the existing per-tab stdin/stdout pipe during `render_tab`, `dispatch_input_event`, and `deliver_renderer_fetch_result`. Because the Broker serializes all operations against its single authoritative `BrokerStorageStore`:
- Reads immediately reflect writes committed by the same tab or any sibling same-origin tab (strong linearizable consistency per origin/tab).
- Failed `SetItem` calls (quota exceeded or security error) are atomic and leave any prior entry unchanged.
- Read-only and delete operations (`CheckAccess`, `GetItem`, `Key`, `Length`, `RemoveItem`, `Clear`) never allocate missing buckets; `RemoveItem` and `Clear` prune empty buckets.

### IPC (TBIP v11)

| Opcode | Direction | Message |
|---|---|---|
| `0x001B` | Renderer → Broker | `StorageRequest(IpcStorageRequest)` — `tab_id`, `document_epoch`, `request_id` (> 0, strictly increasing per epoch), `area` (`Local`/`Session`), `op` (`CheckAccess`, `GetItem`, `SetItem`, `RemoveItem`, `Clear`, `Key`, `Length`) |
| `0x000A` | Broker → Renderer | `StorageResponse(IpcStorageResponse)` — `tab_id`, `document_epoch`, `request_id`, closed `status` (`Ok`/`SecurityError`/`QuotaExceeded`), `value` (`None`/`String`/`Missing`/`Length`) |

Protocol invariants enforced before allocation:
- `IPC_PROTOCOL_VERSION = 11`
- `key.len() <= 64 KiB`, `value.len() <= 1 MiB`
- `request_id == 0` rejected on both encode and decode
- Unknown enum tags and trailing bytes rejected
- Non-`Ok` status MUST carry `IpcStorageValue::None` (zero Broker error strings, internal paths, or foreign origins ever cross IPC)
- Reversed direction opcodes rejected with `IpcError::UnauthorizedMessage`

### Origin & Isolation Rules

- **Allowed:** `http` and `https` tuple origins whose `Origin::of(&ctx.committed_url) == ctx.committed_origin` with non-empty host and non-zero port.
- **Rejected (`SecurityError`):** `data:`, `about:blank`, `file:`, `demo:`, `blob:`, `TabSecurityContext::storage_opaque == true` (sandboxed documents/iframes), and `CrossOriginEmbedderPolicy::Credentialless` documents.
- **Partitioning:**
  - `localStorage`: `(scheme, host, port)` shared across tabs in the same Broker session.
  - `sessionStorage`: `(tab_id, scheme, host, port)` isolated per tab and wiped by `TabRendererPool::close_tab`.
- **Quota (Broker-side):**
  - Default `5 MiB` per bucket using conservative accounting `max(utf8_bytes, utf16_units * 2)`.
  - `64 KiB` max key bytes, `1 MiB` max value bytes, `4096` max keys per bucket, `1024` max total buckets.
  - Exceeding any limit returns `QuotaExceeded` and throws `QuotaExceededError: Storage quota exceeded` to JS without terminating a compliant Worker.
- **Oversized local pre-check:** The Worker pre-checks key/value byte limits so an unframeable `setItem` rejects locally with `QuotaExceededError` (after confirming access) instead of crashing IPC.
- **Hostile Worker handling:** Wrong tab, wrong/stale epoch, zero or non-increasing `request_id`, oversized wire key/value, out-of-turn request before `RenderDocument`, or exceeding `MAX_STORAGE_REQUESTS_PER_TURN` (2048) fails the Worker closed (`RendererLifecycleState::Crashed`) and terminates it without mutating storage.

### Error Sanitization

JS receives only closed fixed strings:
- `SecurityError: Storage is disabled for this origin`
- `QuotaExceededError: Storage quota exceeded`

## Validation

- Unit tests in `src/ipc.rs`: TBIP v11 round-trips, direction checks, `request_id == 0`, unknown tags, non-`Ok` payload rejection, oversized key/value pre-allocation rejection, trailing bytes.
- Unit tests in `src/broker_storage.rs`: origin derivation, opaque/credentialless rejections, insertion-order CRUD, empty-bucket pruning, cross-origin and session tab isolation/teardown, UTF-16 & byte/key/bucket quotas, atomic overwrite failure, `RendererStorageHost` protocol violations & stale generation.
- Unit tests in `src/renderer_worker.rs`: mock `StorageBridge` covering Web Storage APIs, property/index access, `key(-1)` / `key(999)`, `QuotaExceededError`, and `SecurityError`.
- End-to-end & hostile worker suite in `tests/m4_r2_broker_storage.rs` against loopback HTTP and real `renderer_worker` / `m3_adversarial_probe`:
  - Same-origin `localStorage` CRUD, property/index access, navigation persistence, cross-tab sharing
  - Cross-origin isolation by port and host (`127.0.0.1` vs `localhost`)
  - `sessionStorage` per-tab isolation, navigation retention, and teardown on `close_tab`
  - Opaque origin `SecurityError` (`data:`, `about:blank`, `file:`, `storage_opaque`, `COEP: credentialless`)
  - Broker-enforced custom & default `5 MiB` quotas with atomic overwrite preservation
  - Stale `document_generation` rejection and storage inside click/`fetch().then()` handlers
  - Hostile worker probes: wrong tab, wrong epoch, stale epoch, duplicate id, zero id, oversized key, oversized value, per-turn flood, and out-of-turn request during `Ping`

## Limitations and Non-Claims

- Storage is **in-memory only** for the lifetime of the Broker session; no on-disk persistence is performed.
- Cross-tab `window` `storage` events are not yet dispatched across sandboxed tabs.
- `delete localStorage.key` and `Object.keys(localStorage)` enumeration are not yet modeled by the embedded JS engine.
- `in-process` non-sandboxed `Document` instances keep their existing `StorageRef` behavior unless a `StorageBridge` is installed.
- Untrusted-Web HOLD and Production HOLD remain **ACTIVE**; `v0.1.0` is untouched.
