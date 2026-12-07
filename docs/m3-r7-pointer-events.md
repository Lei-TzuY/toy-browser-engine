# M3-R7 ? Confined Renderer Pointer Events

**Branch:** m3/r7-pointer-events-20261207
**Base:** M3-R6 Broker-mediated clipboard (m3/r6-clipboard-mediation-20261207)
**Status:** Local implementation and complete post-change Rust validation pass; hosted GUI CI pending.

## Objective

Replace the sandboxed window's click-only bridge with a bounded, Broker-authenticated primary-mouse pointer stream. Keep page DOM, event dispatch, hit testing, hover/active state, and text-control selection inside the confined Renderer.

## Implemented

- Advance the versioned TBIP Renderer IPC protocol from v6 to v7.
- Add bounded PointerMove, PointerDown, PointerUp, and PointerLeave input messages. Coordinates are signed page-viewport pixels; button identifiers are left=0, middle=1, right=2; movement uses the DOM buttons bit mask.
- Route the visible window's pointer movement, primary-button down/up, and page-viewport leave through the Broker's existing per-tab Renderer input queue.
- Keep pointer hover/active state in the Worker-owned RendererSession; use it during hit testing and paint so :hover and :active are rendered by the confined Worker.
- Dispatch Pointer Events and compatibility mouse events within the Worker: pointerover, pointerenter, pointermove, pointerdown, pointerup, pointerout, pointerleave, and the corresponding mouse events, followed by click only for a primary-button press/release on the same target without a drag.
- Populate event objects with clientX, clientY, button, buttons, shiftKey, and pointer identity/type fields for pointer events.
- A cancelled pointerdown suppresses compatibility mousedown and the focus default action.
- Preserve text drag selection in focused text-entry controls using the existing caret/selection path.
- Tighten Broker authority: top-level navigation and form submission are accepted only after a primary PointerUp (or the existing explicit click/key paths), never from PointerDown.
- Extend CAT-11 adversarial coverage: a compromised Worker that emits FormSubmission in response to PointerDown is rejected and terminated.

## Validation evidence

- Confined Worker pointer tests selected by the pointer_ filter: **7/7 PASS** ? hover/active paint, click-on-release, release-target mismatch, input drag selection, pointer/mouse event order and coordinates, and link/form activation.
- Cancelled pointerdown regression: **PASS** in the complete 997-test library suite ? compatibility mousedown and focus are suppressed.
- CAT-11 adversarial suite: **13/13 PASS**, including pointer-down submission forgery ? Broker rejects opcode 0x0017 and terminates the Worker.
- Full post-R7 cargo test --locked: **PASS** ? 997 library tests, 105 browser-binary tests, all integration targets, and doc tests; zero failures.
- cargo check --locked --all-targets: **PASS**.
- cargo build --locked --bins: **PASS**.
- Python syntax compilation, workflow YAML parse, rustfmt check, and git diff --check: **PASS**.
- The first hosted Windows GUI pointer attempt exposed a test-oracle mismatch: the native window caption is Broker-owned chrome metadata and does not mirror the Worker-owned document.title. The sandboxed pointer test now validates a visible DOM status marker and actual screenshot pixels instead of reading the native caption.
- The first revised hosted run passed the existing Windows GUI suite (**24/24**) and synthetic clipboard smoke, then exposed a pixel-probe issue: the target sample intersected antialiased button-label glyphs. The probe now samples the blank right side of the target; no browser input logic was changed for this test-only correction.
- The final hosted Windows GUI pointer smoke rerun is pending.
- Existing Untrusted-Web HOLD and Production HOLD remain active.

## Explicit limitations / non-claims

- This is a primary mouse input increment, not complete Pointer Events conformance.
- setPointerCapture / releasePointerCapture, gotpointercapture / lostpointercapture, pointercancel, touch and pen input, right/middle-button window routing, context menus, and multi-click/double-click semantics are not implemented.
- Drag selection is limited to focused input / textarea controls. General document text selection and contenteditable remain unsupported.
- Pointer enter/leave transitions currently target the old/new hit-tested element; full ancestor-boundary transition semantics are not claimed.
- The new hosted Windows test uses a trusted local fixture and actual Win32 input against an owned sandboxed window. It is not a Microsoft IME test and does not establish arbitrary-untrusted-web or production readiness.
