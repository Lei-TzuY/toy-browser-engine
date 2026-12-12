# M3-R2 — Headless Full-Document Renderer Pipeline

Status: **PARTIAL / DRAFT ONLY**
Branch: m3/r2-full-renderer-isolation-20261206
Base: M3 R1 cc24bdd74f629bd273244d3d08415ece2a336631
PR: Draft stack planned on PR #295; no merge authorization is implied.

## Objective

Move the initial page-processing path out of the Broker for an explicit headless
mode, while preserving the Broker as the sole authority for network, cookies,
HSTS, local-file policy and tab identity.

This increment does **not** claim that the default interactive Browser::open
or --window path is sandboxed. The CLI rejects the combination
--sandboxed-renderer --window with exit code 2 rather than falling back to
in-process page execution.

## Implemented

1. Browser::open_sandboxed fetches the top-level response in the Broker,
   retains the original response bytes and constructs an empty Broker shadow
   Document. Page HTML is not parsed or executed in the Broker on this path.
2. renderer_worker receives the original HTML and constructs the actual
   Document inside the OS-confined process. The worker executes HTML parsing,
   DOM construction, inline and external scripts, linked stylesheet collection,
   img src fetch/decode, style, layout and paint.
3. CSS, script and image requests use SubresourceRequest metadata:
   destination, CORS mode, integrity and extra headers. SubresourceLoader
   forwards the metadata through Broker IPC.
4. BrokerResourceMediator evaluates every request against the committed
   TabSecurityContext; it retains authority over CookieJar, HSTS, transport,
   redirects, CORS/CORP/SRI and local-root checks. The worker never receives
   the Broker's cookie jar or storage object.
5. Worker JavaScript console output is quieted so stdout remains exclusively
   the framed TBIP channel.
6. CORS redirect validation tracks the effective origin per hop. A cross-origin
   redirect taints the request origin; subsequent requests carry Origin: null
   and the final response must authorize null. Credentialed CORS still
   requires Access-Control-Allow-Credentials: true.
7. Image cache keys include URL, destination, mode, integrity and extra headers,
   preventing entries authorized under one request policy from satisfying a
   request under a different policy.

## Windows 11 Evidence

| Verification | Result |
|---|---|
| cargo test --locked | PASS on Windows 11; full unit/integration suite |
| cargo test --locked renderer_worker::tests --lib | 2 passed |
| cargo test --locked --test m3_r2_cors_origin_taint | 2 passed |
| cargo test --locked --test m3_r2_renderer_pipeline | 2 passed; confined worker parity + fail-closed window guard |
| cargo check --locked --all-targets | PASS |
| Built-in demo normal vs confined headless screenshot | 800×600; 1,440,015 bytes each; byte-identical PPM |

Normal and confined screenshot SHA-256:

CEAE9BDF0CAC8C2EE2A2C1D0BD15E993F8F7147B3D54549511D195DB87F7B9DD

The integration fixture also asserts that the Broker shadow Document contains
no page script node, while the confined worker's output matches the trusted
in-process reference pixels.

These results establish parity for the tested initial-document fixture. They
do not establish general browser compatibility, arbitrary-site safety or
production readiness.

## Explicit Non-Claims / Remaining Work

- Default Browser::open and interactive --window still construct and mutate
  the page Document in the Broker.
- No stateful page-input/event IPC or interactive worker lifecycle.
- JavaScript fetch() / XHR and dynamic network requests are not mediated.
- document.cookie and localStorage are not bridged into the Renderer.
- CSS url() / @import, response headers/final redirect URLs and broader
  resource destinations need additional protocol work.
- No same-tab cross-origin iframe Site Isolation.
- No adversarial HTML/JS parser fuzzing or complete cross-platform independent
  review for this increment.

## Gate

Keep PR #295 and the R2 stack in Draft/HOLD. Do not merge, release, or lift
Untrusted-Web / Production HOLD until the interactive path, dynamic request
mediation, site isolation, full adversarial testing and independent Reviewer C
acceptance are complete.
