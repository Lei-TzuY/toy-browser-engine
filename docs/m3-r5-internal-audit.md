# M3-R5 - Internal Engineering Audit

**Status:** `INTERNAL_AUDIT_COMPLETE / INDEPENDENT_REVIEW_PENDING`
**Branch:** `m3/r5-form-submission-20261207`
**PR:** #299 (Draft; stacked on Draft PR #298)

## Scope

Reviewed the R5 form-submission path across Renderer IPC v4, `TabRendererPool`, the stateful Renderer input loop, and Broker-owned GET/POST navigation. This is an internal engineering audit by the implementation agent; it is **not** an independent Reviewer C verdict or a substitute for external security review.

## Changes made during audit

1. Corrected implicit Enter behavior. The default submit button is the first submit button in tree order, even when disabled. If that default button is disabled, implicit submission is suppressed rather than falling through to a later enabled button.
2. When no default button exists, implicit Enter is permitted only when the form has at most one blocking input field. The count includes date/time and invalid/unknown input types, not just text-like controls.
3. Added three R5 integration regressions for multiple blocking fields, default-button selection, and a disabled default button.
4. Added adversarial CAT-11 coverage. A forged `FormSubmission` after a non-gesture event and a response with a forged cross-tab ID are both rejected as unauthorized IPC; the offending Worker is terminated fail-closed.

## Validation evidence - Windows 11

- Full `cargo test --locked`: PASS; 987 library unit tests and all integration-test binaries, zero failures.
- R5 integration tests: 9/9 PASS.
- Forms unit tests: 34/34 PASS.
- Sandbox adversarial suite: 12/12 PASS, including CAT-11.
- `cargo check --locked --all-targets`: PASS.
- `cargo build --locked --bins`: PASS.
- `git diff --check`: PASS.

## Remaining limits / non-claims

- Only GET and POST `application/x-www-form-urlencoded` are implemented; multipart/file uploads and `text/plain` are not.
- Form target browsing contexts, form-specific `referrerpolicy`, and complete CSP `form-action` enforcement are not established.
- Programmatic `form.submit()` is routed only when observed during an accepted user-input IPC turn; there is no general Worker task/timer event loop in this increment.
- Full pointer-event fidelity, clipboard mediation, and cross-origin iframe Site Isolation remain outside R5.
- `Untrusted-Web HOLD` and `Production HOLD` remain active.

## Disposition

Keep PR #299 Draft and do not merge it or its base PR #298. Obtain a genuinely independent security review and complete the remaining cross-platform CI/review gates before considering merge or production claims.
