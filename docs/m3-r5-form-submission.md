# M3-R5 — Broker-Mediated Form Submission

**Branch:** `m3/r5-form-submission-20261207`
**Base:** R4 sandboxed interactive window (`bc3d5a84af60a91dfd1e65877c7e46787e46cd3a`)
**Status:** Local Windows validation PASS — 1,970 tests; GitHub CI and independent security review pending.

## Objective

Allow pages rendered in the confined Worker to submit HTML forms without moving page DOM ownership or network authority out of the Broker.

## Implemented

- Bump the versioned Renderer IPC wire protocol from v3 to v4.
- Add a bounded `FormSubmission` response message carrying tab identity, GET/POST method, action URL, and successful-control name/value pairs.
- Enforce URL, entry-count, per-field and aggregate payload limits during IPC encoding and decoding.
- Broker accepts a form-submission response only as the result of a user-input IPC event (`ClickAt` or `KeyDown`) and only for the expected tab.
- Worker handles submit-button clicks, implicit Enter in a text field, Enter/Space on a submit control, and programmatic `form.submit()` triggered during a user click/key event.
- Preserve interactive constraint validation, `invalid` events, first-invalid focus, `submit` event cancellation, submitter name/value and submitter-level `formnovalidate`.
- Broker re-parses the action URL and executes the prepared submission through the existing Browser navigation/network stack.
- GET query serialization and POST `application/x-www-form-urlencoded` body generation remain Broker-side.
- Successful navigation invalidates the old Renderer frame and loads the committed response into the confined Worker.

## Targeted evidence — Windows 11 / RTX 5090

Six tests in `tests/m3_r5_form_submission.rs` cover:

1. GET form submission, successful-control serialization, submitter value and Broker document commit.
2. Enter in a text field with implicit submitter selection.
3. Invalid required control blocks submission and focuses the first invalid control.
4. POST method and exact URL-encoded body/content-type are dispatched through the Broker.
5. Programmatic `form.submit()` inside a click handler follows the Broker submission path.
6. Enter on a submit button applies validation and includes submitter data.

IPC unit coverage verifies v4 FormSubmission round-trip and oversized field rejection.

## Full local validation — Windows 11 / RTX 5090

- `cargo test --locked`: **PASS — 1,970 passed, 0 failed, 0 ignored** across 204 test-result blocks.
- `cargo check --locked --all-targets`: PASS.
- `cargo build --locked --bins`: PASS.
- Targeted rustfmt check on changed core/test files: PASS.
- `git diff --check`: PASS.

GitHub Actions and independent security review remain pending.

## Explicit limitations / non-claims

- Only GET and POST with `application/x-www-form-urlencoded` are supported by this increment.
- `multipart/form-data`, file uploads, `text/plain` encoding, and image-submit coordinate pairs are not implemented.
- Form target browsing contexts and `target=_blank` are not implemented.
- Form-specific `referrerpolicy` and full CSP `form-action` enforcement have not been established by this increment; do not claim standards-complete policy coverage.
- Programmatic submission is routed only when observed during an accepted user-input IPC turn; a general Worker task/timer event loop remains out of scope.
- This increment does not deliver full pointer down/up/move events, clipboard mediation, drag selection, or cross-origin iframe Site Isolation.

Untrusted-Web HOLD and Production HOLD remain active. Keep PR #299 Draft; do not merge until independent security review and cross-platform CI pass.
