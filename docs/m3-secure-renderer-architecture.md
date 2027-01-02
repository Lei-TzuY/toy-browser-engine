# M3 Secure Multi-Process Renderer Architecture & Threat Model

> **Governance & Safety Scope:** This document covers M3 R1 (`m3/secure-renderer`, PR #295) and the stacked M3-R2 headless full-document pipeline (`m3/r2-full-renderer-isolation-20261206`, draft PR #296), tracked by [Issue #293](https://github.com/Lei-TzuY/toy-browser-engine/issues/293).
>
> - **M2 `main` Positioning:** Trusted-Content Research Preview (`v0.1.0` untouched at `a065c9d3`).
> - **M3-R2 Progress:** The explicit headless `--sandboxed-renderer` path now sends original HTML to the confined worker, which owns parsing, DOM construction, inline/external script execution, linked stylesheets, `img src` fetch/decode, layout and paint. Subresources are Broker-mediated.
> - **Interactive Renderer Status:** The default Browser::open / --window path remains in-process. The explicit --sandboxed-renderer --window path is now available as an experimental opt-in: the confined Worker owns page DOM, script execution, layout, paint and supported input; the Broker owns chrome, navigation, network policy, form submission and clipboard mediation. M3-R7 adds primary-mouse pointer events.
> - **Explicit Active HOLDs:** Dynamic JavaScript Fetch/XHR, CSS url() / @import, cookie/storage bridges, a complete Worker timer/rAF/fetch-completion event loop, general document selection, contenteditable, pointer capture, touch/pen, cross-origin iframe Site Isolation, fuzzing and real Windows IME (U24, Issue #292) remain incomplete. Untrusted-Web HOLD and Production HOLD are not lifted.

---

## 1. Multi-Process Architecture Overview

Process separation alone is **not** a sandbox. M3 establishes both a **process/privilege boundary** between the trusted **Browser (Broker)** and untrusted **Renderer Worker(s)**, and **kernel-enforced OS confinement** around every Renderer process.

```mermaid
flowchart TB
    subgraph Broker["Trusted Browser (Broker) Process — Normal User Privilege"]
        UI["Window & Event Loop (src/main.rs, src/tabs.rs, src/platform.rs, minifb)"]
        Clip["OS Clipboard Gateway (src/clipboard.rs CF_UNICODETEXT)"]
        AsyncNav["Non-Blocking Top-Level Navigation (src/async_nav.rs + NavigationNetwork)"]
        NetCreds["TLS/HTTP Loader, CookieJar, HSTS, local_root (src/net/, cookie*, hsts*)"]
        Pool["TabRendererPool & Lifecycle Recovery (src/broker.rs)"]
        Med["BrokerResourceMediator: CORS/CORP/SRI + Reporting API (src/broker.rs)"]
        UI --> AsyncNav
        AsyncNav --> NetCreds
        UI --> Clip
        UI --> Pool
        NetCreds --> Med
    end

    subgraph Tab1["Tab 1 Renderer Worker (src/bin/renderer_worker)"]
        W1["renderer_worker (HTML -> DOM -> JS -> CSS/images -> layout -> paint)"]
        C1["OS Sandbox: Windows AppContainer+Win32k+Job | Linux NNP+seccomp-bpf+RLIMIT"]
        W1 --- C1
    end

    subgraph Tab2["Tab 2 Renderer Worker (src/bin/renderer_worker)"]
        W2["renderer_worker (Isolated Heap & Address Space)"]
        C2["OS Sandbox: Distinct AppContainer SID / Isolated Child Process"]
        W2 --- C2
    end

    Pool <-->|"TBIP v7 Framed Pipe + TimedFrameReader (<= 4 MiB ctrl / 16 MiB px)"| W1
    Pool <-->|"TBIP v7 Framed Pipe + TimedFrameReader (<= 4 MiB ctrl / 16 MiB px)"| W2
    Med <-->|"Mediated RequestSubresource / SubresourceResponse"| W1
    Med <-->|"Mediated RequestSubresource / SubresourceResponse"| W2
```

---

## 2. Subresource Mediation & Crash Recovery Sequence

```mermaid
sequenceDiagram
    participant UI as "Broker UI Thread"
    participant Pool as "TabRendererPool + BrokerResourceMediator"
    participant R1 as "Tab 1 Confined Renderer"
    participant R2 as "Tab 2 Confined Renderer"

    UI->>Pool: "render_tab(tab_id=1, TabSecurityContext, html, css, 800x600)"
    Pool->>R1: "RenderDocument (TBIP v7 frame)"
    R1-->>Pool: "RequestSubresource(tab_id=1, forged Cookie/Origin)"
    Pool->>Pool: "Verify tab_id==1, strip forbidden headers, check local_root/CORS/CORP/SRI"
    alt "Policy Denied / Cross-Tab Spoof / Traversal"
        Pool-->>R1: "SubresourceDenied(reason)"
    else "Authorized by Broker"
        Pool-->>R1: "SubresourceResponse(status, mime, bytes; Set-Cookie stripped)"
    end
    alt "Normal Render"
        R1-->>Pool: "RenderResult(width, height, sha256, rgba_pixels)"
        Pool->>UI: "Composited Pixel Framebuffer"
    else "Worker Crash or CPU Timeout"
        R1--xPool: "BrokenPipe / TimedOut"
        Pool->>R1: "TerminateJobObject / SIGKILL (Tab 1 marked Crashed)"
        Note over R2: "Sibling Tab 2 keeps original PID and renders undisturbed"
        Pool->>R1: "recover_tab(1): Respawn fresh confined worker + Ping/Pong"
    end
```

---

## 3. Trust Boundaries & Component Separation

| Trust Domain | Trusted **Broker** (`browser_engine`) | Confined **Renderer** (`renderer_worker`) |
|---|---|---|
| **Windowing, Input, Clipboard** | Owns OS HWND, keyboard/pointer events, `SystemClipboard` (`CF_UNICODETEXT`), and user gestures | Zero window handles; **zero** static `user32.dll`, `gdi32.dll`, `imm32.dll`, or `win32u.dll` PE imports |
| **Credentials, Origin & Reporting Policy** | Owns `CookieJarRef`, `HstsCacheRef`, committed COEP / Integrity-Policy containers, response-committed `Reporting-Endpoints`, and report delivery/retry state; Browser binds all of them to the final committed response | Never reads or writes cookies/HSTS, policy containers, endpoint mappings, or reporting queues; `Set-Cookie` is stripped before responses reach IPC |
| **Network & Filesystem I/O** | Executes TCP/TLS (`rustls`), HTTP/1.1 redirects, and `local_root` scoped `FileLoader::load_within` | Zero ambient socket creation, zero arbitrary disk R/W outside read-only font preload (`preload_primary_font`) |
| **Parsing, Style, Layout, Paint** | In the M3-R2 headless path, fetches top-level bytes, mediates subresources and composites validated RGBA pixels; the default interactive path still owns its in-process Document | In the M3-R2 headless path, executes `html::parse_html`, DOM construction, inline/external scripts, linked CSS, `img src` decoding, `style_tree`, `layout_tree`, `paint`; no HWND or page-input ownership |

---

## 4. Strict Framed IPC Schema & Hardening (`src/ipc.rs`)

Every pipe frame uses the binary `TBIP` v7 envelope:

`[MAGIC = "TBIP" (4B)] [VERSION = 7 (u16 LE)] [MSG_TYPE (u16 LE)] [PAYLOAD_LEN (u32 LE)] [PAYLOAD]`

Security invariants enforced prior to and during decoding:
1. **Pre-Allocation Caps:** Control frames are capped at `MAX_IPC_CONTROL_FRAME_BYTES = 4 MiB`; `MSG_RENDER_RESULT` pixel payloads are capped at `MAX_IPC_FRAMEBUFFER_BYTES = 16 MiB` (`2048 x 2048 x 4` checked via `checked_rgba_len` with `u32::checked_mul`). Oversized length headers (e.g., `0xFFFF_FFFF`) are rejected **before** allocation.
2. **Strict Direction & Opcode Allowlist:** Broker rejects unknown opcodes, reserved privileged opcodes (`>= 0xFF00`), and Broker-to-Renderer opcodes (`0x0001..=0x0005`) sent in reverse with `IpcError::UnauthorizedMessage`.
3. **Fail-Closed Stream & Timeout:** `TimedFrameReader` runs a dedicated pipe reader thread backing `recv_timeout(timeout)`, preventing a stalled or CPU-looping worker from deadlocking the Broker, and terminates the reader stream fail-closed on the first corrupted frame.
4. **Canonical Field Bounds:** String fields enforce `MAX_IPC_URL_BYTES` (4 KiB), `MAX_IPC_HTML_BYTES` (2 MiB), `MAX_IPC_SUBRESOURCE_BYTES` (2 MiB), `MAX_IPC_HEADER_COUNT` (32), strict UTF-8 decoding, and zero trailing unread bytes (`ensure_exhausted`).

---

## 5. OS-Level Confinement Mechanisms

### Windows (`src/sandbox/windows.rs`)

| Layer | Win32 Mechanism | Security Effect |
|---|---|---|
| **Capabilityless AppContainer** | `CreateAppContainerProfile("tbe.m3.<pid>.<tab>.<seq>")` + `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` (`CapabilityCount = 0`) | Unique per-tab AppContainer package SID (`S-1-15-2-...`), Low integrity RID (`0x1000`), zero internet/private-network/document capabilities; blocks arbitrary filesystem R/W, cross-renderer ACLs, `OpenProcess`, and outbound/loopback TCP |
| **Win32k & Exploit Mitigations** | `PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY` (`DEP`, `SEHOP`, `WIN32K_SYSTEM_CALL_DISABLE_ALWAYS_ON`, `EXTENSION_POINT_DISABLE`, `PROHIBIT_DYNAMIC_CODE`, `IMAGE_LOAD_PREFER_SYSTEM32`) | Disables kernel `win32k.sys` syscall surface (blocking `user32.dll` init with `ERROR_DLL_INIT_FAILED = 1114`), blocks JIT/dynamic code pages, blocks DLL injection extension points |
| **Child Process Prevention** | `PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY` (`PROCESS_CREATION_CHILD_PROCESS_RESTRICTED = 1`) + `DETACHED_PROCESS` | Blocks child process creation at `CreateProcess` kernel boundary (`ERROR_CHILD_PROCESS_BLOCKED = 367`). Uses `DETACHED_PROCESS` (`0x8`) rather than `CREATE_NO_WINDOW` (`0x0800_0000`) because `CREATE_NO_WINDOW` invokes console host spawning during DLL initialization and is blocked (`0xC0000142`) by `CHILD_PROCESS_RESTRICTED` |
| **Handle Hygiene** | `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (`[stdin_read, stdout_write]`) | Prevents leaking any ambient Broker handles into the Renderer |
| **Job Object Containment** | `KILL_ON_JOB_CLOSE`, `ACTIVE_PROCESS = 1`, `PROCESS_MEMORY` cap, `JOB_TIME` CPU cap, `JOB_OBJECT_UILIMIT_ALL` | Reaps orphan workers on Broker crash/exit, enforces RAM & CPU caps, blocks USER handles & clipboard access (`ReadClipboard`/`WriteClipboard`) |
| **Token Privilege Hygiene** | AppContainer token checked via `GetTokenInformation(TokenPrivileges)` | Holds at most `SeChangeNotifyPrivilege` (LUID 23, required for traverse checking into `%TEMP%\agent_disposable\`); any unexpected privilege marks `confined = false`. Restricted-Token (`0` privs) + Low IL (`0x1000`) fallback is retained strictly as an explicit `limitations`-logged fallback |

### Linux (`src/sandbox/linux.rs`)

| Layer | Kernel Mechanism | Security Effect |
|---|---|---|
| **Process & FD Hygiene (`pre_exec`)** | Close fds `>= 3`, `prctl(PR_SET_DUMPABLE, 0)`, `prctl(PR_SET_NO_NEW_PRIVS, 1)` | Closes leaked descriptors, prevents `ptrace` / `/proc/pid/mem` attachment, bars privilege escalation across `execve` |
| **Namespaces (`pre_exec`)** | `unshare(CLONE_NEWUSER \| CLONE_NEWNET \| CLONE_NEWIPC \| CLONE_NEWNS)` with uid/gid mapping | Isolates network/IPC/mount namespaces where permitted by host kernel; honestly records fallback in `ConfinementReport.limitations` when blocked by Ubuntu/AppArmor unprivileged userns restrictions |
| **Resource Limits (`pre_exec` + startup)** | `RLIMIT_CORE = 0`, `RLIMIT_NOFILE = 32`, `RLIMIT_AS`, `RLIMIT_CPU`, `RLIMIT_FSIZE = 0` | Prevents coredumps, fd exhaustion, unbounded RAM/VM allocation, CPU spin, and file writes |
| **Strict `seccomp-bpf` Allowlist** | `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER)` (`x86_64` / `aarch64`) after font preload | Permits only minimal compute, heap (`mmap`/`brk`), futex, and stdio pipe syscalls plus read-only `prctl(PR_GET_SECCOMP \| PR_GET_NO_NEW_PRIVS)` validated via `seccomp_data.args[0]`. `tgkill` is limited to the worker's own PID and `prlimit64` to reading its own limits, because both select a target by PID and the worker shares the Broker's UID and PID namespace. Blocks (`-EPERM`) `open`/`openat`/`openat2`/`newfstatat`/`statx`/`socket`/`connect`/`execve`/`fork`/`vfork`/`clone`/`ptrace`/`process_vm_readv`/`io_uring_setup` |

---


## 5A. Fail-Closed Renderer Admission

The Broker admits a Renderer only after its handshake report satisfies the
minimum platform-specific isolation policy:

- **Windows:** a real capabilityless AppContainer must be active, integrity must
  be Low, and Win32k lockdown, dynamic-code mitigation, child-process
  restriction and Job Object UI restrictions must all be verified.
- **Linux:** both `PR_SET_NO_NEW_PRIVS` and the worker seccomp-BPF allowlist must
  be active. A network namespace is desirable but is not required when the
  seccomp policy is active and denies socket-related syscalls.
- **Fallbacks:** Restricted Token + Low Integrity on Windows is telemetry only;
  it is not admitted as an untrusted Renderer because it does not provide
  AppContainer network/filesystem isolation.
- **Failure:** if any required condition is missing or cannot be verified, the
  Broker terminates the worker before sending it a document. No in-process or
  reduced-sandbox fallback is permitted for the sandboxed Renderer path.

## 6. Confused-Deputy Prevention & Non-Blocking Async Navigation

- **Broker Resource Mediation (`src/broker.rs`):** `BrokerResourceMediator` binds every IPC stream to its Broker-owned `expected_tab_id` and `TabSecurityContext` (`committed_url`, `committed_origin`, `local_root`). Renderer-supplied credential/policy headers are discarded, cross-tab `tab_id` mismatches are rejected, and `file://` access is checked against the Broker's `local_root`. CORS (`validate_subresource_cors_response_with_origin`), explicit CORP response policy, and committed COEP (enforced and report-only) are evaluated against the response in the Broker. Committed Integrity-Policy (enforced and report-only) is a request-time gate: the Broker evaluates the actual Fetch mode and supported integrity metadata before `ResourceLoader::fetch_once`; classic SRI digest verification remains a post-response step. Browser derives both document policy containers and the `Reporting-Endpoints` mapping from the final successful top-level response and replaces them atomically with each committed navigation; intermediate redirect policy is not inherited. Enforced `credentialless` strips Cookie and Set-Cookie processing on cross-origin no-CORS hops before the COEP response check. Report-only policy results never block delivery or alter credentials. After a cross-origin redirect taints the request origin, subsequent hops send `Origin: null` and the final CORS response must authorize `null`; local opaque origins also serialize as `null`.
- **Reporting API Delivery:** COEP/CORP and Integrity-Policy decisions create spec-shaped reports only when their committed policy names a valid Reporting-Endpoints group. The Browser-owned `ReportingCoordinator` uses bounded pre-dispatch and delayed-retry queues (256 report records each per document), coalesces reports by resolved endpoint, retries transient failures, and applies endpoint removal after `410 Gone`. HTTP endpoints are accepted only for localhost names or literal loopback IP addresses; DNS lookalikes beginning with `127.` and hostless HTTPS URLs fail closed. Report requests use a dedicated high-bit Fetch ID namespace and are routed away from the page Fetch completion registry. Cross-origin report POSTs first perform a browser-owned CORS OPTIONS preflight, validate ACAO/ACAM/ACAH, and reuse the session-scoped preflight permission cache; a failed preflight never dispatches the POST and becomes a retryable delivery failure. Both OPTIONS and POST use `credentials=omit` before CookieNetwork dispatch, and report requests use redirect mode `error`; they cannot recurse through `BrokerResourceMediator`. Previous-document coordinators remain alive while their in-flight deliveries and retries settle, subject to a session-wide cap of four retired coordinators. When the cap is exceeded, the oldest coordinator is cancelled and its pending, in-flight, and delayed-retry reports are discarded with an aggregate count; each new document still receives a disjoint ID namespace and endpoint mapping. `Browser::settle_network()` drains currently-dispatchable report deliveries; future backoff retries remain scheduled for the normal event loop.
- **Request Metadata & Image Cache:** Stylesheet, script and image requests carry destination, CORS mode and integrity metadata over IPC. Image cache keys include URL plus request policy (destination/mode/integrity/headers), preventing a cached no-CORS image from satisfying a later CORS/SRI request.
- **Non-Blocking Top-Level Navigation (`src/async_nav.rs`):** `Browser::begin_async_navigate`, `Browser::begin_async_reload`, and `Browser::poll_async_navigate` move blocking `ResourceLoader::fetch_once` hops off the 60 Hz `--window` loop in `src/tabs.rs` & `src/main.rs`. Redirect planning (`RedirectPlanner`), HSTS upgrades, `Set-Cookie` absorption, and SameSite classification stay on the Broker thread between hops, while `drop` cleanly cancels superseded slow navigations without touching active history or U22/U23 error recovery.

---

## 7. Residual Risks & Explicit Non-Claims

1. **Default vs Explicit Interactive Path:** The default Browser::open / --window path still constructs and mutates its Document in-process. The explicit --sandboxed-renderer --window path now routes the visible window through the persistent per-tab confined Renderer: the Worker owns page DOM, script execution, layout, paint and supported page input; the Broker owns tab chrome, top-level navigation, network policy, form submission and clipboard mediation. This is an experimental opt-in path, not the default and not a production security claim.
2. **Fetch and Stateful Web APIs Remain Incomplete:** Since M4-R1 (draft), JavaScript `fetch()` is mediated end-to-end through the Broker (see [m4-r1-broker-fetch.md](m4-r1-broker-fetch.md)). XHR, dynamic resource requests, CSS url() / @import, document.cookie and localStorage bridges are not yet mediated. The Renderer receives no Broker cookie jar or storage object.
3. **Site-Per-Process vs Tab-Per-Process:** M3 spawns one isolated AppContainer/sandboxed process per `tab_id` (`TabRendererPool`). Full same-tab cross-origin iframe process splitting is out of scope for this increment.
4. **Host Kernel Namespace Policies:** Unprivileged Linux user/net namespaces may be disabled by host AppArmor (`apparmor_restrict_unprivileged_userns=1`), in which case `seccomp-bpf` + `NO_NEW_PRIVS` + `RLIMIT_*` still block sockets/files while telemetry honestly logs the limitation. There is no PID namespace: process isolation between the Renderer, the Broker and sibling Renderers rests on the seccomp filter, and `sched_getaffinity` can still reveal whether a PID exists.
5. **No Untrusted Web / Production Release Authorization:** Neither M2 (`main`) nor the M3 draft branches lift **Untrusted-Web HOLD** or **Production HOLD**.

---

## 8. M3-R2 Headless Full-Document Pipeline

### Implemented

- `Browser::open_sandboxed` fetches the top-level response in the Broker, stores the original HTML bytes and constructs an empty Broker shadow Document. Page HTML is not parsed in the Broker on this path.
- `renderer_worker` constructs the real Document in the confined process and executes HTML parsing, inline/external JavaScript, linked stylesheet collection, `img src` fetch/decode, style, layout and paint.
- CSS, script and image requests pass destination, CORS mode and integrity metadata over `RequestSubresource`. The Broker uses the committed tab context (including final-response COEP and Integrity-Policy), CookieJar/HSTS and `BrokerResourceMediator`; the Renderer never receives those state objects.
- Worker JavaScript console output is suppressed from stdout so framed TBIP messages cannot be corrupted.
- CORS validation now tracks the effective origin per redirect hop. After a cross-origin redirect, subsequent requests carry `Origin: null`; the final response must authorize `null`. Credentialed CORS still requires `Access-Control-Allow-Credentials: true`.
- Image cache entries are keyed by URL and request policy, not URL alone.

### Evidence collected on Windows 11

| Check | Result |
|---|---|
| `cargo test --locked` | PASS on Windows 11; full unit/integration suite |
| `cargo test --locked renderer_worker::tests --lib` | 2 passed |
| `cargo test --locked --test m3_r2_cors_origin_taint` | 2 passed |
| `cargo test --locked --test m3_r2_renderer_pipeline` | 2 passed; confined worker parity + fail-closed window guard |
| `cargo check --locked --all-targets` | PASS |
| Built-in demo, normal vs confined headless PPM | 800×600; 1,440,015 bytes each; SHA-256 identical |

The screenshot digest from both paths was:

`CEAE9BDF0CAC8C2EE2A2C1D0BD15E993F8F7147B3D54549511D195DB87F7B9DD`

This establishes initial-document rendering parity for the tested fixture; it is not a general web-compatibility or security proof.

### Remaining R2/R3 Work

- Migrate the interactive `--window` path and page input/events through stateful Renderer IPC; until then the CLI rejects `--sandboxed-renderer --window`.
- Mediate JavaScript Fetch/XHR, dynamic resource requests, CSS `url()`/`@import`, response headers/final URLs, and cookie/localStorage APIs.
- Add cross-origin iframe Site Isolation, adversarial parser/JS fuzzing, and independent Windows/Linux review.
- Keep PR #295 and the R2 stack in Draft/HOLD until the full integration candidate and Reviewer C pass their gates.


## M3-R3 Addendum — Stateful Renderer Input

M3-R3 adds IPC protocol v2 and a persistent per-tab `RendererSession`. The confined Worker now retains its Document across input messages and supports key down/up, IME preedit/commit, focus/caret placement, and vertical scroll. Input messages remain bounded and tab-scoped; the Broker continues to mediate subresource requests and enforce the existing security context.

The first end-to-end input test exposed that hit-testing and caret placement did not activate the target control. The Worker now calls `Document::focus_path` before placing the caret. A second failure showed that the previous fallback order loaded symbol/emoji fonts before CJK fonts and could exceed the existing 256 MiB Worker cap. Script-aware fallback prioritization fixes CJK/IME rendering without raising the cap or changing the 15-second CPU limit.

See [m3-r3-stateful-renderer-input.md](m3-r3-stateful-renderer-input.md) for implementation details, validation evidence, and explicit non-claims. Untrusted-Web HOLD and Production HOLD remain active.


## M3-R4 Addendum — Sandboxed Interactive Window

M3-R4 connects the existing window chrome to the persistent per-tab confined Renderer and advances the versioned IPC protocol to v3. The Broker's renderer-only Browser facade retains top-level response bytes and navigation state but does not parse page markup into its shadow Document. The window loop sends keyboard, IME preedit, scroll, and click events through Renderer IPC; the Worker owns page input and DOM mutation. Anchor activation returns a bounded navigation request to the Broker, which performs the actual top-level fetch under the existing navigation policy.

See [m3-r4-sandboxed-window.md](m3-r4-sandboxed-window.md) for implementation evidence and explicit limitations. M3-R7 subsequently adds a primary-mouse pointer bridge; pointer capture, touch/pen, full document selection, page timers/rAF, and cross-origin iframe Site Isolation remain unimplemented. Untrusted-Web HOLD and Production HOLD remain active.


## M3-R5 Addendum — Broker-Mediated Form Submission

M3-R5 advances the Renderer IPC protocol to v4 and adds a bounded `FormSubmission` response. The confined Worker owns form DOM, successful-control calculation, interactive validation and submit-event dispatch. The Broker validates the responding tab and user-input turn, parses the action URL, and executes GET/POST through the existing Browser navigation/network stack. GET query serialization and POST URL-encoded body construction remain Broker-side.

The initial increment supports submit-button click, implicit Enter, Enter/Space on submit controls, and programmatic `form.submit()` during user input. Implicit Enter follows the default-button rule (a disabled default button suppresses submission) and, without a default button, suppresses submission when multiple blocking input fields exist. CAT-11 adversarial coverage rejects forged FormSubmission responses after non-gesture input and cross-tab identity spoofing, terminating the offending Worker. See [m3-r5-form-submission.md](m3-r5-form-submission.md) for tests and limitations. Multipart/file uploads, form target contexts, complete form policy enforcement, full pointer-event fidelity, general document selection, `contenteditable`, and cross-origin iframe Site Isolation remain out of scope. Untrusted-Web HOLD and Production HOLD remain active.

M3-R6 advances the Renderer IPC protocol to v6 and adds a Broker-mediated clipboard request/response. Each clipboard-capable input dispatch receives a fresh 128-bit token from the OS CSPRNG; the Renderer must echo it, and the Broker validates token, operation, tab identity, event modifiers and one-request-per-input before touching the OS clipboard. Stale, prequeued and late requests cannot reuse a later gesture; missing entropy fails closed. Clipboard text is bounded to 256 KiB. Cut mutates the DOM only after the Broker confirms the clipboard write succeeded. Password selections are never copied or cut. This increment supports selections in focused `input` and `textarea` controls only; general document text selection, `contenteditable`, the Async Clipboard API and clipboard event objects remain out of scope. M3-R7 subsequently adds primary-mouse input and text-control drag selection, but does not extend selection to general document text or contenteditable.

## M3-R7 Addendum ? Confined Renderer Pointer Events

M3-R7 advances the versioned Renderer IPC protocol to v7 and adds bounded pointer move/down/up/leave messages. The window forwards primary-mouse input through the Broker's tab-scoped queue; the Worker owns hit testing, :hover / :active state, Pointer Event and compatibility mouse-event dispatch, click-on-release activation, and focused text-control drag selection. Event objects carry viewport coordinates, button state, and mouse pointer identity.

The Broker authorizes top-level navigation and form submission only on primary PointerUp, not PointerDown. CAT-11 now verifies that a compromised Worker cannot forge a form submission on pointer-down. See [m3-r7-pointer-events.md](m3-r7-pointer-events.md) for the implementation contract, test evidence, and explicit limitations. Pointer capture, touch/pen, full ancestor enter/leave semantics, general document selection, and contenteditable remain unsupported. Untrusted-Web HOLD and Production HOLD remain active.

## M4-R1 Addendum — Broker-Mediated JavaScript fetch()

M4-R1 advances the Renderer IPC protocol to v10 and adds asynchronous `FetchRequest` / `FetchAbort` messages from the Worker and `FetchResponse` / `FetchError` answers from the Broker, bound to a per-Worker document epoch and to the committed Broker document generation. The Renderer still has no network: each request is executed by the tab's Broker-owned shadow Document fetch pipeline and session network (committed origin, CORS and preflight cache, credentials and cookies, HSTS, redirect modes, SRI, C3 admission), with the Broker's existing COEP/CORP, `credentialless` and Integrity-Policy checks and Reporting API delivery attached. Answers are already filtered (opaque responses carry no internal state) and are delivered as non-gesture tasks. See [m4-r1-broker-fetch.md](m4-r1-broker-fetch.md) for the protocol, lifecycle rules, tests and limitations. Untrusted-Web HOLD and Production HOLD remain active.

## M4-R2 Addendum — Broker-Mediated Web Storage

M4-R2 advances the Renderer IPC protocol to v11 and routes `window.localStorage` and `window.sessionStorage` inside the confined Renderer synchronously to the Broker via `StorageRequest` / `StorageResponse`. The Renderer never supplies an origin or partition key; the Broker derives `(scheme, host, port)` for `localStorage` and `(tab_id, scheme, host, port)` for `sessionStorage` from its authoritative `TabSecurityContext`, failing closed with sanitized `SecurityError` for opaque/disallowed origins (`data:`, `about:blank`, `file:`, `demo:`, `blob:`, `storage_opaque`, and `COEP: credentialless`) and stale document generations. Per-origin byte/UTF-16, key-count, item-size, and bucket-count quotas (default `5 MiB` per bucket) are enforced Broker-side with atomic overwrite failure semantics. `sessionStorage` is wiped when a tab closes; hostile Worker storage IPC terminates the Worker cleanly. See [m4-r2-broker-storage.md](m4-r2-broker-storage.md) for details, validation, and limitations. Untrusted-Web HOLD and Production HOLD remain active.
