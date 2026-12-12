//! Stateful Reporting API coordination across endpoint resolution and delivery.
//!
//! `ReportingEndpointState` owns the response-committed endpoint mapping and the
//! `410 Gone` removals learned from prior deliveries. `ReportingDeliveryRuntime`
//! owns transport scheduling and retry timing. This layer deliberately composes
//! those responsibilities so callers cannot accidentally observe a
//! `RemoveEndpoint` disposition and then forget to apply it before resolving the
//! next report.

use std::fmt;
use std::rc::Rc;

use crate::eventloop::Clock;
use crate::integrity_policy_reporting::IntegrityViolationReport;
use crate::net::{FetchCompletion, FetchError, FetchId, NetworkBackend};
use crate::reporting_delivery::{batch_resolved_integrity_reports, ReportingDeliveryBatch};
use crate::reporting_endpoint_state::ReportingEndpointState;
use crate::reporting_endpoints::{canonicalize_reporting_url, ReportingEndpoints};
use crate::reporting_retry::ReportingRetryPolicy;
use crate::reporting_runtime::{ReportingDeliveryRuntime, ReportingRuntimeCompletion};
use crate::reporting_scheduler::ReportingDeliveryOutcome;

/// Bound the pre-dispatch report queue so a hostile page cannot grow it
/// without limit by triggering policy violations faster than transport drains.
pub const MAX_PENDING_POLICY_REPORTS: usize = 256;

#[derive(Debug, Clone)]
struct PendingPolicyReport {
    report: IntegrityViolationReport,
    enqueued_at_ms: Option<u64>,
}

/// End-to-end Reporting API state for one committed endpoint mapping.
///
/// The coordinator keeps endpoint-removal state synchronized with terminal
/// delivery outcomes while leaving the browser event loop in charge of when
/// network completions are polled and when ready retries are dispatched.
pub struct ReportingCoordinator {
    endpoints: ReportingEndpointState,
    runtime: ReportingDeliveryRuntime,
    pending_reports: Vec<PendingPolicyReport>,
    clock: Option<Rc<dyn Clock>>,
    dropped_exhausted_reports: usize,
}

impl fmt::Debug for ReportingCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReportingCoordinator")
            .field("endpoints", &self.endpoints)
            .field("runtime", &self.runtime)
            .field("pending_reports", &self.pending_reports)
            .field("has_clock", &self.clock.is_some())
            .field("dropped_exhausted_reports", &self.dropped_exhausted_reports)
            .finish()
    }
}

impl ReportingCoordinator {
    pub fn new(endpoints: ReportingEndpoints, retry_policy: ReportingRetryPolicy) -> Self {
        Self::with_id_base(
            endpoints,
            retry_policy,
            crate::reporting_scheduler::REPORTING_FETCH_ID_BASE,
        )
    }

    /// Create a coordinator with a caller-reserved Reporting API id namespace.
    ///
    /// A Browser session allocates one namespace per committed document so
    /// previous-document deliveries and retries can safely outlive navigation.
    pub fn with_id_base(
        endpoints: ReportingEndpoints,
        retry_policy: ReportingRetryPolicy,
        id_base: FetchId,
    ) -> Self {
        Self {
            endpoints: ReportingEndpointState::new(endpoints),
            runtime: ReportingDeliveryRuntime::with_id_base(retry_policy, id_base),
            pending_reports: Vec::new(),
            clock: None,
            dropped_exhausted_reports: 0,
        }
    }

    pub fn with_clock(mut self, clock: Rc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    pub fn with_in_flight_limit(mut self, limit: usize) -> Self {
        self.runtime = self.runtime.with_in_flight_limit(limit);
        self
    }

    /// The live response-committed endpoint state, including URLs removed by a
    /// prior `410 Gone` delivery.
    pub fn endpoint_state(&self) -> &ReportingEndpointState {
        &self.endpoints
    }

    /// Replace the mapping after a new response commits Reporting-Endpoints.
    ///
    /// Removal state belongs to the mapping that learned it, so committing a
    /// fresh mapping intentionally clears prior removals. Replacement is only
    /// accepted while the delivery runtime is idle: otherwise an older
    /// in-flight or retrying request could complete with `410 Gone` after the
    /// replacement and incorrectly remove a URL from the new mapping.
    ///
    /// Returns `true` when the mapping was replaced and `false` while delivery
    /// work from the current mapping is still live.
    pub fn replace_endpoints(&mut self, endpoints: ReportingEndpoints) -> bool {
        if !self.is_idle() {
            return false;
        }
        self.endpoints = ReportingEndpointState::new(endpoints);
        true
    }

    /// Resolve reports through the current endpoint state and group them into
    /// concrete delivery batches. Removed endpoints are excluded before any
    /// network work is created.
    pub fn resolve_and_batch(
        &self,
        reports: &[IntegrityViolationReport],
    ) -> Vec<ReportingDeliveryBatch> {
        let resolved = self.endpoints.resolve(reports);
        batch_resolved_integrity_reports(&resolved)
    }

    /// Append policy reports to the current document's pending batch.
    ///
    /// Resolution and dispatch are deferred until the Browser pumps reporting,
    /// allowing COEP and Integrity-Policy decisions from the same task to be
    /// coalesced by their concrete Reporting-Endpoints URL.
    pub fn enqueue_reports(
        &mut self,
        reports: impl IntoIterator<Item = IntegrityViolationReport>,
    ) -> usize {
        let enqueued_at_ms = self
            .clock
            .as_ref()
            .map(|clock| clock.now_ms().max(0.0) as u64);
        self.enqueue_reports_with_timestamp(reports, enqueued_at_ms)
    }

    /// Append policy reports with an explicit enqueue timestamp in milliseconds
    /// for initial Reporting API `age` calculation.
    pub fn enqueue_reports_at(
        &mut self,
        reports: impl IntoIterator<Item = IntegrityViolationReport>,
        enqueued_at_ms: u64,
    ) -> usize {
        self.enqueue_reports_with_timestamp(reports, Some(enqueued_at_ms))
    }

    fn enqueue_reports_with_timestamp(
        &mut self,
        reports: impl IntoIterator<Item = IntegrityViolationReport>,
        enqueued_at_ms: Option<u64>,
    ) -> usize {
        let mut accepted = 0;
        for report in reports {
            if self.pending_reports.len() >= MAX_PENDING_POLICY_REPORTS {
                break;
            }
            self.pending_reports.push(PendingPolicyReport {
                report,
                enqueued_at_ms,
            });
            accepted += 1;
        }
        accepted
    }

    pub fn has_pending_reports(&self) -> bool {
        !self.pending_reports.is_empty()
    }

    /// Resolve and queue all pending reports using `now_ms` to compute each
    /// batch's initial Reporting API `age` from when its reports were queued.
    pub fn flush_pending_reports_at(&mut self, now_ms: u64, user_agent: &str) -> usize {
        self.flush_pending_reports_impl(Some(now_ms), 0, user_agent)
    }

    /// Resolve and queue all pending reports. Reports rejected by a temporary
    /// scheduler-capacity limit are retained for the next Browser pump.
    pub fn flush_pending_reports(&mut self, age_ms: u64, user_agent: &str) -> usize {
        let clock_now = self
            .clock
            .as_ref()
            .map(|clock| clock.now_ms().max(0.0) as u64);
        self.flush_pending_reports_impl(clock_now, age_ms, user_agent)
    }

    fn flush_pending_reports_impl(
        &mut self,
        now_ms: Option<u64>,
        fallback_age_ms: u64,
        user_agent: &str,
    ) -> usize {
        let pending = std::mem::take(&mut self.pending_reports);
        if pending.is_empty() {
            return 0;
        }

        let mut grouped: Vec<(ReportingDeliveryBatch, Vec<PendingPolicyReport>)> = Vec::new();
        for item in pending {
            let resolved = self.endpoints.resolve(std::slice::from_ref(&item.report));
            for entry in resolved {
                let canonical_url = canonicalize_reporting_url(&entry.endpoint_url);
                if let Some((batch, items)) = grouped
                    .iter_mut()
                    .find(|(batch, _)| batch.endpoint_url == canonical_url)
                {
                    batch.reports.push(entry);
                    items.push(item.clone());
                } else {
                    grouped.push((
                        ReportingDeliveryBatch {
                            endpoint_url: canonical_url,
                            reports: vec![entry],
                        },
                        vec![item.clone()],
                    ));
                }
            }
        }

        let mut queued = 0;
        let mut retry_later = Vec::new();
        for (batch, original_items) in grouped {
            let earliest_enqueued = original_items
                .iter()
                .filter_map(|item| item.enqueued_at_ms)
                .min();
            let batch_age_ms = match (now_ms, earliest_enqueued) {
                (Some(now), Some(enqueued)) => now.saturating_sub(enqueued).max(fallback_age_ms),
                _ => fallback_age_ms,
            };
            match self.queue_initial_batch(batch, batch_age_ms, user_agent) {
                Ok(_) => queued += 1,
                Err(FetchError::TooManyRequests)
                    if self.in_flight_len() > 0 && !self.runtime.is_namespace_exhausted() =>
                {
                    retry_later.extend(original_items);
                }
                Err(FetchError::TooManyRequests) if self.runtime.is_namespace_exhausted() => {
                    self.dropped_exhausted_reports = self
                        .dropped_exhausted_reports
                        .saturating_add(original_items.len());
                }
                Err(_) => {}
            }
        }
        self.pending_reports.extend(retry_later);
        queued
    }

    /// Queue one already-resolved delivery batch as attempt 1.
    ///
    /// The batch must still belong to the current endpoint mapping. This rejects
    /// batches retained across a mapping replacement as well as batches whose
    /// endpoint name/URL pair was never committed by the current response. The
    /// embedded report must also name the same endpoint that resolution used;
    /// callers cannot forge a pre-resolved wrapper around a report that names a
    /// different destination. A concrete URL removed by an earlier `410 Gone`
    /// is rejected independently.
    pub fn queue_initial_batch(
        &mut self,
        batch: ReportingDeliveryBatch,
        age_ms: u64,
        user_agent: &str,
    ) -> Result<FetchId, FetchError> {
        if !self.batch_belongs_to_current_mapping(&batch) {
            return Err(FetchError::BadRequest(format!(
                "Reporting batch for {} does not belong to the current endpoint mapping",
                batch.endpoint_url
            )));
        }
        if self.endpoints.is_removed(&batch.endpoint_url) {
            return Err(FetchError::BadRequest(format!(
                "Reporting endpoint {} was removed by a prior 410 response",
                batch.endpoint_url
            )));
        }
        self.runtime.queue_initial(batch, age_ms, user_agent)
    }

    pub fn queue_ready_retries(
        &mut self,
        now_ms: u64,
        age_ms: u64,
        user_agent: &str,
    ) -> Vec<(FetchId, u32)> {
        self.runtime.queue_ready_retries(now_ms, age_ms, user_agent)
    }

    pub fn dispatch(&mut self, network: &dyn NetworkBackend) -> usize {
        self.runtime.dispatch(network)
    }

    pub fn in_flight_len(&self) -> usize {
        self.runtime.in_flight_len()
    }

    pub fn retry_len(&self) -> usize {
        self.runtime.retry_len()
    }

    pub fn next_retry_at_ms(&self) -> Option<u64> {
        self.runtime.next_retry_at_ms()
    }

    pub fn is_idle(&self) -> bool {
        self.pending_reports.is_empty() && self.runtime.is_idle()
    }

    pub fn is_namespace_exhausted(&self) -> bool {
        self.runtime.is_namespace_exhausted()
    }

    pub fn dropped_namespace_exhausted_report_count(&self) -> usize {
        self.dropped_exhausted_reports
            .saturating_add(self.runtime.dropped_namespace_exhausted_report_count())
    }

    /// Discard all pending, in-flight, and delayed-retry reports for a document
    /// that is evicted by the Browser's session-wide retention limit.
    pub fn discard_all(&mut self, network: &dyn NetworkBackend) -> usize {
        let pending_reports = self.pending_reports.len();
        self.pending_reports.clear();
        pending_reports.saturating_add(self.runtime.discard_all(network))
    }

    /// Route completions through the delivery runtime and immediately apply any
    /// terminal endpoint-removal dispositions before returning to the caller.
    ///
    /// The third tuple element is the number of concrete endpoint URLs newly
    /// removed by this completion batch. Non-reporting completions are returned
    /// untouched in the second tuple element.
    pub fn process_completions(
        &mut self,
        completions: Vec<FetchCompletion>,
        now_ms: u64,
    ) -> (Vec<ReportingRuntimeCompletion>, Vec<FetchCompletion>, usize) {
        let (completed, unhandled) = self.runtime.process_completions(completions, now_ms);
        let removed = self.apply_endpoint_outcomes(&completed);
        (completed, unhandled, removed)
    }

    /// Deterministic wall-clock variant of [`Self::process_completions`].
    pub fn process_completions_at(
        &mut self,
        completions: Vec<FetchCompletion>,
        now_ms: u64,
        now_unix_ms: u64,
    ) -> (Vec<ReportingRuntimeCompletion>, Vec<FetchCompletion>, usize) {
        let (completed, unhandled) =
            self.runtime
                .process_completions_at(completions, now_ms, now_unix_ms);
        let removed = self.apply_endpoint_outcomes(&completed);
        (completed, unhandled, removed)
    }

    fn batch_belongs_to_current_mapping(&self, batch: &ReportingDeliveryBatch) -> bool {
        let canonical_batch_url = canonicalize_reporting_url(&batch.endpoint_url);
        !batch.reports.is_empty()
            && batch.reports.iter().all(|resolved| {
                canonicalize_reporting_url(&resolved.endpoint_url) == canonical_batch_url
                    && resolved.report.endpoint == resolved.endpoint_name
                    && self
                        .endpoints
                        .endpoints()
                        .get(&resolved.endpoint_name)
                        .map(canonicalize_reporting_url)
                        == Some(canonical_batch_url.clone())
            })
    }

    fn apply_endpoint_outcomes(&mut self, completed: &[ReportingRuntimeCompletion]) -> usize {
        let outcomes = completed
            .iter()
            .map(|completion| completion.outcome.clone())
            .collect::<Vec<_>>();
        let removed = self.endpoints.apply_delivery_outcomes(&outcomes);

        // A 410 applies to the endpoint, not just the request that observed it.
        // The runtime may already hold an older delayed retry for that URL, or a
        // request that was in flight when the 410 arrived may fail later and
        // momentarily create a fresh retry. After applying removal outcomes,
        // prune retries for every completed batch whose endpoint is now removed.
        for endpoint_url in completed.iter().filter_map(|completion| {
            let endpoint_url = match &completion.outcome {
                ReportingDeliveryOutcome::Delivered { batch, .. }
                | ReportingDeliveryOutcome::Retryable { batch, .. }
                | ReportingDeliveryOutcome::PermanentFailure { batch, .. } => &batch.endpoint_url,
            };
            self.endpoints
                .is_removed(endpoint_url)
                .then_some(endpoint_url)
        }) {
            self.runtime.discard_retries_for_endpoint(endpoint_url);
        }

        removed
    }
}
