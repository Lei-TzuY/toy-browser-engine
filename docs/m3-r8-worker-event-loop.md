# M3-R8 ? Confined Renderer Event-Loop Scheduling

**Branch:** m3/r8-worker-event-loop-20261208
**Base:** M3-R7 primary-mouse pointer events (PR #301, Draft)
**Status:** Local validation PASS; hosted CI 4/4 PASS; independent security review pending
**Scope:** Interactive sandboxed window path only

## Problem

The confined Worker already uses the shared Document runtime, which implements timers, intervals, animation-frame callbacks, microtasks and a next-wakeup calculation. The interactive Broker window loop currently sends no message while a page is idle; it only dispatches input and viewport repaint events. The Worker therefore cannot advance its own event loop while the user does nothing. The default in-process Browser path does not have this limitation.

## Goal

Drive the confined Worker's existing Document event loop from the trusted Broker without busy-polling idle pages or granting timer callbacks user-activation capabilities.

## Design

1. Add a Broker-to-Worker Tick input event and advance the versioned TBIP protocol from v7 to v8.
2. Give each RendererSession a monotonic time origin. Before each input task and on Tick, call Document::run_event_loop with elapsed session time. This runs due network completions, due timers, animation-frame callbacks and microtask checkpoints in the existing Document-defined order.
3. Return a bounded next-wakeup hint with each render result. The Worker derives it from Document::next_wakeup_ms; the Broker validates and caps it before scheduling.
4. Schedule a Tick only for the active sandboxed tab when its next-wakeup deadline arrives. A pending animation frame or active CSS transition requests the next frame; an idle page requests no further Tick. Inactive tabs receive no Tick in this increment; browser-standard background timer semantics are not claimed.
5. Tick is not a trusted user gesture. The Broker must reject navigation, form submission and clipboard requests returned in response to Tick. Timer-triggered form submission is consumed inside the Worker and is not forwarded as a user-initiated action.
6. The confined Document remains offline for dynamic JavaScript Fetch/XHR in this increment. Static subresource loading remains on the existing Broker-mediated path.

## Implementation status (2026-12-08)

- [x] IPC v8 Tick event and bounded wakeup hint.
- [x] Worker monotonic clock, pre-input event-loop turns, Timer/Interval/rAF wakeups with 16 ms frame pacing.
- [x] Broker active-tab deadline scheduler; no scheduled Tick for idle/background tabs.
- [x] Tick user-activation restrictions, including adversarial navigation/form/clipboard responses.
- [x] Deterministic Worker and Broker scheduler unit tests.
- [x] Real confined Worker end-to-end timer paint test.
- [x] Full locked test suite (1007 unit tests plus all integration suites) and all-target build revalidation.
- [x] Hosted Windows GUI interaction and cross-platform CI: GitHub Actions #2010, 4/4 jobs PASS. Windows real-HWND Timer/rAF screenshot smoke and Linux X11 GUI smoke both passed.
- [ ] Independent security review; PR remains Draft and Production HOLD remains active.

## Required validation

- IPC v8 Tick round-trip, malformed-message and wakeup-bound checks.
- Worker tests for setTimeout, setInterval, requestAnimationFrame, timer cancellation, self-rescheduling frames, DOM mutation and next-wakeup transitions.
- Broker adversarial tests proving Tick cannot authorize navigation, form submission or clipboard access.
- Window-loop tests proving idle pages do not receive repeated Tick messages and scheduled pages wake at their deadline.
- Hosted Windows GUI test using a real sandboxed window to observe timer and animation-frame DOM paint.
- Full locked Rust tests, all-target check, binary build, formatting, Python/YAML validation and cross-platform GitHub Actions.

## Explicit non-goals

Dynamic Fetch/XHR mediation, cookie/localStorage bridges, service workers, background-tab timer policy, full HTML event-loop conformance, document selection, contenteditable, pointer capture, touch/pen, cross-origin iframe Site Isolation and real OS IME composition remain outside R8.

## Security and release gates

- Tick never grants user activation.
- Worker scheduling hints are untrusted and bounded by the Broker.
- The Worker cannot open network resources directly; dynamic Fetch remains offline.
- Untrusted-Web HOLD and Production HOLD remain active.
- R7 and R8 PRs remain Draft pending independent security review; no release tag or merge is implied.
