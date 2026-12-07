# M3-R6 - Broker-Mediated Clipboard

**Branch:** `m3/r6-clipboard-mediation-20261207`
**Base:** M3-R5 form submission (`m3/r5-form-submission-20261207`)
**Status:** `LOCAL_VALIDATION_PASS`; GitHub CI and independent security review pending.

## Objective

Enable explicit Ctrl+C / Ctrl+X / Ctrl+V for selections in focused text-entry controls in the confined Renderer, without granting the Renderer direct OS clipboard access.

## Design and security boundary

- Advance versioned Renderer IPC from v4 to v6.
- Add `ClipboardRequest` (Renderer to Broker) and `ClipboardResponse` (Broker to Renderer) with operation, tab identity, bounded text and explicit success state.
- Every clipboard-capable input dispatch receives a fresh 128-bit token from the OS CSPRNG. The token is delivered only in that dispatch and must be echoed by the Renderer request and Broker response.
- Broker accepts exactly one clipboard request per input dispatch, only when the token, tab identity and operation match the exact trusted KeyDown event: Ctrl+C, Ctrl+X or Ctrl+V with Shift/Alt absent.
- Missing entropy/provider, stale or prequeued requests, late requests, duplicate requests, mismatched tokens and mismatched operations fail closed; no clipboard capability is issued when the CSPRNG is unavailable.
- A request during initial render, a non-clipboard event, a mismatched operation, a mismatched tab ID, or a duplicate request fails closed and terminates the offending Worker.
- Broker alone calls the OS clipboard provider. Renderer never receives a clipboard handle or direct clipboard API.
- Copy/Cut text is supplied by the focused text control's current selection. Cut deletes only after the Broker confirms a successful clipboard write.
- Paste reads OS clipboard text in the Broker and sends a bounded response only for explicit Ctrl+V. The Worker inserts text through the existing editing path and emits the existing `input` event.
- `keydown.preventDefault()` suppresses the default clipboard operation. Password selections are never copied or cut; paste remains available as an explicit user action.
- Clipboard payloads are limited to 256 KiB UTF-8. Windows `CF_UNICODETEXT` input is size-checked before mapping and checked again after decoding.

## Supported scope and explicit limitations

- Supported: Copy/Cut/Paste in focused `input` text-entry types and `textarea`.
- Not supported: general document text selection, `contenteditable`, clipboard events / `ClipboardEvent.clipboardData`, `navigator.clipboard`, asynchronous permission prompts, rich HTML clipboard formats, and drag selection.
- `Ctrl+Shift+V`, platform-specific Meta shortcuts, and clipboard history integration are not included.
- A selection larger than the IPC cap is left unchanged; it is not partially copied or cut.
- Native Win32 CF_UNICODETEXT integration is enabled on Windows. Non-Windows builds currently use an in-memory clipboard fallback; host OS clipboard adapters for Linux/macOS remain future work.
- Page-level document selection, contenteditable, navigator.clipboard, clipboard event objects and full pointer/drag interactions remain unsupported.
- Untrusted-Web HOLD and Production HOLD remain active.

## Targeted validation

- `cargo test --locked --test m3_r6_clipboard_mediation`: 5/5 PASS (input Copy/Cut/Paste, textarea newline copy, password copy prohibition, failed-write data preservation, and keydown preventDefault).
- `cargo test --locked --test m3_sandbox_adversarial adversarial_12_clipboard_requires_matching_trusted_gesture`: 1/1 PASS (render-time, non-gesture, operation mismatch, cross-tab and stale prequeued requests all rejected fail-closed).
- `cargo test --locked --lib ipc::tests`: 7/7 PASS (v6 clipboard request/response round-trip, shape/size validation, and forged Broker response rejection).
- `cargo test --locked --bin browser_engine clipboard::tests`: 4/4 PASS (Unicode, surrogate handling, and clipboard size cap).
- `cargo test --locked --test m3_sandbox_adversarial`: **13/13 PASS**, including CAT-11 and CAT-12.
- `cargo test --locked --test m3_r5_form_submission`: **9/9 PASS** after the IPC v6 upgrade.
- Full `cargo test --locked`: **PASS** — 989 library unit tests, 105 browser-binary tests, and all integration targets; zero failures.
- `cargo check --locked --all-targets`: **PASS**.
- `cargo build --locked --bins`: **PASS**.
- `git diff --check`: **PASS**.

The build still emits pre-existing warnings in vendored `minifb` and unrelated modules; no warning suppression or unrelated cleanup was added.

Do not merge this increment or its base PR #299 until independent security review and cross-platform CI pass.
