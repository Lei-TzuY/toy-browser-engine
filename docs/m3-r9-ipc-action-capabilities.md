# M3-R9 — One-shot Renderer Action Capabilities

**Base:** `m3/r8-worker-event-loop-20261208` at `6c4d04393a471c4535bd11833d7cecb1c07a9731`
**Issue:** #303
**Wire protocol:** TBIP v9
**Status:** implementation candidate; 5/5 hosted checks pass; independent security review pending

## Security contract

The Broker mints a fresh 128-bit CSPRNG token for each input dispatch that may authorize a privileged action. The token is sent only to the confined Worker with that dispatch. The Worker must echo the exact token in a `NavigationRequest` or `FormSubmission`; the Broker accepts the message only when all of these match:

- the current input event is an authorized activation;
- the response tab equals both the dispatch tab and the committed security-context tab;
- the response token equals the token minted for this exact dispatch.

A missing token, wrong token, wrong tab, stale response, or duplicate response is a protocol violation and terminates the Worker through the existing fail-closed path. A stale response already queued after a prior `RenderResult` cannot borrow the next dispatch's token: its serialized frame already contains token A before the Broker sends token B, and the Broker compares the received token against B.

The existing Clipboard token remains separate at the message level and keeps its exact operation check. The same per-dispatch capability field is shared in `DispatchInput`; Clipboard requests still require the allowed Ctrl+C/X/V operation and matching clipboard token.

## Threat-model boundary

The per-dispatch token is a freshness/correlation nonce, not a secret from the Worker after it receives the dispatch. It rejects action frames that were already queued under a previous dispatch and duplicate replays. It does **not** stop a fully compromised Worker from observing the current token and deliberately forging a response during the current authorized input event. Current-dispatch authorization still depends on the Broker's trusted input-class, tab, and committed-context checks. Independent review must confirm that this is the intended threat model; a stronger active-process-compromise threat model would require additional Broker-side semantic validation or moving more action authority out of the Renderer.

## User-activation policy

- Navigation: `ClickAt` or primary-button `PointerUp`.
- Form submission: `ClickAt`, primary-button `PointerUp`, or unmodified Enter/Space submit activation keys (`KeyboardEvent.key` is `" "` for Space).
- Other KeyDown events do not receive a form-action capability.
- Tick, render, focus, pointer-down, scroll, IME and unrelated events receive no privileged action capability.
- A submission triggered as a side effect of clipboard paste is consumed in the Worker and is not forwarded as a user-activated Broker action.

## Adversarial acceptance

Category 14 adds probes for:

1. same-tab NavigationRequest prequeued after RenderResult with the prior dispatch's genuinely issued token, then rejected on the next dispatch;
2. same-tab FormSubmission prequeued after RenderResult with the prior dispatch's genuinely issued token, then rejected on the next dispatch;
3. initial-render stale NavigationRequest / FormSubmission controls with invalid tokens;
4. wrong per-dispatch token for both NavigationRequest and FormSubmission;
5. wrong-tab NavigationRequest plus the existing wrong-tab FormSubmission control;
6. valid current-dispatch positive controls for both action types;
7. duplicate NavigationRequest and FormSubmission responses replayed on a subsequent dispatch;
8. arbitrary non-submit KeyDown rejection for form submission and navigation.

Existing Category 11 wrong-tab / non-gesture controls and Category 12 clipboard token controls remain in place. Existing Worker unit tests and M3 form-submission tests remain required.

## Release gates

- Full locked Rust test suite and all-target build.
- TBIP v9 encode/decode round-trip tests for both action messages.
- Category 11–14 adversarial tests pass on supported OS runners.
- Rust formatting check passes for the six Rust files changed by R9.
- Clippy `--all-targets` baseline scan completes successfully; repository-wide legacy warnings are reported but are not globally gated.
- Independent security review explicitly inspects queue ordering, action-token binding, duplicate handling, clipboard non-regression, and Enter/Space policy.
- PR remains Draft until independent review and all required CI evidence are complete.
