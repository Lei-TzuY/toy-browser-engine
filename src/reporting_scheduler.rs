//! Browser-owned Reporting API delivery scheduling.
//!
//! Reporting delivery must not share script Fetch bookkeeping: report requests
//! are browser-generated work and may outlive the JavaScript operation that
//! caused them. This module gives reporting traffic its own in-flight id space,
//! dispatch queue, and completion classification while reusing the common
//! `NetworkBackend` transport boundary.

use crate::net::{FetchCompletion, FetchError, FetchId, FetchRequest, NetworkBackend};
use crate::reporting_delivery::ReportingDeliveryBatch;
use crate::reporting_request::{build_reporting_delivery_request, reporting_delivery_succeeded};

/// Keep browser-owned report ids out of the ordinary page Fetch id range.
pub const REPORTING_FETCH_ID_BASE: FetchId = 1 << 63;
/// Reserve 2^32 ids for each committed-document reporting coordinator.
pub const REPORTING_FETCH_ID_NAMESPACE_SIZE: FetchId = 1 << 32;

/// Reporting requests are recognized by their high-bit id namespace.
pub const fn is_reporting_fetch_id(id: FetchId) -> bool {
    id & REPORTING_FETCH_ID_BASE != 0
}

/// Default maximum number of concurrently pending Reporting API deliveries.
pub const MAX_IN_FLIGHT_REPORTING_DELIVERIES: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportingDeliveryDisposition {
    Delivered,
    RemoveEndpoint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportingDeliveryFailure {
    HttpStatus(u16),
    Network(FetchError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportingDeliveryOutcome {
    Delivered {
        id: FetchId,
        batch: ReportingDeliveryBatch,
        disposition: ReportingDeliveryDisposition,
    },
    Retryable {
        id: FetchId,
        batch: ReportingDeliveryBatch,
        failure: ReportingDeliveryFailure,
    },
    PermanentFailure {
        id: FetchId,
        batch: ReportingDeliveryBatch,
        failure: ReportingDeliveryFailure,
    },
}

fn is_terminal_fetch_error(error: &FetchError) -> bool {
    matches!(
        error,
        FetchError::Blocked(_)
            | FetchError::InvalidUrl(_)
            | FetchError::UnsupportedScheme(_)
            | FetchError::UnsupportedMethod(_)
            | FetchError::BadRequest(_)
            | FetchError::DuplicateRequestId(_)
            | FetchError::TooManyRedirects(_)
            | FetchError::Aborted
    )
}

/// Small transport scheduler dedicated to Reporting API traffic.
///
/// Queuing is separate from dispatch so callers can enqueue reports while the
/// browser is processing a document task and hand them to the network only at
/// the normal network phase of the event loop.
#[derive(Debug)]
pub struct ReportingDeliveryScheduler {
    next_id: FetchId,
    id_end_exclusive: FetchId,
    pending: Vec<(FetchId, ReportingDeliveryBatch)>,
    outbox: Vec<(FetchId, FetchRequest)>,
    admission_failures: Vec<FetchCompletion>,
    limit: usize,
}

impl Default for ReportingDeliveryScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl ReportingDeliveryScheduler {
    pub fn new() -> Self {
        Self::with_id_base(REPORTING_FETCH_ID_BASE)
    }

    /// Create a scheduler in a caller-reserved high-bit namespace.
    ///
    /// Browsing sessions use a distinct namespace for each committed document
    /// so deliveries from a previous page can finish without colliding with
    /// requests created by the replacement document.
    pub fn with_id_base(id_base: FetchId) -> Self {
        let next_id = id_base | REPORTING_FETCH_ID_BASE;
        Self {
            next_id,
            id_end_exclusive: next_id.saturating_add(REPORTING_FETCH_ID_NAMESPACE_SIZE),
            pending: Vec::new(),
            outbox: Vec::new(),
            admission_failures: Vec::new(),
            limit: MAX_IN_FLIGHT_REPORTING_DELIVERIES,
        }
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = limit.clamp(1, MAX_IN_FLIGHT_REPORTING_DELIVERIES);
        self
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn remaining_id_capacity(&self) -> u64 {
        self.id_end_exclusive.saturating_sub(self.next_id)
    }

    pub fn is_namespace_exhausted(&self) -> bool {
        self.next_id >= self.id_end_exclusive
    }

    pub fn available_queue_slots(&self) -> usize {
        self.limit
            .saturating_sub(self.pending.len())
            .min(usize::try_from(self.remaining_id_capacity()).unwrap_or(usize::MAX))
    }

    /// Queue one already-resolved delivery batch.
    ///
    /// The body is serialized at queue time so the caller-provided age and user
    /// agent describe this concrete delivery attempt. A future retry scheduler
    /// can deliberately requeue the returned batch with a newer age.
    pub fn queue(
        &mut self,
        batch: ReportingDeliveryBatch,
        age_ms: u64,
        user_agent: &str,
    ) -> Result<FetchId, FetchError> {
        if self.pending.len() >= self.limit || self.next_id >= self.id_end_exclusive {
            return Err(FetchError::TooManyRequests);
        }

        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);

        let request = build_reporting_delivery_request(&batch, age_ms, user_agent);
        self.pending.push((id, batch));
        self.outbox.push((id, request));
        Ok(id)
    }

    /// Dispatch all queued requests through the browser's network backend.
    pub fn dispatch(&mut self, network: &dyn NetworkBackend) -> usize {
        let outbox = std::mem::take(&mut self.outbox);
        let count = outbox.len();
        for (id, request) in outbox {
            if let Err(error) = network.start(id, request) {
                // Each entry consumes an existing pending slot until classified.
                self.admission_failures.push(FetchCompletion {
                    id,
                    result: Err(error),
                });
            }
        }
        count
    }

    /// Cancel dispatched requests and discard all work owned by this scheduler.
    ///
    /// Requests still in the outbox have not reached the backend and therefore
    /// need no cancellation. In-flight requests are cancelled by ID so their
    /// completions cannot outlive a retired document coordinator.
    /// Returns the number of report records discarded across pending batches.
    pub fn discard_all(&mut self, network: &dyn NetworkBackend) -> usize {
        let queued_ids: Vec<FetchId> = self
            .outbox
            .iter()
            .map(|(id, _)| *id)
            .chain(self.admission_failures.iter().map(|c| c.id))
            .collect();
        let mut discarded_reports = 0usize;
        for (id, batch) in self.pending.drain(..) {
            discarded_reports = discarded_reports.saturating_add(batch.len());
            if !queued_ids.contains(&id) {
                network.cancel(id);
            }
        }
        self.outbox.clear();
        self.admission_failures.clear();
        discarded_reports
    }

    /// Route completions that the browser event loop has already polled.
    ///
    /// This intentionally does **not** call `NetworkBackend::poll()` itself.
    /// Reporting and script Fetch may share a backend, and a reporting helper
    /// must never steal a page completion merely by polling first. Completions
    /// whose ids do not belong to this scheduler are returned untouched so the
    /// event loop can route them to the page Fetch registry.
    ///
    /// Successful 2xx responses consume the batch with a normal delivery
    /// disposition. A `410 Gone` response is also terminal, but exposes a
    /// distinct `RemoveEndpoint` disposition so the owner of the reporting
    /// endpoint cache can invalidate that endpoint rather than losing the
    /// specification's removal signal at this transport boundary. Network
    /// failures and all other non-2xx responses return the original batch so a
    /// higher-level policy can retry it without reconstructing report contents.
    pub fn process_completions(
        &mut self,
        completions: Vec<FetchCompletion>,
    ) -> (Vec<ReportingDeliveryOutcome>, Vec<FetchCompletion>) {
        let mut completions_local = std::mem::take(&mut self.admission_failures);
        completions_local.extend(completions);
        let mut outcomes = Vec::new();
        let mut unhandled = Vec::new();

        for completion in completions_local {
            let Some(index) = self.pending.iter().position(|(id, _)| *id == completion.id) else {
                unhandled.push(completion);
                continue;
            };
            let (_, batch) = self.pending.remove(index);
            let outcome = match completion.result {
                Ok(response) if reporting_delivery_succeeded(response.status) => {
                    ReportingDeliveryOutcome::Delivered {
                        id: completion.id,
                        batch,
                        disposition: ReportingDeliveryDisposition::Delivered,
                    }
                }
                Ok(response) if response.status == 410 => ReportingDeliveryOutcome::Delivered {
                    id: completion.id,
                    batch,
                    disposition: ReportingDeliveryDisposition::RemoveEndpoint,
                },
                Ok(response) => ReportingDeliveryOutcome::Retryable {
                    id: completion.id,
                    batch,
                    failure: ReportingDeliveryFailure::HttpStatus(response.status),
                },
                Err(error) if is_terminal_fetch_error(&error) => {
                    ReportingDeliveryOutcome::PermanentFailure {
                        id: completion.id,
                        batch,
                        failure: ReportingDeliveryFailure::Network(error),
                    }
                }
                Err(error) => ReportingDeliveryOutcome::Retryable {
                    id: completion.id,
                    batch,
                    failure: ReportingDeliveryFailure::Network(error),
                },
            };
            outcomes.push(outcome);
        }
        (outcomes, unhandled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrity_policy_reporting::{
        IntegrityViolationReport, IntegrityViolationReportBody,
    };
    use crate::net::{HeaderMap, ManualNetwork, Method, Url};
    use crate::reporting_endpoints::ResolvedIntegrityViolationReport;

    fn batch(endpoint: &str) -> ReportingDeliveryBatch {
        let endpoint_url = Url::parse(endpoint).unwrap();
        ReportingDeliveryBatch {
            endpoint_url: endpoint_url.clone(),
            reports: vec![ResolvedIntegrityViolationReport {
                endpoint_name: "default".into(),
                endpoint_url,
                report: IntegrityViolationReport {
                    report_type: "integrity-violation",
                    endpoint: "default".into(),
                    body: IntegrityViolationReportBody {
                        document_url: "https://example.test/page".into(),
                        blocked_url: "https://cdn.test/app.js".into(),
                        destination: "script".into(),
                        report_only: false,
                    },
                },
            }],
        }
    }

    #[test]
    fn uses_browser_owned_id_space_and_dispatches_post() {
        let network = ManualNetwork::new();
        let mut scheduler = ReportingDeliveryScheduler::new();
        let id = scheduler
            .queue(batch("https://reports.test/collect"), 12, "toy/1")
            .unwrap();
        assert!(id >= REPORTING_FETCH_ID_BASE);
        assert_eq!(scheduler.dispatch(&network), 1);
        let requests = network.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method.as_str(), "POST");
        assert_eq!(requests[0].url.to_string(), "https://reports.test/collect");
    }

    #[test]
    fn id_allocation_fails_closed_at_the_reserved_namespace_boundary() {
        let mut scheduler = ReportingDeliveryScheduler::new();
        let last_id = scheduler.id_end_exclusive - 1;
        scheduler.next_id = last_id;

        let id = scheduler
            .queue(batch("https://reports.test/collect"), 0, "ua")
            .unwrap();
        assert_eq!(id, last_id);
        assert!(matches!(
            scheduler.queue(batch("https://reports.test/collect"), 0, "ua"),
            Err(FetchError::TooManyRequests)
        ));
    }

    #[test]
    fn success_consumes_pending_batch() {
        let network = ManualNetwork::new();
        network.respond_with(
            "https://reports.test/collect",
            204,
            "text/plain",
            Vec::new(),
        );
        network.set_auto_complete(true);
        let mut scheduler = ReportingDeliveryScheduler::new();
        scheduler
            .queue(batch("https://reports.test/collect"), 0, "ua")
            .unwrap();
        scheduler.dispatch(&network);
        let (outcomes, unhandled) = scheduler.process_completions(network.poll());
        assert!(matches!(
            outcomes.as_slice(),
            [ReportingDeliveryOutcome::Delivered {
                disposition: ReportingDeliveryDisposition::Delivered,
                ..
            }]
        ));
        assert!(unhandled.is_empty());
        assert!(scheduler.is_empty());
    }

    #[test]
    fn gone_is_terminal_and_exposes_remove_endpoint_disposition() {
        let network = ManualNetwork::new();
        network.respond_with(
            "https://reports.test/collect",
            410,
            "text/plain",
            Vec::new(),
        );
        network.set_auto_complete(true);
        let mut scheduler = ReportingDeliveryScheduler::new();
        scheduler
            .queue(batch("https://reports.test/collect"), 0, "ua")
            .unwrap();
        scheduler.dispatch(&network);
        let (outcomes, unhandled) = scheduler.process_completions(network.poll());
        assert!(unhandled.is_empty());
        assert!(matches!(
            outcomes.as_slice(),
            [ReportingDeliveryOutcome::Delivered {
                disposition: ReportingDeliveryDisposition::RemoveEndpoint,
                ..
            }]
        ));
        assert!(scheduler.is_empty());
    }

    #[test]
    fn non_success_returns_batch_for_retry() {
        let network = ManualNetwork::new();
        network.respond_with(
            "https://reports.test/collect",
            503,
            "text/plain",
            Vec::new(),
        );
        network.set_auto_complete(true);
        let mut scheduler = ReportingDeliveryScheduler::new();
        scheduler
            .queue(batch("https://reports.test/collect"), 0, "ua")
            .unwrap();
        scheduler.dispatch(&network);
        let (outcomes, unhandled) = scheduler.process_completions(network.poll());
        assert!(unhandled.is_empty());
        assert!(matches!(
            outcomes.as_slice(),
            [ReportingDeliveryOutcome::Retryable {
                failure: ReportingDeliveryFailure::HttpStatus(503),
                ..
            }]
        ));
        assert!(scheduler.is_empty());
    }

    #[test]
    fn network_failure_returns_batch_for_retry() {
        let network = ManualNetwork::new();
        network.fail(
            "https://reports.test/collect",
            FetchError::Timeout("endpoint".into()),
        );
        network.set_auto_complete(true);
        let mut scheduler = ReportingDeliveryScheduler::new();
        scheduler
            .queue(batch("https://reports.test/collect"), 0, "ua")
            .unwrap();
        scheduler.dispatch(&network);
        let (outcomes, unhandled) = scheduler.process_completions(network.poll());
        assert!(unhandled.is_empty());
        assert!(matches!(
            outcomes.as_slice(),
            [ReportingDeliveryOutcome::Retryable {
                failure: ReportingDeliveryFailure::Network(FetchError::Timeout(_)),
                ..
            }]
        ));
    }

    #[test]
    fn terminal_policy_block_produces_permanent_failure_outcome() {
        let network = ManualNetwork::new();
        network.fail(
            "https://reports.test/collect",
            FetchError::Blocked("mixed content".into()),
        );
        network.set_auto_complete(true);
        let mut scheduler = ReportingDeliveryScheduler::new();
        scheduler
            .queue(batch("https://reports.test/collect"), 0, "ua")
            .unwrap();
        scheduler.dispatch(&network);
        let (outcomes, unhandled) = scheduler.process_completions(network.poll());
        assert!(unhandled.is_empty());
        assert!(matches!(
            outcomes.as_slice(),
            [ReportingDeliveryOutcome::PermanentFailure {
                failure: ReportingDeliveryFailure::Network(FetchError::Blocked(_)),
                ..
            }]
        ));
    }

    #[test]
    fn enforces_separate_reporting_in_flight_limit() {
        let mut scheduler = ReportingDeliveryScheduler::new().with_limit(1);
        scheduler
            .queue(batch("https://reports.test/one"), 0, "ua")
            .unwrap();
        assert_eq!(
            scheduler.queue(batch("https://reports.test/two"), 0, "ua"),
            Err(FetchError::TooManyRequests)
        );
    }

    #[test]
    fn returns_unrelated_page_fetch_completions_untouched() {
        let network = ManualNetwork::new();
        network.respond_with(
            "https://example.test/data",
            200,
            "text/plain",
            b"ok".to_vec(),
        );
        network.set_auto_complete(true);
        network
            .start(
                1,
                FetchRequest::new(
                    Url::parse("https://example.test/data").unwrap(),
                    Method::Get,
                    HeaderMap::new(),
                    None,
                ),
            )
            .expect("test request admitted");
        let mut scheduler = ReportingDeliveryScheduler::new();
        let completions = network.poll();
        let (outcomes, unhandled) = scheduler.process_completions(completions);
        assert!(outcomes.is_empty());
        assert_eq!(unhandled.len(), 1);
        assert_eq!(unhandled[0].id, 1);
    }
}
