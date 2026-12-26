# M4-R1 — Broker-Mediated JavaScript `fetch()` in the Confined Renderer

**Base:** `main` at `904bb28c1be0e99ee4742dc5f7cc15aa00bdd8ef` (M3 merged, PR #318)
**Status:** Draft. Untrusted-Web HOLD and Production HOLD remain **ACTIVE**.
**Scope:** JavaScript `fetch()` inside the sandboxed `renderer_worker` (headless
`--sandboxed-renderer` and the experimental `--sandboxed-renderer --window` path).

## Problem

Under M3 the confined Renderer's Document had no network: `fetch()` always
rejected with "no network is attached". Pages in the sandbox could not make
asynchronous requests, and the Renderer must never gain a socket.

## Design

The Renderer describes *what script asked for*; the Broker decides everything
else and runs the request through the fetch pipeline it already uses for
in-process pages.

```
Renderer (untrusted)                     Broker (trusted)
─────────────────────                    ───────────────────────────────────────
fetch(input, init)
  new Request() validation               
  RendererFetchBridge (≤ 6 pending) ──►  FetchRequest {tab, epoch, id, …}
                                           pool: tab / epoch / id / bound checks
                                           RendererFetchHost (per Worker)
                                           Browser::pump_renderer_fetches
                                             shadow Document JsRuntime
                                               request_data_from_parts (guards)
                                               COEP credentialless downgrade
                                               Integrity-Policy request gate
                                               authorize_request (origin, CORS,
                                                 mixed content, HSTS, SRI rules)
                                               FetchRegistry + C3 admission
                                               SessionNetwork (redirects, HSTS,
                                                 cookies, CORS redirect taint)
                                               settle_fetch + CORP/COEP gate
                                               CORS / opaque filtering
  promise settles as a task   ◄──────── FetchResponse / FetchError {epoch, id}
  (render, like a Tick)       ────────►  RenderResult
```

### IPC (TBIP v10)

| Opcode | Direction | Message |
|---|---|---|
| `0x0019` | Renderer → Broker | `FetchRequest(IpcFetchRequest)` — method, URL, headers (≤ 32), body (≤ 1 MiB), mode, credentials, redirect, referrer, Referrer-Policy, integrity |
| `0x001A` | Renderer → Broker | `FetchAbort { tab_id, document_epoch, fetch_id }` |
| `0x0008` | Broker → Renderer | `FetchResponse(IpcFetchResponse)` — already filtered; body ≤ 2 MiB, headers ≤ 128 |
| `0x0009` | Broker → Renderer | `FetchError { …, message ≤ 4 KiB }` |

`FetchRequest`/`FetchAbort` are asynchronous: the Broker never answers them
inline, so the existing strict request/response framing is unchanged. Answers
are delivered later as their own Broker message; the Worker settles the
promise, runs microtasks, and replies with a `RenderResult`, exactly like an
event-loop Tick. The decoder rejects unknown enum tags, non-boolean flags,
oversized fields (before allocation), fetch id 0, reversed directions, and any
opaque/opaque-redirect response that carries a URL, status, status text,
header, body or `redirected` flag.

### Request identity and lifecycle

- **Document epoch.** Both sides count `RenderDocument` messages per Worker
  process. Every fetch message carries that count. A mismatch is a protocol
  violation (the Worker is terminated); a stale answer is ignored by the
  Worker.
- **Document generation.** `TabSecurityContext::document_generation` records
  which committed Broker document a Renderer document was rendered for.
  Requests are only executed while the Broker still has that document
  committed; otherwise they are rejected and never run under the new origin,
  cookies or policy container.
- **Ids** are allocated by the Renderer and must be strictly increasing within
  a document; reuse is a protocol violation.
- **Bound.** The Renderer allows at most `MAX_IN_FLIGHT_FETCHES` (6) pending
  `fetch()` calls and rejects the next one with `TooManyRequests`. The Broker
  enforces the same bound over admitted + running + undelivered requests; a
  compliant Worker cannot exceed it, so the Broker fails the Worker closed if it
  does. Inside the bound, the shadow Document's `FetchRegistry` and backend
  admission (C3) still apply, and their rejection is delivered as a promise
  rejection.
- **Cancellation.** `AbortController`/`AbortSignal` (including timeouts) reject
  the promise in the Renderer; an unsent request is dropped locally and a sent
  one produces `FetchAbort`, which aborts the Broker-side signal so the shadow
  runtime cancels backend work. A new Renderer document (navigation, reload,
  resize re-render, recovery) aborts every outstanding request and drops
  undelivered answers. The Broker's own navigation cancels the old shadow
  Document's tasks as before.
- **Not a gesture.** Delivering an answer never mints a gesture token. A
  navigation, form submission or clipboard request sent in reply terminates the
  Worker; a `form.submit()` run by a fetch reaction is consumed in the Worker
  like a timer's.

### Policy reuse

No policy logic is duplicated. The Broker calls the existing implementations:

| Policy | Implementation reused |
|---|---|
| Request construction guards (method allowlist, header validity, forbidden and no-CORS header guards, body/method, referrer same-origin, Referrer-Policy token) | `fetch_api` guards via `JsRuntime::request_data_from_parts` |
| Committed origin, mixed content, same-origin/no-CORS rules, CORS preflight decision and cache, SRI requirements | `JsRuntime::authorize_request` / `start_fetch_for_request` on the shadow Document |
| Cookies, `credentials`, SameSite, HSTS upgrade, redirect modes, CORS redirect taint | Session `SessionNetwork` / `ReportingAwareNetwork` stack |
| CORS response validation and header filtering, opaque/opaque-redirect filtering, SRI digest check | `JsRuntime::settle_fetch` |
| CORP and COEP (enforced + report-only) on no-CORS responses, with Reporting API reports | `DocumentPolicyContainer::check_no_cors_response_with_report_only_credentials`, `build_coep_violation_reports` via `FetchResponseGate` |
| COEP `credentialless` | cross-origin no-CORS `include` is downgraded to `same-origin` before authorization |
| Integrity-Policy (enforced + report-only) | `evaluate_subresource_integrity_policy`, `build_integrity_violation_reports` |

The `FetchResponseGate` hook is installed per request only for Renderer
fetches; the in-process page runtime is unchanged.

Two rules added after independent review apply to both the in-process page
runtime and Broker-mediated fetches:

- A `no-cors` request whose `redirect` mode is not `follow` is a network
  error, raised in `request_data_from_parts` and `authorize_request` before
  any network I/O, Integrity-Policy report or CORP/COEP check
  (`no_cors_redirect_mode_is_valid`). This removes a credentialed
  cross-origin "does this URL redirect?" oracle and the path where a
  `manual` opaque-redirect settled before the no-CORS CORP/COEP gate.
- Fetch rejection messages never name a redirect target. Redirect errors no
  longer format the `Location` URL, and every page-visible rejection (the
  in-process promise and the Broker answer to the Renderer) passes through
  `redact_fetch_error_urls`, which cuts any URL in the message down to its
  origin, so no path, query or fragment reaches script.

### Window loop

Each frame, for every tab with a live Renderer document, the Broker pumps the
tab's queued requests through its session and delivers at most four answers,
updating the cached frame and wakeup schedule.

## Validation

- `tests/m4_r1_broker_fetch.rs` — 26 tests, all against real loopback sockets:
  - Broker level: same-origin GET/POST and forged-header stripping; invalid
    method/URL/body/header rejection without network I/O; CORS allow, deny,
    preflight and same-origin mode; cookies, `credentials: omit`, credentialed
    CORS, Set-Cookie absorption without exposure; redirect follow/error/manual
    and tainted-origin CORS; CORP under `require-corp`; `credentialless`
    cookie stripping (with a control); SRI match/mismatch and the no-CORS SRI
    oracle; HSTS upgrade of `http://` fetches over TLS; C3 capacity rejection;
    host protocol violations; no old-document request after navigation;
    no cross-origin redirect `Location` (path, query, secret) in Broker or
    in-process rejection messages; `no-cors` with `redirect: manual`/`error`
    rejected before the network, including under COEP `require-corp`, in
    both the Broker and in-process paths.
  - End to end through the sandboxed `renderer_worker`: JSON POST over loopback
    HTTP and verified TLS; CORS denial reaching script; the seventh concurrent
    fetch rejecting; `AbortController`; a new document never receiving a stale
    answer.
  - Hostile Worker (`m3_adversarial_probe`): wrong tab, wrong epoch, duplicate
    id, flood beyond the bound, and a navigation forged in reply to a fetch
    answer all terminate the Worker.
- Unit tests: TBIP v10 round trips, direction checks and malformed payloads
  (`ipc`), and Worker-side bridge behavior (`renderer_worker`): request
  recording, settlement of text/JSON/headers, rejections, opaque responses,
  stale epochs, aborts and the Renderer-side bound.

## Limitations and non-claims

- `XMLHttpRequest`, streaming bodies (`ReadableStream`), `Blob`/`FormData`
  request bodies, `keepalive`, and `fetch()` from workers are not implemented.
- The Broker does not parse page HTML, so `<meta name="referrer">` in the page
  does not change the Referrer-Policy of Broker-mediated fetches; the committed
  document's defaults apply.
- Request bodies are limited to 1 MiB and responses to 2 MiB per IPC frame;
  larger responses reject with a TypeError rather than streaming.
- Integrity-Policy `blocked-destinations` currently names only `script` and
  `style`; `fetch()` has an empty destination and is evaluated (and reported)
  but not blocked by such policies.
- Answers are delivered while the Worker is idle; a page that keeps its budget
  full receives at most four answers per window frame.
- This increment has not had an independent security review. Untrusted-Web
  HOLD and Production HOLD remain active; `v0.1.0` is untouched.
