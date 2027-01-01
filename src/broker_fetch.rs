//! Broker-side half of JavaScript `fetch()` for confined Renderers (M4-R1).
//!
//! A confined Renderer has no network. Its `fetch()` calls arrive here as
//! `FetchRequest` IPC messages and are executed through the Broker's existing
//! fetch pipeline: the tab's Broker-owned shadow Document runtime (committed
//! URL/origin, Referrer-Policy, CORS preflight cache), its `FetchRegistry`
//! and C3 admission budget, and the session network stack (redirect
//! orchestration, HSTS, cookies, CORS redirect taint, Reporting API
//! isolation). This module adds no parallel policy implementation: it only
//! carries requests in, results out, and plugs the Broker's existing
//! COEP/CORP and Integrity-Policy checks into that pipeline.
//!
//! Lifecycle invariants:
//! - Every request is bound to the Renderer document epoch (the number of
//!   `RenderDocument` messages that Worker has accepted) and to the Broker
//!   document generation that was committed when that document was rendered.
//!   A request whose generation no longer matches is rejected instead of being
//!   run under a different committed document.
//! - A Renderer may have at most [`MAX_IN_FLIGHT_FETCHES`] requests
//!   outstanding (admitted, running, or answered but not yet delivered). A
//!   compliant Worker enforces the same bound itself, so exceeding it, reusing
//!   an id, or naming another tab/epoch is a protocol violation and the Broker
//!   terminates the Worker.
//! - Starting a new Renderer document aborts every outstanding request and
//!   drops undelivered answers, so a stale answer can never settle a promise
//!   on the next document.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use crate::cross_origin_resource_policy::{CorpOriginRelation, CrossOriginEmbedderPolicy};
use crate::document_policy_container::DocumentPolicyContainer;
use crate::fetch_metadata::FetchMetadataDestination;
use crate::fetch_redirect_policy::FetchRedirectMode;
use crate::integrity_policy::{IntegrityPolicyDestination, IntegrityPolicyRequestMode};
use crate::integrity_policy_headers::IntegrityPolicyContainer;
use crate::integrity_policy_reporting::{
    build_coep_violation_reports, build_integrity_violation_reports, IntegrityViolationReport,
};
use crate::ipc::{
    IpcError, IpcFetchCredentials, IpcFetchMode, IpcFetchRedirect, IpcFetchRequest,
    IpcFetchResponseType, MAX_IPC_FETCH_ERROR_BYTES, MAX_IPC_FETCH_HEADER_NAME_BYTES,
    MAX_IPC_FETCH_HEADER_VALUE_BYTES, MAX_IPC_FETCH_RESPONSE_BODY_BYTES,
    MAX_IPC_FETCH_RESPONSE_HEADER_COUNT, MAX_IPC_FETCH_STATUS_TEXT_BYTES, MAX_IPC_URL_BYTES,
    MSG_FETCH_ABORT, MSG_FETCH_REQUEST,
};
use crate::net::fetch::{
    redact_fetch_error_urls, FetchError, FetchResponse, MAX_IN_FLIGHT_FETCHES,
};
use crate::net::{Origin, Url};
use crate::reporting_coordinator::ReportingCoordinator;
use crate::script::fetch_api::FetchResponseGate;
use crate::script::host::{
    AbortState, RequestCredentials, RequestData, RequestMode, ResponseData, ResponseType,
};
use crate::script::interp::{to_string, JsRuntime, JsValue};
use crate::script::promise::{PromiseRef, PromiseStatus};
use crate::subresource_integrity_policy::evaluate_subresource_integrity_policy;

/// A Broker-filtered answer ready to be sent to the Renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RendererFetchOutcome {
    Response {
        url: String,
        status: u16,
        status_text: String,
        response_type: IpcFetchResponseType,
        redirected: bool,
        headers: Vec<(String, String)>,
        body: Option<Vec<u8>>,
    },
    Error(String),
}

/// One answer, bound to the Renderer document that asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RendererFetchResult {
    pub document_epoch: u64,
    pub fetch_id: u64,
    pub outcome: RendererFetchOutcome,
}

struct LiveFetch {
    fetch_id: u64,
    signal: Rc<AbortState>,
    promise: PromiseRef,
}

/// Per-Worker record of Broker-mediated `fetch()` calls.
#[derive(Default)]
pub struct RendererFetchHost {
    document_epoch: u64,
    document_generation: u64,
    last_fetch_id: u64,
    admitted: VecDeque<Box<IpcFetchRequest>>,
    live: Vec<LiveFetch>,
    ready: VecDeque<RendererFetchResult>,
}

impl std::fmt::Debug for RendererFetchHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RendererFetchHost")
            .field("document_epoch", &self.document_epoch)
            .field("document_generation", &self.document_generation)
            .field("admitted", &self.admitted.len())
            .field("live", &self.live.len())
            .field("ready", &self.ready.len())
            .finish()
    }
}

impl RendererFetchHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// The Renderer document epoch requests must carry.
    pub fn document_epoch(&self) -> u64 {
        self.document_epoch
    }

    /// The Broker document generation requests are executed under.
    pub fn document_generation(&self) -> u64 {
        self.document_generation
    }

    /// A new Renderer document replaces the old one: abort every running
    /// request and drop everything not yet delivered.
    pub fn begin_document(&mut self, document_epoch: u64, document_generation: u64) {
        for live in self.live.drain(..) {
            live.signal.abort();
        }
        self.admitted.clear();
        self.ready.clear();
        self.document_epoch = document_epoch;
        self.document_generation = document_generation;
        self.last_fetch_id = 0;
    }

    /// Requests admitted, running, or answered but not yet delivered.
    pub fn outstanding(&self) -> usize {
        self.admitted.len() + self.live.len() + self.ready.len()
    }

    /// Admit a well-formed request from the Worker that owns this host.
    ///
    /// The caller has already checked the tab identity. Errors are protocol
    /// violations that a compliant Worker cannot produce.
    pub fn admit(
        &mut self,
        request: Box<IpcFetchRequest>,
        committed_generation: u64,
    ) -> Result<(), IpcError> {
        if request.document_epoch != self.document_epoch {
            return Err(IpcError::UnauthorizedMessage(MSG_FETCH_REQUEST));
        }
        if request.fetch_id <= self.last_fetch_id {
            return Err(IpcError::UnauthorizedMessage(MSG_FETCH_REQUEST));
        }
        if self.outstanding() >= MAX_IN_FLIGHT_FETCHES {
            return Err(IpcError::UnauthorizedMessage(MSG_FETCH_REQUEST));
        }
        self.last_fetch_id = request.fetch_id;
        if committed_generation != self.document_generation {
            // The Broker committed another document after this Renderer
            // document was rendered. Never run the request under it.
            self.reject(
                request.fetch_id,
                "TypeError: Failed to fetch: the committed document changed".into(),
            );
            return Ok(());
        }
        self.admitted.push_back(request);
        Ok(())
    }

    /// Script no longer wants an answer. Unknown ids are ignored: the answer
    /// may already be on its way and will be dropped by the Worker.
    pub fn abort(&mut self, document_epoch: u64, fetch_id: u64) -> Result<(), IpcError> {
        if document_epoch != self.document_epoch {
            return Err(IpcError::UnauthorizedMessage(MSG_FETCH_ABORT));
        }
        self.admitted.retain(|request| request.fetch_id != fetch_id);
        self.ready.retain(|result| result.fetch_id != fetch_id);
        if let Some(index) = self.live.iter().position(|live| live.fetch_id == fetch_id) {
            let live = self.live.remove(index);
            live.signal.abort();
        }
        Ok(())
    }

    /// Queue a rejection for one request.
    pub fn reject(&mut self, fetch_id: u64, message: String) {
        self.ready.push_back(RendererFetchResult {
            document_epoch: self.document_epoch,
            fetch_id,
            outcome: RendererFetchOutcome::Error(bounded_message(message)),
        });
    }

    /// Requests waiting to be started in the Broker's fetch pipeline.
    pub fn take_admitted(&mut self) -> Vec<Box<IpcFetchRequest>> {
        self.admitted.drain(..).collect()
    }

    fn track_live(&mut self, fetch_id: u64, signal: Rc<AbortState>, promise: PromiseRef) {
        self.live.push(LiveFetch {
            fetch_id,
            signal,
            promise,
        });
    }

    /// Move every settled running request to the delivery queue.
    pub fn collect_settled(&mut self) -> usize {
        let mut collected = 0;
        let mut index = 0;
        while index < self.live.len() {
            let status = self.live[index].promise.borrow().status.clone();
            if matches!(status, PromiseStatus::Pending) {
                index += 1;
                continue;
            }
            let live = self.live.remove(index);
            let outcome = outcome_from_settled(&status);
            self.ready.push_back(RendererFetchResult {
                document_epoch: self.document_epoch,
                fetch_id: live.fetch_id,
                outcome,
            });
            collected += 1;
        }
        collected
    }

    /// Fail everything not yet answered, e.g. because the Broker committed a
    /// new document while the Renderer still shows the old one.
    pub fn fail_unanswered(&mut self, message: &str) {
        let ids: Vec<u64> = self
            .admitted
            .drain(..)
            .map(|request| request.fetch_id)
            .chain(self.live.drain(..).map(|live| {
                live.signal.abort();
                live.fetch_id
            }))
            .collect();
        for id in ids {
            self.reject(id, message.to_string());
        }
    }

    /// The next answer for the current document, oldest first.
    pub fn take_ready(&mut self) -> Option<RendererFetchResult> {
        while let Some(result) = self.ready.pop_front() {
            if result.document_epoch == self.document_epoch {
                return Some(result);
            }
        }
        None
    }

    pub fn has_ready(&self) -> bool {
        self.ready
            .iter()
            .any(|result| result.document_epoch == self.document_epoch)
    }

    /// True while a request still waits to be started or answered.
    pub fn has_unanswered(&self) -> bool {
        !self.admitted.is_empty() || !self.live.is_empty()
    }

    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    pub fn admitted_count(&self) -> usize {
        self.admitted.len()
    }
}

fn bounded_message(message: String) -> String {
    // Defense in depth at the Broker boundary: whatever produced the message,
    // the Renderer never receives a URL path, query or fragment from it.
    let mut message = redact_fetch_error_urls(&message);
    if message.len() > MAX_IPC_FETCH_ERROR_BYTES {
        let mut end = MAX_IPC_FETCH_ERROR_BYTES;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    message
}

fn ipc_limit_error(what: &str) -> RendererFetchOutcome {
    RendererFetchOutcome::Error(format!(
        "TypeError: Failed to fetch: {what} exceeds the Renderer IPC limit"
    ))
}

/// Turn a settled Broker-side Fetch promise into what the Renderer may see.
/// The response was already filtered by the Fetch pipeline; this only
/// enforces the IPC bounds and never widens what script can observe.
fn outcome_from_settled(status: &PromiseStatus) -> RendererFetchOutcome {
    match status {
        PromiseStatus::Rejected(reason) => {
            RendererFetchOutcome::Error(bounded_message(to_string(reason)))
        }
        PromiseStatus::Fulfilled(JsValue::Host(host)) => match host.as_response() {
            Some(response) => outcome_from_response(response),
            None => RendererFetchOutcome::Error("TypeError: Failed to fetch".into()),
        },
        _ => RendererFetchOutcome::Error("TypeError: Failed to fetch".into()),
    }
}

fn outcome_from_response(response: &ResponseData) -> RendererFetchOutcome {
    let response_type = match response.response_type {
        ResponseType::Cors => IpcFetchResponseType::Cors,
        ResponseType::Opaque => IpcFetchResponseType::Opaque,
        ResponseType::OpaqueRedirect => IpcFetchResponseType::OpaqueRedirect,
        ResponseType::Basic | ResponseType::Default => IpcFetchResponseType::Basic,
    };
    if response_type.is_opaque() {
        return RendererFetchOutcome::Response {
            url: String::new(),
            status: 0,
            status_text: String::new(),
            response_type,
            redirected: false,
            headers: Vec::new(),
            body: None,
        };
    }
    if !(100..=599).contains(&response.status) {
        return RendererFetchOutcome::Error(
            "TypeError: Failed to fetch: invalid response status".into(),
        );
    }
    let url = response.url.to_string();
    if url.len() > MAX_IPC_URL_BYTES {
        return ipc_limit_error("response URL");
    }
    if response.status_text.len() > MAX_IPC_FETCH_STATUS_TEXT_BYTES {
        return ipc_limit_error("response status text");
    }
    let headers: Vec<(String, String)> = response
        .headers
        .borrow()
        .iter()
        .filter(|(name, _)| {
            !name.eq_ignore_ascii_case("set-cookie") && !name.eq_ignore_ascii_case("set-cookie2")
        })
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    if headers.len() > MAX_IPC_FETCH_RESPONSE_HEADER_COUNT
        || headers.iter().any(|(name, value)| {
            name.is_empty()
                || name.len() > MAX_IPC_FETCH_HEADER_NAME_BYTES
                || value.len() > MAX_IPC_FETCH_HEADER_VALUE_BYTES
        })
    {
        return ipc_limit_error("response header list");
    }
    let body = if response.body.present() {
        let bytes = response.body.peek().unwrap_or_default();
        if bytes.len() > MAX_IPC_FETCH_RESPONSE_BODY_BYTES {
            return ipc_limit_error("response body");
        }
        Some(bytes)
    } else {
        None
    };
    RendererFetchOutcome::Response {
        url,
        status: response.status,
        status_text: response.status_text.clone(),
        response_type,
        redirected: response.redirected,
        headers,
        body,
    }
}

/// The committed-document policy the Broker applies to Renderer fetches in
/// addition to the shadow runtime's own Fetch policy.
#[derive(Clone)]
pub struct BrokerFetchPolicy {
    pub committed_url: Url,
    pub committed_origin: Origin,
    pub policy_container: DocumentPolicyContainer,
    pub integrity_policy: IntegrityPolicyContainer,
    pub reporting: Option<Rc<RefCell<ReportingCoordinator>>>,
}

impl BrokerFetchPolicy {
    fn enqueue_reports(&self, reports: Vec<IntegrityViolationReport>) {
        if reports.is_empty() {
            return;
        }
        if let Some(reporting) = &self.reporting {
            reporting.borrow_mut().enqueue_reports(reports);
        }
    }

    fn relation(&self, url: &Url) -> CorpOriginRelation {
        if Origin::of(url) == self.committed_origin {
            CorpOriginRelation::SameOrigin
        } else if url.scheme() == self.committed_url.scheme()
            && url.host().eq_ignore_ascii_case(self.committed_url.host())
        {
            CorpOriginRelation::SameSite
        } else {
            CorpOriginRelation::CrossSite
        }
    }

    /// Request-time Integrity-Policy gate (enforced and report-only), using
    /// the same evaluation and report builders as Broker subresources.
    /// `fetch()` has an empty destination, which current Integrity-Policy
    /// `blocked-destinations` tokens (script, style) do not cover.
    fn integrity_policy_allows(&self, request: &RequestData) -> bool {
        let mode = match request.mode {
            RequestMode::Cors => IntegrityPolicyRequestMode::Cors,
            RequestMode::SameOrigin => IntegrityPolicyRequestMode::SameOrigin,
            RequestMode::NoCors => IntegrityPolicyRequestMode::NoCors,
        };
        let is_local = request.url.scheme() == "file" && self.committed_url.scheme() == "file";
        let decision = evaluate_subresource_integrity_policy(
            &self.integrity_policy,
            IntegrityPolicyDestination::Other,
            &request.integrity,
            mode,
            is_local,
        );
        self.enqueue_reports(build_integrity_violation_reports(
            &self.committed_url,
            &request.url,
            IntegrityPolicyDestination::Other,
            decision,
            &self.integrity_policy.enforced,
            &self.integrity_policy.report_only,
        ));
        !decision.blocked
    }

    /// Enforced COEP `credentialless`: cross-origin no-CORS requests omit
    /// credentials. Downgrading `include` to `same-origin` keeps credentials
    /// on same-origin hops only, which is exactly that rule.
    fn apply_credentialless(
        &self,
        credentials: RequestCredentials,
        mode: RequestMode,
    ) -> RequestCredentials {
        if mode == RequestMode::NoCors
            && credentials == RequestCredentials::Include
            && self.policy_container.embedder_policy.policy
                == CrossOriginEmbedderPolicy::Credentialless
        {
            RequestCredentials::SameOrigin
        } else {
            credentials
        }
    }
}

impl FetchResponseGate for BrokerFetchPolicy {
    fn check_no_cors_response(
        &self,
        response: &FetchResponse,
        credentials: RequestCredentials,
    ) -> Result<(), FetchError> {
        let relation = self.relation(&response.url);
        let includes_credentials = match credentials {
            RequestCredentials::Include => true,
            RequestCredentials::Omit => false,
            RequestCredentials::SameOrigin => relation == CorpOriginRelation::SameOrigin,
        };
        let report_only_credentialless = self.policy_container.embedder_policy_report_only.policy
            == CrossOriginEmbedderPolicy::Credentialless
            && relation != CorpOriginRelation::SameOrigin;
        let result = self
            .policy_container
            .check_no_cors_response_with_report_only_credentials(
                &response.headers,
                relation,
                self.committed_url.scheme() == "https",
                response.url.scheme() == "https",
                includes_credentials,
                includes_credentials && !report_only_credentialless,
                false,
            );
        self.enqueue_reports(build_coep_violation_reports(
            &self.committed_url,
            &response.url,
            FetchMetadataDestination::Empty.as_str(),
            result.enforced_violation,
            result.report_only_violation,
            self.policy_container.embedder_policy.report_to.as_deref(),
            self.policy_container
                .embedder_policy_report_only
                .report_to
                .as_deref(),
        ));
        if result.allowed {
            Ok(())
        } else {
            Err(FetchError::Blocked(
                "CORP/COEP policy blocked cross-origin fetch response".into(),
            ))
        }
    }
}

/// Start every admitted request in `runtime` (the tab's Broker-owned shadow
/// Document runtime). Requests that fail construction or a request-time gate
/// are rejected immediately; the rest become running entries whose promises
/// settle as the session network delivers completions.
pub fn start_admitted_renderer_fetches(
    host: &mut RendererFetchHost,
    runtime: &mut JsRuntime,
    policy: &Rc<BrokerFetchPolicy>,
) -> usize {
    // Retire any shadow-runtime fetches whose Broker-owned AbortState was
    // aborted (via RendererFetchHost::abort or begin_document) before admitting
    // new requests, so aborted slots never spuriously trip the C3 capacity cap.
    runtime.abort_requests();
    let admitted = host.take_admitted();
    let count = admitted.len();
    for request in admitted {
        let mode = match request.mode {
            IpcFetchMode::Cors => RequestMode::Cors,
            IpcFetchMode::SameOrigin => RequestMode::SameOrigin,
            IpcFetchMode::NoCors => RequestMode::NoCors,
        };
        let credentials = match request.credentials {
            IpcFetchCredentials::SameOrigin => RequestCredentials::SameOrigin,
            IpcFetchCredentials::Omit => RequestCredentials::Omit,
            IpcFetchCredentials::Include => RequestCredentials::Include,
        };
        let redirect = match request.redirect {
            IpcFetchRedirect::Follow => FetchRedirectMode::Follow,
            IpcFetchRedirect::Error => FetchRedirectMode::Error,
            IpcFetchRedirect::Manual => FetchRedirectMode::Manual,
        };
        let signal = AbortState::new();
        let data = runtime.request_data_from_parts(
            &request.method,
            &request.url,
            &request.headers,
            request.body.clone(),
            mode,
            policy.apply_credentialless(credentials, mode),
            redirect,
            &request.referrer,
            &request.referrer_policy,
            &request.integrity,
            Some(signal.clone()),
        );
        let data = match data {
            Ok(data) => data,
            Err(error) => {
                host.reject(request.fetch_id, error.to_string());
                continue;
            }
        };
        if !policy.integrity_policy_allows(&data) {
            host.reject(
                request.fetch_id,
                FetchError::Blocked("Integrity-Policy denied fetch".into()).to_string(),
            );
            continue;
        }
        let gate: Rc<dyn FetchResponseGate> = policy.clone();
        let promise = runtime.start_fetch_for_request(data, Some(gate));
        host.track_live(request.fetch_id, signal, promise);
    }
    count
}
