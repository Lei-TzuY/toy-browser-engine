# M3-R7 ? Confined Renderer Pointer Events

**Branch:** m3/r7-pointer-events-20261207
**Base:** M3-R6 Broker-mediated clipboard (m3/r6-clipboard-mediation-20261207)
**Status:** Local validation PASS; GitHub Actions #2006 PASS on exact head 44842670840541ad0da9248ea5cae987dff70765; independent security review pending.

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

- Confined Worker pointer tests: **7/7 PASS** ? hover/active paint, click-on-release, release-target mismatch, input drag selection, pointer/mouse event order and coordinates, and link/form activation.
- Cancelled pointerdown regression: **PASS** in the complete library suite ? compatibility mousedown and focus are suppressed.
- CAT-11 adversarial suite: **13/13 PASS**, including pointer-down submission forgery ? Broker rejects opcode 0x0017 and terminates the Worker.
- Full local cargo test --locked: **PASS** ? 997 library tests, 105 browser-binary tests, all integration targets and doc tests; zero failures.
- cargo check --locked --all-targets: **PASS**.
- cargo build --locked --bins: **PASS**.
- Python syntax, workflow YAML parse, rustfmt and git diff --check: **PASS**.
- GitHub Actions run #2006 on the exact R7 head: **SUCCESS** ? native Windows tests/CLI, native Ubuntu tests/CLI, Windows GUI and Linux X11 GUI jobs all completed successfully.
- Windows GUI evidence: **24/24 PASS**, synthetic Unicode clipboard **PASS**, Sandboxed Renderer Win32 pointer smoke **PASS**.
- The pointer receipt confirms the actual Worker DOM event order and fields, with pixel evidence: base (204,51,51), hover (0,0,255), active (0,170,0), final DOM marker (0,170,0). See the [Windows GUI artifact](https://github.com/Lei-TzuY/toy-browser-engine/actions/runs/47882847734/artifacts/16087634414).
- Linux X11 evidence: **24 PASS, U11 PARTIAL, U24 BLOCKED**. Shortcut routing: 11 scenarios / **62 trials / 0 failures**. U11's screenshot shows missing CJK glyph boxes because the runner has DejaVu but no CJK fallback font; the documented Linux font prerequisite remains. U24 is not an actual OS IME test and remains blocked because no composition adapter is present. See the [Linux X11 artifact](https://github.com/Lei-TzuY/toy-browser-engine/actions/runs/47882847734/artifacts/16088512186).
- The Windows GUI result is not an IME result: the hosted runner reports native_ime_composition=false; actual Windows Bopomofo composition remains untested.
- Existing Untrusted-Web HOLD and Production HOLD remain active. PR #301 remains Draft pending independent security review.

## Explicit limitations / non-claims

- This is a primary mouse input increment, not complete Pointer Events conformance.
- setPointerCapture / releasePointerCapture, gotpointercapture / lostpointercapture, pointercancel, touch and pen input, right/middle-button window routing, context menus, and multi-click/double-click semantics are not implemented.
- Drag selection is limited to focused input / textarea controls. General document text selection and contenteditable remain unsupported.
- Pointer enter/leave transitions currently target the old/new hit-tested element; full ancestor-boundary transition semantics are not claimed.
- The new hosted Windows test uses a trusted local fixture and actual Win32 input against an owned sandboxed window. It is not a Microsoft IME test and does not establish arbitrary-untrusted-web or production readiness.
