# M3-R4 — Sandboxed Interactive Window Bridge

**Branch:** `m3/r4-sandboxed-window-20261207`
**Base:** M3-R3 stateful Renderer input bridge (`782037db94d68475a319966a6949f7458f97c92a`)
**Status:** Local Windows validation PASS; GitHub Actions 4/4 PASS; independent security review pending.

## Objective

Make `--sandboxed-renderer --window` use the persistent confined Renderer as the sole owner of page DOM and page execution state. The Broker owns tab chrome, URL/history state, top-level navigation, cookies, HSTS, and subresource mediation. It must not parse page HTML into its shadow Document.

## Implemented

- `Browser::open_sandboxed` now preserves renderer-only ownership across synchronous navigation, hyperlink navigation, reload, back/forward, and asynchronous address-bar navigation. It retains response bytes for the Worker while keeping the Broker shadow Document empty.
- The sandboxed window path no longer serializes the Broker shadow DOM every frame. Each tab has a persistent Worker and a cached frame; input IPC refreshes the target tab's frame.
- A monotonic Renderer document generation invalidates cached frames on reload and history navigation even when the URL string stays the same.
- Worker process ownership is tracked separately from loaded document generations, so closing a tab reaps its Worker even after navigation invalidates the current document.
- Keyboard events, IME preedit, scroll wheel/shortcuts, and page clicks are routed through Renderer IPC.
- IPC wire protocol is bumped to v3 so older Workers cannot silently accept the new click and navigation semantics.
- A page click dispatches a DOM `click` event inside the Worker. JavaScript event handlers can mutate the page there.
- Anchor activation returns a bounded `NavigationRequest` IPC message with URL, `rel`, and `referrerpolicy`. The Broker validates tab identity and URL syntax, accepts navigation requests only as responses to explicit click IPC, then performs top-level navigation through its existing navigation/security stack.
- New-tab creation uses `Browser::open_sandboxed`; closed tabs have their Worker shut down.
- Input queues are drained per tab, preserving events captured before a tab switch.
- The CLI now accepts `--sandboxed-renderer --window`. Broker-side DOM inspection/statistics remain rejected in renderer-only mode.

## Validation evidence — Windows 11 / RTX 5090 host

- `cargo test --locked`: PASS — 1,963 passed, 0 failed, 0 ignored across 203 test-result blocks.
- `cargo check --locked --all-targets`: PASS.
- `cargo build --locked --bins`: PASS.
- `m3_r3_stateful_renderer`: PASS — typing, IME preedit/commit, click handler DOM mutation, and link navigation request.
- `m3_r4_sandboxed_browser_session`: PASS — initial load, synchronous navigation, back, forward, reload, and async navigation all retain page source outside the Broker DOM.
- `m3_r2_renderer_pipeline`: PASS.
- IPC round-trip coverage includes click events and navigation requests under protocol v3.
- Targeted rustfmt check for changed core files and R3/R4 tests: PASS. Two legacy fixture files (`m3_adversarial_probe.rs`, `m3_sandbox_adversarial.rs`) have pre-existing unrelated formatting drift; no broad reformat was applied.
- `git diff --check`: PASS.
- Live window smoke: `--sandboxed-renderer --window --quiet --size 320x200` remained running and spawned one `renderer_worker.exe` child process. The smoke process was then terminated cleanly by the test harness.

GitHub Actions run #1990 for head `bc3d5a84af60a91dfd1e65877c7e46787e46cd3a`: **4/4 jobs PASS** — Ubuntu locked tests/Release Build/CLI fixtures; Windows locked tests/Release Build/CLI fixtures; Windows GUI keyboard/pointer and synthetic Unicode clipboard smoke (no IME claim); Linux X11 window, shortcut and trusted-local usability scenarios. Independent security review remains pending.

## Explicit limitations / non-claims

- Form submission and programmatic form submission are rejected with an explicit Worker error; no Broker form-navigation protocol is implemented.
- Clipboard Copy/Cut/Paste mediation is not implemented for sandboxed page controls.
- Pointer down/up/move event fidelity, hover/active CSS state, drag selection, and pointer capture are not implemented; the current pointer bridge dispatches click activation and focus.
- New-window targets (`target=_blank`) are not implemented.
- A complete Worker-owned timer/rAF/fetch-completion event loop is not implemented.
- Real Windows Microsoft IME candidate-window positioning and full IME commit behavior have not been validated on a physical interactive desktop.
- Cross-origin iframe Site Isolation is not delivered.
- No arbitrary-untrusted-web browsing or production-readiness claim is made.

**Untrusted-Web HOLD and Production HOLD remain active.** This increment does not authorize merging M3-R3 or M3-R4.
