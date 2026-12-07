# M3-R3 — Stateful Renderer Input Bridge

**Branch:** `m3/r3-stateful-renderer-input-20261206`
**Base:** M3-R2 Draft PR #296, commit `3d83b197871f86d3ca0975e2bae67365c6aeb588`
**Status:** Local Windows implementation and full regression suite PASS; Draft PR not yet opened.

## Scope delivered

- IPC protocol advanced to version 2 with bounded `MSG_DISPATCH_INPUT` (`0x0006`).
- Input payloads validate event tags, boolean flags, key length (64 bytes), and text length (64 KiB).
- Renderer Worker now retains one `RendererSession` and its `Document` for the active tab across IPC calls.
- Supported input events: key down/up, IME preedit/commit, focus/caret placement, and vertical scroll.
- Broker dispatch retains the existing tab identity and `BrokerResourceMediator` authority; subresource requests continue to be serviced by the Broker.
- Focus dispatch now explicitly calls `Document::focus_path` before caret placement. Hit-testing alone did not set the active element.
- CJK fallback selection prioritizes likely CJK fonts ahead of symbol/emoji fonts. This avoids loading unnecessary large fallback fonts before Traditional Chinese/IME glyphs and allows CJK composition within the existing 256 MiB / 15 s Worker limits.

## Verified behavior

- A real confined Worker retains the same Document across multiple input IPC calls.
- Typing into a focused input changes the rendered output and fires the page's input listener.
- Bopomofo preedit and Traditional Chinese commit render successfully under the default production confinement configuration.
- The CJK regression passes without increasing the Worker memory or CPU limits.

## Validation

- `cargo test --locked`: PASS (complete unit, binary, and integration suite; see local `target/r3-full-test.log`).
- `cargo check --locked --all-targets`: PASS.
- `cargo test --locked --test m3_r3_stateful_renderer`: PASS.
- `cargo test --locked --test m3_r2_cors_origin_taint`: 2/2 PASS.
- `cargo test --locked --test m3_r2_renderer_pipeline`: 2/2 PASS.
- `cargo test --locked --test m3_sandbox_adversarial`: 11/11 PASS.
- `git diff --check`: PASS.

## Explicit non-claims

This increment does **not** make the visible `--window` browser path fully sandboxed or interactive.

- Default `Browser::open` / `--window` remains in-process.
- `--sandboxed-renderer --window` remains fail-closed.
- Pointer click activation, drag selection, clipboard mediation, page navigation/default-action routing, and a complete worker-owned event loop for timers/fetch completions are not delivered by this increment.
- Same-tab cross-origin iframe Site Isolation is not delivered.
- Arbitrary untrusted-web browsing and production readiness are not claimed.

**Untrusted-Web HOLD and Production HOLD remain active.** M3-R2 PR #296 and this R3 increment remain Draft; no merge or production promotion is authorized.
