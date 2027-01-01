// ============================================================
//  browser_cookie_session_final.rs — navigation + cookie session
// ============================================================
//
//  This is the public Browser session facade on top of the current mainline
//  browser implementation. It keeps the same API while making one CookieJar
//  part of session state, just like history, localStorage and the network.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crate::async_nav::{conservative_same_site_url, AsyncNavOutcome, AsyncNavigationState};
use crate::cookie_network::{
    policy_registry_for_jar, CookieJarRef, CookiePolicyRegistry, CookieRequestPolicy,
};
use crate::cookie_same_site::SameSiteRequestContext;
use crate::document::{
    committed_referrer_context_from_response, Document, LoopReport, PageAction, PointerState,
};
use crate::document_policy_container::DocumentPolicyContainer;
use crate::document_referrer::DocumentReferrerContext;
use crate::eventloop::{Clock, RealClock};
use crate::fetch_cors::{cors_unsafe_request_header_names, is_cors_safelisted_method};
use crate::fetch_cors_preflight::{
    build_preflight_request, cache_allows as preflight_cache_allows,
    clear_permissions as clear_preflight_permissions, is_transient_preflight_http_status,
    preflight_cookie_policy, reporting_preflight_partition_key,
    store_permissions as store_preflight_permissions, validate_preflight_response,
};
use crate::fetch_cors_redirect::{
    cors_redirect_policy_registry_for_jar, FetchCorsRedirectPolicy,
    FetchCorsRedirectPolicyRegistry, FetchCredentialsMode, FetchRequestMode,
};
use crate::fetch_redirect_policy::{
    redirect_policy_registry_for_jar, FetchRedirectMode, FetchRedirectPolicyRegistry,
};
use crate::forms::{self, encode_form_entries, Submission, SubmissionMethod};
use crate::hsts_network::HstsCacheRef;
use crate::input::{Key, KeyEvent};
use crate::integrity_policy_headers::IntegrityPolicyContainer;
use crate::navigation_network::NavigationNetwork;
use crate::net::fetch::MAX_IN_FLIGHT_FETCHES;
use crate::net::{
    DefaultNetwork, FetchCompletion, FetchError, FetchId, FetchRequest, FetchResponse, HeaderMap,
    LoadError, Method, NetworkBackend, Origin, ResourceLoader, Url,
};
use crate::referrer_policy::RedirectReferrerState;
use crate::reporting_coordinator::ReportingCoordinator;
use crate::reporting_endpoints::ReportingEndpoints;
use crate::reporting_retry::ReportingRetryPolicy;
use crate::reporting_scheduler::{
    is_reporting_fetch_id, MAX_IN_FLIGHT_REPORTING_DELIVERIES, REPORTING_FETCH_ID_BASE,
    REPORTING_FETCH_ID_NAMESPACE_SIZE,
};
use crate::script::interp::{EventInit, JsValue, StorageRef};
use crate::script::NodePath;
use crate::session_network::{page_fetch_id_counter_for_jar, SessionNetwork};
use crate::validation;

/// How long one idle turn of [`Browser::settle_network`] waits on the network
/// before giving the loop another go.
const NETWORK_WAIT: Duration = Duration::from_millis(250);
const REPORTING_USER_AGENT: &str = "toy-browser/1.0";
const MAX_REPORTING_PREFLIGHT_REEVALUATIONS: u8 = 2;
/// Defensive bound on un-drained page completions buffered during `pump_reporting_with_poll()`.
const MAX_BUFFERED_PAGE_COMPLETIONS: usize = MAX_IN_FLIGHT_FETCHES * 4;
/// Keep report delivery from previous documents bounded across the whole session.
pub const MAX_RETIRED_REPORTING_COORDINATORS: usize = 4;
const MAX_BUFFERED_REPORTING_COMPLETIONS: usize =
    (MAX_RETIRED_REPORTING_COORDINATORS + 1) * MAX_IN_FLIGHT_REPORTING_DELIVERIES;

/// What happened when a click was delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickOutcome {
    /// Nothing was under the pointer, or nothing responded.
    Ignored,
    /// A script handled the click (and may have changed the DOM).
    Script,
    /// A link was followed to `url`.
    Navigated(Url),
    /// A link was followed but the target could not be loaded.
    NavigationFailed { url: Url, error: LoadError },
}

/// Navigation metadata owned by the activated `<a>` element.
///
/// Keeping this separate from the URL prevents element-only policy such as
/// `referrerpolicy` and `rel=noreferrer` from leaking into ordinary calls to
/// [`Browser::navigate`] or [`Browser::follow_link`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct HyperlinkActivation {
    url: Url,
    referrerpolicy: Option<String>,
    rel: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CommittedDocumentPolicies {
    coep: DocumentPolicyContainer,
    integrity: IntegrityPolicyContainer,
    reporting_endpoints: ReportingEndpoints,
    storage_opaque: bool,
}

impl CommittedDocumentPolicies {
    fn from_response(response: &FetchResponse) -> Self {
        Self {
            coep: DocumentPolicyContainer::from_response_headers(&response.headers),
            integrity: IntegrityPolicyContainer::from_response(response),
            reporting_endpoints: ReportingEndpoints::from_response(response),
            storage_opaque: parse_csp_sandbox_storage_opaque(&response.headers),
        }
    }
}

/// Return `true` when any enforced `Content-Security-Policy` header imposes a
/// sandbox without `allow-same-origin`, or contains a duplicate/malformed
/// `sandbox` directive (failing closed to an opaque storage origin).
pub fn parse_csp_sandbox_storage_opaque(headers: &HeaderMap) -> bool {
    for (name, value) in headers.iter() {
        if !name.eq_ignore_ascii_case("content-security-policy") {
            continue;
        }
        for policy in value.split(',') {
            let mut seen_sandbox = false;
            for raw_directive in policy.split(';') {
                let directive = raw_directive.trim_matches(|c: char| c.is_ascii_whitespace());
                if directive.is_empty() {
                    continue;
                }
                let has_invalid_bytes = directive
                    .bytes()
                    .any(|b| !b.is_ascii() || (b < 0x20 && b != b'\t') || b == 0x7f);
                if has_invalid_bytes {
                    if directive.to_ascii_lowercase().contains("sandbox") {
                        return true;
                    }
                    continue;
                }
                let mut parts = directive.split_ascii_whitespace();
                let Some(directive_name) = parts.next() else {
                    continue;
                };
                if directive_name.eq_ignore_ascii_case("sandbox") {
                    if seen_sandbox {
                        return true;
                    }
                    seen_sandbox = true;
                    let mut tokens = HashSet::new();
                    for token in parts {
                        let lower = token.to_ascii_lowercase();
                        let valid_token = !lower.is_empty()
                            && lower.starts_with("allow-")
                            && lower
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-');
                        if !valid_token || !tokens.insert(lower) {
                            return true;
                        }
                    }
                    if !tokens.contains("allow-same-origin") {
                        return true;
                    }
                } else if directive_name.to_ascii_lowercase().starts_with("sandbox") {
                    return true;
                }
            }
        }
    }
    false
}

/// A CORS preflight that must complete before a browser-owned report POST.
struct ReportingPreflight {
    actual_request: FetchRequest,
    authorized_url: Url,
    partition_key: String,
    source_url: Url,
    source_origin: String,
    requested_method: Method,
    requested_headers: Vec<String>,
    reevaluations_remaining: u8,
}

/// Routes browser-owned Reporting API completions away from the page Fetch
/// registry, and performs the CORS preflight for direct browser-owned POSTs.
///
/// **Effective-Destination Atomicity Invariant:** Every Reporting API request
/// passes through [`ReportingAwareNetwork::dispatch_reporting_request`] so one
/// HSTS resolution feeds mixed-content checks, CORS classification, preflight
/// `OPTIONS`, and the actual `POST` destination. When an `OPTIONS` preflight
/// completes in [`ReportingAwareNetwork::poll_inner`], HSTS is re-evaluated;
/// if the effective destination changed while `OPTIONS` was in flight, the
/// stale preflight grant is cleared and authorization restarts from scratch
/// before any actual `POST` is dispatched.
struct ReportingAwareNetwork {
    inner: Rc<dyn NetworkBackend>,
    cookie_jar: CookieJarRef,
    hsts_cache: HstsCacheRef,
    clock: Rc<dyn Clock>,
    cookie_policy_registry: Option<CookiePolicyRegistry>,
    cors_redirect_policy_registry: Option<FetchCorsRedirectPolicyRegistry>,
    redirect_policy_registry: Option<FetchRedirectPolicyRegistry>,
    pending_preflights: RefCell<HashMap<FetchId, ReportingPreflight>>,
    approved_preflights: RefCell<HashMap<FetchId, (String, String, Url)>>,
    expected_reporting_targets: RefCell<HashMap<FetchId, Url>>,
    active_inner_ids: RefCell<HashSet<FetchId>>,
    reporting_completions: RefCell<Vec<FetchCompletion>>,
    page_completions: RefCell<Vec<FetchCompletion>>,
}

impl ReportingAwareNetwork {
    fn new(
        inner: Rc<dyn NetworkBackend>,
        cookie_jar: CookieJarRef,
        hsts_cache: HstsCacheRef,
        clock: Rc<dyn Clock>,
        cookie_policy_registry: Option<CookiePolicyRegistry>,
        cors_redirect_policy_registry: Option<FetchCorsRedirectPolicyRegistry>,
        redirect_policy_registry: Option<FetchRedirectPolicyRegistry>,
    ) -> Self {
        Self {
            inner,
            cookie_jar,
            hsts_cache,
            clock,
            cookie_policy_registry,
            cors_redirect_policy_registry,
            redirect_policy_registry,
            pending_preflights: RefCell::new(HashMap::new()),
            approved_preflights: RefCell::new(HashMap::new()),
            expected_reporting_targets: RefCell::new(HashMap::new()),
            active_inner_ids: RefCell::new(HashSet::new()),
            reporting_completions: RefCell::new(Vec::new()),
            page_completions: RefCell::new(Vec::new()),
        }
    }

    fn clear_owned_policies(&self, id: FetchId) {
        if let Some(registry) = self.cookie_policy_registry.as_ref() {
            registry.remove(id);
        }
        if let Some(registry) = self.cors_redirect_policy_registry.as_ref() {
            registry.remove(id);
        }
        if let Some(registry) = self.redirect_policy_registry.as_ref() {
            registry.remove(id);
        }
    }

    fn start_inner(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        if let Err(error) = self.inner.start(id, request) {
            if !matches!(error, FetchError::DuplicateRequestId(_)) {
                self.clear_owned_policies(id);
            }
            if let Some(pending) = self.pending_preflights.borrow_mut().remove(&id) {
                clear_preflight_permissions(
                    &self.cookie_jar,
                    &pending.partition_key,
                    &pending.source_origin,
                    &pending.authorized_url,
                );
            }
            if let Some((partition, origin, target)) =
                self.approved_preflights.borrow_mut().remove(&id)
            {
                clear_preflight_permissions(&self.cookie_jar, &partition, &origin, &target);
            }
            self.expected_reporting_targets.borrow_mut().remove(&id);
            return Err(error);
        }
        self.active_inner_ids.borrow_mut().insert(id);
        Ok(())
    }

    fn effective_reporting_url(&self, url: &Url, now_ms: u64) -> Url {
        self.hsts_cache
            .borrow_mut()
            .upgrade_url_purging(url, now_ms)
    }

    fn destinations_match(expected: &Url, actual: &Url) -> bool {
        actual.scheme() == expected.scheme()
            && Origin::of(actual) == Origin::of(expected)
            && actual.path() == expected.path()
            && actual.query() == expected.query()
    }

    fn dispatch_reporting_request(
        &self,
        id: FetchId,
        mut request: FetchRequest,
        reevaluations_remaining: u8,
    ) -> Result<(), FetchError> {
        let Some(source_origin) = request.initiator.clone() else {
            self.blocked_completion(id, "Reporting API request has no committed document origin");
            return Ok(());
        };
        let source_origin_value = source_origin.header_value();
        let Ok(source_url) = Url::parse(&source_origin_value) else {
            self.blocked_completion(id, "Reporting API request has an opaque document origin");
            return Ok(());
        };

        let now_ms = self.clock.now_ms().max(0.0) as u64;
        // Apply HSTS before evaluating mixed-content, cross-origin, and CORS
        // preflight requirements so the authorized destination is atomic.
        let effective_url = self.effective_reporting_url(&request.url, now_ms);
        if crate::net::scope::is_mixed_content(&source_url, &effective_url) {
            self.blocked_completion(
                id,
                &format!("mixed content: HTTPS document cannot fetch insecure {effective_url}"),
            );
            return Ok(());
        }
        request.url = effective_url.clone();

        let cross_origin = !source_origin.can_fetch(&request.url);
        let requested_headers = cors_unsafe_request_header_names(&request.headers);
        let needs_preflight = cross_origin
            && (!is_cors_safelisted_method(request.method) || !requested_headers.is_empty());
        let mut preflight_cache_hit = false;

        let partition_key = reporting_preflight_partition_key(&source_origin_value);
        if needs_preflight {
            let cached = preflight_cache_allows(
                &self.cookie_jar,
                &partition_key,
                now_ms,
                &source_origin_value,
                &effective_url,
                false,
                request.method,
                &requested_headers,
            );
            if cached {
                preflight_cache_hit = true;
            } else {
                if !self.configure_request_policy(id, &source_url, Method::Options, true) {
                    self.blocked_completion(
                        id,
                        "Reporting API delivery requires browser-owned cookie, CORS, and redirect policy",
                    );
                    return Ok(());
                }
                let requested_method = request.method;
                let mut preflight_request = build_preflight_request(
                    effective_url.clone(),
                    &source_origin_value,
                    requested_method,
                    &requested_headers,
                );
                preflight_request.initiator = Some(source_origin);
                self.pending_preflights.borrow_mut().insert(
                    id,
                    ReportingPreflight {
                        actual_request: request,
                        authorized_url: effective_url,
                        partition_key,
                        source_url,
                        source_origin: source_origin_value,
                        requested_method,
                        requested_headers,
                        reevaluations_remaining,
                    },
                );
                return self.start_inner(id, preflight_request);
            }
        }

        if !self.configure_request_policy(id, &source_url, request.method, false) {
            if preflight_cache_hit {
                clear_preflight_permissions(
                    &self.cookie_jar,
                    &partition_key,
                    &source_origin_value,
                    &effective_url,
                );
            }
            self.blocked_completion(
                id,
                "Reporting API delivery requires browser-owned cookie, CORS, and redirect policy",
            );
            return Ok(());
        }
        if preflight_cache_hit {
            self.approved_preflights.borrow_mut().insert(
                id,
                (partition_key, source_origin_value, effective_url.clone()),
            );
        }
        self.expected_reporting_targets
            .borrow_mut()
            .insert(id, effective_url);
        self.start_inner(id, request)
    }

    fn configure_request_policy(
        &self,
        id: FetchId,
        source_url: &Url,
        method: Method,
        preflight: bool,
    ) -> bool {
        let (Some(cookie_registry), Some(cors_registry), Some(redirect_registry)) = (
            self.cookie_policy_registry.as_ref(),
            self.cors_redirect_policy_registry.as_ref(),
            self.redirect_policy_registry.as_ref(),
        ) else {
            return false;
        };

        cors_registry.set(
            id,
            FetchCorsRedirectPolicy {
                mode: FetchRequestMode::Cors,
                source_url: source_url.clone(),
                credentials: FetchCredentialsMode::Omit,
                referrer: RedirectReferrerState::no_referrer(),
            },
        );
        redirect_registry.set(id, FetchRedirectMode::Error);
        let cookie_policy = if preflight {
            preflight_cookie_policy()
        } else {
            CookieRequestPolicy::omit(SameSiteRequestContext::same_site(method))
        };
        cookie_registry.set(id, cookie_policy);
        true
    }

    fn blocked_completion(&self, id: FetchId, message: &str) {
        self.reporting_completions
            .borrow_mut()
            .push(FetchCompletion {
                id,
                result: Err(FetchError::Blocked(message.to_string())),
            });
    }

    fn take_reporting_completions(&self) -> Vec<FetchCompletion> {
        std::mem::take(&mut *self.reporting_completions.borrow_mut())
    }

    fn push_page_completion(&self, completion: FetchCompletion) {
        let mut pages = self.page_completions.borrow_mut();
        // The active reservation has just moved to this buffer. Admission
        // accounts for both, so no post-admission drop is necessary.
        pages.push(completion);
    }

    fn poll_inner(&self) {
        for mut completion in self.inner.poll() {
            let was_active = self.active_inner_ids.borrow_mut().remove(&completion.id);
            if !was_active {
                continue;
            }
            if !is_reporting_fetch_id(completion.id) {
                self.push_page_completion(completion);
                continue;
            }

            let pending = self.pending_preflights.borrow_mut().remove(&completion.id);
            let Some(mut pending) = pending else {
                let approved = self.approved_preflights.borrow_mut().remove(&completion.id);
                let expected_target = self
                    .expected_reporting_targets
                    .borrow_mut()
                    .remove(&completion.id);
                if let (Some(expected_url), Ok(response)) = (expected_target, &completion.result) {
                    if !Self::destinations_match(&expected_url, &response.url) {
                        if let Some((partition_key, source_origin, target_url)) = approved {
                            clear_preflight_permissions(
                                &self.cookie_jar,
                                &partition_key,
                                &source_origin,
                                &target_url,
                            );
                        }
                        completion.result = Err(FetchError::Blocked(
                            "CORS: reporting response destination changed after authorization"
                                .into(),
                        ));
                    }
                } else if let Some((partition_key, source_origin, target_url)) = approved {
                    if completion.result.is_err() {
                        clear_preflight_permissions(
                            &self.cookie_jar,
                            &partition_key,
                            &source_origin,
                            &target_url,
                        );
                    }
                }
                self.reporting_completions.borrow_mut().push(completion);
                continue;
            };

            let response = match completion.result.clone() {
                Ok(response) => response,
                Err(error) => {
                    clear_preflight_permissions(
                        &self.cookie_jar,
                        &pending.partition_key,
                        &pending.source_origin,
                        &pending.authorized_url,
                    );
                    completion.result = Err(error);
                    self.reporting_completions.borrow_mut().push(completion);
                    continue;
                }
            };

            if !Self::destinations_match(&pending.authorized_url, &response.url) {
                clear_preflight_permissions(
                    &self.cookie_jar,
                    &pending.partition_key,
                    &pending.source_origin,
                    &pending.authorized_url,
                );
                completion.result = Err(FetchError::Blocked(
                    "CORS: preflight response destination did not match authorized endpoint".into(),
                ));
                self.reporting_completions.borrow_mut().push(completion);
                continue;
            }

            if !response.redirected && is_transient_preflight_http_status(response.status) {
                clear_preflight_permissions(
                    &self.cookie_jar,
                    &pending.partition_key,
                    &pending.source_origin,
                    &pending.authorized_url,
                );
                let mut transient = FetchResponse::synthetic(
                    response.url.clone(),
                    response.status,
                    None,
                    Vec::new(),
                );
                if let Some(retry_after) = response.headers.get("retry-after") {
                    transient.headers.insert_raw("retry-after", &retry_after);
                }
                completion.result = Ok(transient);
                self.reporting_completions.borrow_mut().push(completion);
                continue;
            }

            if let Err(error) = validate_preflight_response(
                &pending.source_origin,
                false,
                pending.requested_method,
                &pending.requested_headers,
                &response,
            ) {
                clear_preflight_permissions(
                    &self.cookie_jar,
                    &pending.partition_key,
                    &pending.source_origin,
                    &pending.authorized_url,
                );
                completion.result = Err(error);
                self.reporting_completions.borrow_mut().push(completion);
                continue;
            }

            let now_ms = self.clock.now_ms().max(0.0) as u64;
            let current_effective =
                self.effective_reporting_url(&pending.actual_request.url, now_ms);
            if current_effective != pending.authorized_url {
                clear_preflight_permissions(
                    &self.cookie_jar,
                    &pending.partition_key,
                    &pending.source_origin,
                    &pending.authorized_url,
                );
                if pending.reevaluations_remaining == 0 {
                    completion.result = Err(FetchError::Blocked(
                        "CORS: reporting effective destination changed repeatedly during preflight"
                            .into(),
                    ));
                    self.reporting_completions.borrow_mut().push(completion);
                } else {
                    pending.actual_request.url = current_effective;
                    if let Err(error) = self.dispatch_reporting_request(
                        completion.id,
                        pending.actual_request,
                        pending.reevaluations_remaining - 1,
                    ) {
                        completion.result = Err(error);
                        self.reporting_completions.borrow_mut().push(completion);
                    }
                }
                continue;
            }

            store_preflight_permissions(
                &self.cookie_jar,
                &pending.partition_key,
                now_ms,
                &pending.source_origin,
                &pending.authorized_url,
                false,
                &response,
            );

            if !self.configure_request_policy(
                completion.id,
                &pending.source_url,
                pending.actual_request.method,
                false,
            ) {
                clear_preflight_permissions(
                    &self.cookie_jar,
                    &pending.partition_key,
                    &pending.source_origin,
                    &pending.authorized_url,
                );
                completion.result = Err(FetchError::Blocked(
                    "Reporting API delivery requires browser-owned cookie, CORS, and redirect policy"
                        .into(),
                ));
                self.reporting_completions.borrow_mut().push(completion);
                continue;
            }
            pending.actual_request.url = pending.authorized_url.clone();
            self.approved_preflights.borrow_mut().insert(
                completion.id,
                (
                    pending.partition_key,
                    pending.source_origin,
                    pending.authorized_url.clone(),
                ),
            );
            self.expected_reporting_targets
                .borrow_mut()
                .insert(completion.id, pending.authorized_url);
            if let Err(error) = self.start_inner(completion.id, pending.actual_request) {
                completion.result = Err(error);
                self.reporting_completions.borrow_mut().push(completion);
            }
        }
    }
}

impl NetworkBackend for ReportingAwareNetwork {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        let reporting = is_reporting_fetch_id(id);
        let active = self.active_inner_ids.borrow();
        let pages = self.page_completions.borrow();
        let reports = self.reporting_completions.borrow();
        let duplicate = active.contains(&id)
            || pages.iter().any(|c| c.id == id)
            || reports.iter().any(|c| c.id == id);
        let live = active
            .iter()
            .filter(|i| is_reporting_fetch_id(**i) == reporting)
            .count();
        let (reserved, limit) = if reporting {
            (live + reports.len(), MAX_BUFFERED_REPORTING_COMPLETIONS)
        } else {
            (live + pages.len(), MAX_BUFFERED_PAGE_COMPLETIONS)
        };
        let admission = crate::net::check_backend_admission(id, duplicate, reserved, limit);
        drop(active);
        drop(pages);
        drop(reports);
        if let Err(error) = admission {
            // A duplicate owns its existing policy state; do not erase it.
            if !duplicate {
                self.clear_owned_policies(id);
            }
            return Err(error);
        }
        if reporting {
            self.dispatch_reporting_request(id, request, MAX_REPORTING_PREFLIGHT_REEVALUATIONS)
        } else {
            self.start_inner(id, request)
        }
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        self.poll_inner();
        std::mem::take(&mut *self.page_completions.borrow_mut())
    }

    fn cancel(&self, id: FetchId) {
        self.pending_preflights.borrow_mut().remove(&id);
        self.approved_preflights.borrow_mut().remove(&id);
        self.expected_reporting_targets.borrow_mut().remove(&id);
        self.reporting_completions
            .borrow_mut()
            .retain(|completion| completion.id != id);
        self.page_completions
            .borrow_mut()
            .retain(|completion| completion.id != id);
        if let Some(registry) = self.cookie_policy_registry.as_ref() {
            registry.remove(id);
        }
        if let Some(registry) = self.cors_redirect_policy_registry.as_ref() {
            registry.remove(id);
        }
        if let Some(registry) = self.redirect_policy_registry.as_ref() {
            registry.remove(id);
        }
        if self.active_inner_ids.borrow_mut().remove(&id) {
            self.inner.cancel(id);
        }
    }

    fn is_busy(&self) -> bool {
        self.inner.is_busy()
            || !self.active_inner_ids.borrow().is_empty()
            || !self.pending_preflights.borrow().is_empty()
            || !self.reporting_completions.borrow().is_empty()
            || !self.page_completions.borrow().is_empty()
    }

    fn wait(&self, timeout: Duration) -> bool {
        if !self.reporting_completions.borrow().is_empty()
            || !self.page_completions.borrow().is_empty()
        {
            return true;
        }
        self.inner.wait(timeout)
    }
}

pub struct Browser {
    /// Shared with the network, which may hand it to a worker thread — hence
    /// `Arc` rather than `Box`. The public constructors still take a `Box`, so
    /// nothing outside has to know.
    loader: Arc<dyn ResourceLoader>,
    /// Where `fetch()` goes. One per session, shared by every document it
    /// shows. `SessionNetwork` applies HSTS before cookie selection so Secure
    /// cookies observe the URL that actually reaches transport.
    network: Rc<dyn NetworkBackend>,
    /// Retains Reporting API completions that the page Fetch registry must not see.
    reporting_network: Rc<ReportingAwareNetwork>,
    /// Active document's endpoint mapping and delivery/retry state.
    reporting_coordinator: Rc<RefCell<ReportingCoordinator>>,
    /// Previous documents may still own in-flight reports or delayed retries.
    retired_reporting_coordinators: Vec<Rc<RefCell<ReportingCoordinator>>>,
    /// Reports intentionally discarded when old-document coordinators hit the session cap.
    discarded_reporting_reports: usize,
    /// Namespace counter prevents old-document report IDs colliding after navigation.
    next_reporting_namespace: u64,
    /// Synchronous top-level navigation policy sharing the exact CookieJar,
    /// HSTS cache and clock used by `network`.
    navigation: NavigationNetwork,
    /// The one cookie jar owned by this browsing session. Documents and Fetch
    /// receive the same Rc, so `document.cookie` and Set-Cookie converge.
    cookie_jar: CookieJarRef,
    /// Visited URLs, oldest first.
    history: Vec<Url>,
    /// Index into `history` of the entry on screen.
    index: usize,
    document: Document,
    /// Referrer source/policy frozen when `document` was committed. This is
    /// kept beside the current Document because the final HTTP response header
    /// is browsing-session state; standalone Documents may not have one.
    document_referrer: DocumentReferrerContext,
    /// COEP and Integrity-Policy parsed from the final response that committed
    /// this document. The Broker copies these into every per-dispatch context.
    committed_policies: CommittedDocumentPolicies,
    /// Drives the event loop. Real time in a window, virtual time in tests.
    clock: Rc<dyn Clock>,
    /// Loop time at which the current document started, so `performance.now()`
    /// and frame timestamps are measured from page load.
    document_epoch_ms: f64,
    /// The URL the session was opened at. A local page inside its directory
    /// may load subresources from anywhere in that directory.
    site: Url,
    /// Origin-scoped persistent localStorage pools shared across navigation.
    pub local_storage_pool: Rc<RefCell<HashMap<String, StorageRef>>>,
    /// Original top-level bytes for the confined Renderer path.
    renderer_source_html: Option<String>,
    /// Monotonic document identity used to invalidate per-tab Renderer frames.
    renderer_generation: u64,
}

impl Browser {
    /// Load `url` and start a session at it, driven by the real clock.
    pub fn open(loader: Box<dyn ResourceLoader>, url: &Url) -> Result<Browser, LoadError> {
        Browser::open_with_clock(loader, url, Rc::new(RealClock::new()))
    }

    /// Fetch only the top-level response in the Broker. The returned Browser
    /// keeps an empty shadow Document; untrusted HTML is parsed and executed
    /// exclusively by the confined Renderer. UI code must use Renderer IPC
    /// for page rendering and input whenever this constructor is selected.
    pub fn open_sandboxed(
        loader: Box<dyn ResourceLoader>,
        url: &Url,
    ) -> Result<Browser, LoadError> {
        let loader: Arc<dyn ResourceLoader> = Arc::from(loader);
        let transport = Rc::new(DefaultNetwork::new_single_hop(loader.clone()));
        Browser::open_with_session(
            loader,
            transport,
            url,
            Rc::new(RealClock::new()),
            true,
            true,
        )
    }

    /// Load `url` with a caller-supplied clock.
    ///
    /// Tests pass a [`ManualClock`](crate::eventloop::ManualClock) so time only
    /// moves when they say so, which is what makes timer and cookie-expiry
    /// tests deterministic without sleeping.
    pub fn open_with_clock(
        loader: Box<dyn ResourceLoader>,
        url: &Url,
        clock: Rc<dyn Clock>,
    ) -> Result<Browser, LoadError> {
        let loader: Arc<dyn ResourceLoader> = Arc::from(loader);
        let network = Rc::new(DefaultNetwork::new_single_hop(loader.clone()));
        Browser::open_with_single_hop(loader, network, url, clock)
    }

    /// Load `url` with a caller-supplied clock *and* transport backend.
    ///
    /// Browser policy wraps that transport in the canonical `SessionNetwork`.
    /// Tests can keep their own Rc to a `ManualNetwork` and inspect exactly
    /// what reached transport after HSTS and cookie policy have run.
    pub fn open_with_network(
        loader: Box<dyn ResourceLoader>,
        network: Rc<dyn NetworkBackend>,
        url: &Url,
        clock: Rc<dyn Clock>,
    ) -> Result<Browser, LoadError> {
        Browser::open_with(Arc::from(loader), network, url, clock)
    }

    /// Load `url` with a caller-supplied clock and a transport that exposes
    /// exactly one response hop for each request.
    ///
    /// Unlike [`Browser::open_with_network`], this constructor enables the
    /// session redirect orchestrator. Cookie/HSTS policy therefore runs between
    /// every accepted redirect hop instead of relying on the transport to have
    /// followed redirects internally.
    pub fn open_with_single_hop_network(
        loader: Box<dyn ResourceLoader>,
        network: Rc<dyn NetworkBackend>,
        url: &Url,
        clock: Rc<dyn Clock>,
    ) -> Result<Browser, LoadError> {
        Browser::open_with_single_hop(Arc::from(loader), network, url, clock)
    }

    fn storage_for_url(&self, url: &Url) -> StorageRef {
        let origin = format!("{}://{}", url.scheme(), url.host());
        self.local_storage_pool
            .borrow_mut()
            .entry(origin)
            .or_insert_with(|| Rc::new(RefCell::new(Vec::new())))
            .clone()
    }

    fn open_with(
        loader: Arc<dyn ResourceLoader>,
        transport: Rc<dyn NetworkBackend>,
        url: &Url,
        clock: Rc<dyn Clock>,
    ) -> Result<Browser, LoadError> {
        Browser::open_with_session(loader, transport, url, clock, false, false)
    }

    fn open_with_single_hop(
        loader: Arc<dyn ResourceLoader>,
        transport: Rc<dyn NetworkBackend>,
        url: &Url,
        clock: Rc<dyn Clock>,
    ) -> Result<Browser, LoadError> {
        Browser::open_with_session(loader, transport, url, clock, true, false)
    }

    fn open_with_session(
        loader: Arc<dyn ResourceLoader>,
        transport: Rc<dyn NetworkBackend>,
        url: &Url,
        clock: Rc<dyn Clock>,
        redirecting_fetch: bool,
        renderer_only: bool,
    ) -> Result<Browser, LoadError> {
        let pool: Rc<RefCell<HashMap<String, StorageRef>>> = Rc::new(RefCell::new(HashMap::new()));

        // Session policy must exist before the first HTTP response arrives so
        // Set-Cookie/HSTS are visible to bootstrap scripts on the first page.
        let session_network = if redirecting_fetch {
            SessionNetwork::with_new_state_redirecting(transport, clock.clone())
        } else {
            SessionNetwork::with_new_state(transport, clock.clone())
        };
        let cookie_jar = session_network.cookie_jar();
        let hsts_cache = session_network.hsts_cache();
        let navigation = NavigationNetwork::new(
            loader.clone(),
            cookie_jar.clone(),
            hsts_cache.clone(),
            clock.clone(),
        );
        let initial = navigation.load_initial(url)?;
        let document_referrer = committed_referrer_context_from_response(&initial);
        let committed_policies = CommittedDocumentPolicies::from_response(&initial);
        let final_url = initial.url.clone();
        let origin = format!("{}://{}", final_url.scheme(), final_url.host());
        let storage = pool
            .borrow_mut()
            .entry(origin)
            .or_insert_with(|| Rc::new(RefCell::new(Vec::new())))
            .clone();

        let cookie_policy_registry = policy_registry_for_jar(&cookie_jar);
        let cors_redirect_policy_registry = cors_redirect_policy_registry_for_jar(&cookie_jar);
        let redirect_policy_registry = redirect_policy_registry_for_jar(&cookie_jar);
        let session_network: Rc<dyn NetworkBackend> = Rc::new(session_network);
        let reporting_network = Rc::new(ReportingAwareNetwork::new(
            session_network,
            cookie_jar.clone(),
            hsts_cache,
            clock.clone(),
            cookie_policy_registry,
            cors_redirect_policy_registry,
            redirect_policy_registry,
        ));
        let network: Rc<dyn NetworkBackend> = reporting_network.clone();
        let reporting_coordinator = Rc::new(RefCell::new(
            ReportingCoordinator::with_id_base(
                committed_policies.reporting_endpoints.clone(),
                ReportingRetryPolicy::default(),
                REPORTING_FETCH_ID_BASE,
            )
            .with_clock(clock.clone()),
        ));
        let renderer_source_html =
            renderer_only.then(|| String::from_utf8_lossy(&initial.body).into_owned());
        let mut document = if renderer_only {
            let mut empty = Document::from_html_in_site(
                "",
                &final_url,
                loader.as_ref(),
                Some(storage),
                Some(url),
            );
            // The Broker retains the session jar; the Renderer never receives it.
            empty.runtime.cookie_jar = cookie_jar.clone();
            empty
        } else {
            Document::from_response_with_session_subresources_in_site(
                &initial,
                &navigation,
                Some(storage),
                Some(cookie_jar.clone()),
                Some(url),
            )
        };
        document.runtime.fetches.clamp_limit(MAX_IN_FLIGHT_FETCHES);
        if let Some(counter) = page_fetch_id_counter_for_jar(&cookie_jar) {
            document.runtime.fetches.bind_id_counter(counter);
        }
        document.set_network(network.clone());
        let epoch = clock.now_ms();
        Ok(Browser {
            loader,
            network,
            reporting_network,
            reporting_coordinator,
            retired_reporting_coordinators: Vec::new(),
            discarded_reporting_reports: 0,
            next_reporting_namespace: 1,
            navigation,
            cookie_jar,
            history: vec![document.url.clone()],
            index: 0,
            document,
            document_referrer,
            committed_policies,
            clock,
            document_epoch_ms: epoch,
            site: url.clone(),
            local_storage_pool: pool,
            renderer_source_html,
            renderer_generation: if renderer_only { 1 } else { 0 },
        })
    }

    pub fn document(&self) -> &Document {
        &self.document
    }

    pub fn document_mut(&mut self) -> &mut Document {
        &mut self.document
    }

    pub fn loader(&self) -> &dyn ResourceLoader {
        self.loader.as_ref()
    }

    pub fn loader_arc(&self) -> Arc<dyn ResourceLoader> {
        self.loader.clone()
    }

    pub fn hsts_cache(&self) -> crate::hsts_network::HstsCacheRef {
        self.navigation.hsts_cache()
    }

    pub fn clock(&self) -> Rc<dyn Clock> {
        self.clock.clone()
    }

    pub fn renderer_source_html(&self) -> Option<&str> {
        self.renderer_source_html.as_deref()
    }

    /// COEP state parsed from the final response that committed this document.
    pub fn document_policy_container(&self) -> &DocumentPolicyContainer {
        &self.committed_policies.coep
    }

    /// Integrity-Policy state parsed from the final response that committed this document.
    pub fn integrity_policy_container(&self) -> &IntegrityPolicyContainer {
        &self.committed_policies.integrity
    }

    /// True when the committed document's enforced `Content-Security-Policy`
    /// `sandbox` directive requires an opaque storage origin.
    pub fn storage_opaque(&self) -> bool {
        self.committed_policies.storage_opaque
    }

    /// Shared active-document Reporting API coordinator for Broker-mediated
    /// subresource violations.
    pub fn reporting_coordinator_handle(&self) -> Rc<RefCell<ReportingCoordinator>> {
        self.reporting_coordinator.clone()
    }

    /// Number of old-document coordinators currently retained for delivery.
    pub fn retired_reporting_coordinator_count(&self) -> usize {
        self.retired_reporting_coordinators.len()
    }

    /// Total report records discarded to enforce the session-wide retention cap.
    pub fn discarded_reporting_report_count(&self) -> usize {
        self.discarded_reporting_reports
    }

    fn allocate_reporting_coordinator(
        &mut self,
        endpoints: ReportingEndpoints,
    ) -> Rc<RefCell<ReportingCoordinator>> {
        let namespace = self.next_reporting_namespace;
        self.next_reporting_namespace = self.next_reporting_namespace.saturating_add(1);
        let id_base =
            REPORTING_FETCH_ID_BASE | namespace.saturating_mul(REPORTING_FETCH_ID_NAMESPACE_SIZE);
        Rc::new(RefCell::new(
            ReportingCoordinator::with_id_base(endpoints, ReportingRetryPolicy::default(), id_base)
                .with_clock(self.clock.clone()),
        ))
    }

    fn rotate_reporting_coordinator(&mut self, endpoints: ReportingEndpoints) {
        let replacement = self.allocate_reporting_coordinator(endpoints);
        let previous = std::mem::replace(&mut self.reporting_coordinator, replacement);
        if previous.borrow().is_idle() {
            return;
        }

        // Per-document limits are not enough: rapid navigation can otherwise
        // retain an unbounded number of old coordinators and their network work.
        // Evict the oldest coordinator before retaining another one, cancelling
        // dispatched IDs and dropping pending/retry reports as one bounded unit.
        if self.retired_reporting_coordinators.len() >= MAX_RETIRED_REPORTING_COORDINATORS {
            let oldest = self.retired_reporting_coordinators.remove(0);
            let discarded = oldest.borrow_mut().discard_all(self.network.as_ref());
            self.discarded_reporting_reports =
                self.discarded_reporting_reports.saturating_add(discarded);
        }
        self.retired_reporting_coordinators.push(previous);
    }

    /// Process browser-owned report completions, queue due retries and dispatch
    /// deliveries. Report completions are isolated from page Fetch completions.
    pub fn pump_reporting(&mut self) {
        let now_ms = self.clock.now_ms().max(0.0) as u64;
        let mut unhandled = self.reporting_network.take_reporting_completions();

        for coordinator in self
            .retired_reporting_coordinators
            .iter()
            .chain(std::iter::once(&self.reporting_coordinator))
        {
            let (_, remaining, _) = coordinator
                .borrow_mut()
                .process_completions(unhandled, now_ms);
            unhandled = remaining;
        }
        // Only the reporting namespace enters this path; unowned retired
        // reporting completions are not page reservations.
        debug_assert!(unhandled.iter().all(|c| is_reporting_fetch_id(c.id)));

        for coordinator in self
            .retired_reporting_coordinators
            .iter()
            .chain(std::iter::once(&self.reporting_coordinator))
        {
            let mut coordinator = coordinator.borrow_mut();
            coordinator.flush_pending_reports_at(now_ms, REPORTING_USER_AGENT);
            coordinator.queue_ready_retries(now_ms, 0, REPORTING_USER_AGENT);
            coordinator.dispatch(self.network.as_ref());
        }

        // Completed old-document coordinators can now be released. A
        // coordinator with an in-flight attempt or delayed retry stays alive.
        self.retired_reporting_coordinators
            .retain(|coordinator| !coordinator.borrow().is_idle());
    }

    /// Renderer-only tabs do not run the shadow Document event loop, so they
    /// explicitly poll the shared backend before driving Reporting API work.
    /// Page Fetch completions arriving during that poll remain buffered for the
    /// next page `poll()` / `tick()` rather than being discarded.
    pub fn pump_reporting_with_poll(&mut self) {
        self.reporting_network.poll_inner();
        self.pump_reporting();
    }

    /// Run a confined Renderer's `fetch()` requests through this session.
    ///
    /// Each admitted request is executed by the committed shadow Document's
    /// Fetch pipeline (committed origin, CORS and its preflight cache, cookie
    /// credentials, HSTS, redirect policy, SRI, C3 admission) with the
    /// Broker's COEP/CORP and Integrity-Policy gates attached, then the shadow
    /// event loop is turned and settled requests are queued for delivery.
    /// Requests bound to another committed document are rejected, never run.
    pub fn pump_renderer_fetches(
        &mut self,
        host: &mut crate::broker_fetch::RendererFetchHost,
    ) -> usize {
        if !self.is_renderer_only() {
            host.fail_unanswered("TypeError: Failed to fetch: no confined Renderer document");
            return 0;
        }
        if host.document_generation() != self.renderer_generation {
            host.fail_unanswered("TypeError: Failed to fetch: the committed document changed");
            return 0;
        }
        // Synchronize shadow FetchRegistry with any Broker-side aborts
        // (including when all live fetches were aborted and live_count == 0)
        // and propagate cancellations to the network backend immediately.
        self.document.runtime.now_ms = self.now_ms();
        self.document.runtime.abort_requests();
        for id in self.document.runtime.fetches.take_cancellations() {
            self.network.cancel(id);
        }
        if host.admitted_count() > 0 {
            let policy = Rc::new(crate::broker_fetch::BrokerFetchPolicy {
                committed_url: self.document.url.clone(),
                committed_origin: crate::net::Origin::of(&self.document.url),
                policy_container: self.committed_policies.coep.clone(),
                integrity_policy: self.committed_policies.integrity.clone(),
                reporting: Some(self.reporting_coordinator.clone()),
            });
            crate::broker_fetch::start_admitted_renderer_fetches(
                host,
                &mut self.document.runtime,
                &policy,
            );
        }
        if host.live_count() > 0 {
            // The shadow Document has no page scripts; turning its loop only
            // dispatches queued requests and delivers network completions.
            let now = self.now_ms();
            let _ = self.document.run_event_loop(now);
        }
        let collected = host.collect_settled();
        self.pump_reporting();
        collected
    }

    /// Pump Renderer `fetch()` work until nothing is left unanswered, waiting
    /// on the network instead of spinning. `limit` bounds the turns.
    pub fn settle_renderer_fetches(
        &mut self,
        host: &mut crate::broker_fetch::RendererFetchHost,
        limit: usize,
    ) -> usize {
        let mut collected = 0;
        for _ in 0..limit {
            let turn = self.pump_renderer_fetches(host);
            collected += turn;
            if !host.has_unanswered() {
                break;
            }
            if turn == 0
                && !self.network.wait(NETWORK_WAIT)
                && !self.network.is_busy()
                && !self.document.has_pending_network()
            {
                break;
            }
        }
        collected
    }

    /// Whether page content is owned by a confined Renderer rather than the
    /// Broker's shadow Document.
    pub fn is_renderer_only(&self) -> bool {
        self.renderer_source_html.is_some()
    }

    /// Changes only when a new top-level document is committed, including
    /// reloads of the same URL. Same-document fragment changes keep identity.
    pub fn renderer_generation(&self) -> u64 {
        self.renderer_generation
    }

    pub fn site(&self) -> &Url {
        &self.site
    }

    /// Shared cookie storage for this browser session.
    pub fn cookie_jar(&self) -> CookieJarRef {
        self.cookie_jar.clone()
    }

    /// The URL on screen, including any fragment the user navigated to.
    pub fn url(&self) -> &Url {
        &self.history[self.index]
    }

    pub fn history(&self) -> &[Url] {
        &self.history
    }

    pub fn history_index(&self) -> usize {
        self.index
    }

    pub fn can_go_back(&self) -> bool {
        self.index > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.index + 1 < self.history.len()
    }

    /// Fetch and construct one top-level HTML document through session policy.
    fn load_navigation_document(
        &self,
        url: &Url,
        method: Method,
    ) -> Result<
        (
            Document,
            Url,
            DocumentReferrerContext,
            Option<String>,
            CommittedDocumentPolicies,
        ),
        LoadError,
    > {
        // HSTS runs before cookie selection. SameSite is schemeful, so classify
        // the target that will actually be dispatched rather than the authored
        // pre-upgrade HTTP spelling.
        let effective_target = self.navigation.effective_url(url);
        let context = top_level_context(&self.document.url, &effective_target, method);
        let response = self
            .navigation
            .get(url, context)
            .map_err(|error| load_error_from_fetch(url, error))?;
        if !response.ok() {
            return Err(LoadError::HttpStatus {
                url: response.url.to_string(),
                status: response.status,
            });
        }

        let document_referrer = committed_referrer_context_from_response(&response);
        let committed_policies = CommittedDocumentPolicies::from_response(&response);
        let final_url = response.url.clone();
        let storage = self.storage_for_url(&final_url);
        let renderer_source_html = self
            .renderer_source_html
            .as_ref()
            .map(|_| String::from_utf8_lossy(&response.body).into_owned());
        let document = if renderer_source_html.is_some() {
            let mut empty = Document::from_html_in_site(
                "",
                &final_url,
                self.loader.as_ref(),
                Some(storage),
                Some(&self.site),
            );
            empty.runtime.cookie_jar = self.cookie_jar.clone();
            empty
        } else {
            Document::from_response_with_session_subresources_in_site(
                &response,
                &self.navigation,
                Some(storage),
                Some(self.cookie_jar.clone()),
                Some(&self.site),
            )
        };
        Ok((
            document,
            final_url,
            document_referrer,
            renderer_source_html,
            committed_policies,
        ))
    }

    /// Fetch and construct one document from an activated HTML hyperlink.
    ///
    /// Unlike ordinary programmatic navigation, this path carries the
    /// activated element's referrer controls into the first request and keeps
    /// the resulting redirect state alive across every hop. The committed
    /// document still derives its own fresh policy from the final response and
    /// parser-time metadata.
    fn load_hyperlink_document(
        &self,
        activation: &HyperlinkActivation,
    ) -> Result<
        (
            Document,
            Url,
            DocumentReferrerContext,
            Option<String>,
            CommittedDocumentPolicies,
        ),
        LoadError,
    > {
        let effective_target = self.navigation.effective_url(&activation.url);
        let context = top_level_context(&self.document.url, &effective_target, Method::Get);
        let request = FetchRequest::get(activation.url.clone());
        let (response, _) = self
            .document_referrer
            .fetch_hyperlink_navigation(
                &self.navigation,
                &request,
                context,
                activation.referrerpolicy.as_deref(),
                activation.rel.as_deref(),
            )
            .map_err(|error| load_error_from_fetch(&activation.url, error))?;
        if !response.ok() {
            return Err(LoadError::HttpStatus {
                url: response.url.to_string(),
                status: response.status,
            });
        }

        let document_referrer = committed_referrer_context_from_response(&response);
        let committed_policies = CommittedDocumentPolicies::from_response(&response);
        let final_url = response.url.clone();
        let storage = self.storage_for_url(&final_url);
        let renderer_source_html = self
            .renderer_source_html
            .as_ref()
            .map(|_| String::from_utf8_lossy(&response.body).into_owned());
        let document = if renderer_source_html.is_some() {
            let mut empty = Document::from_html_in_site(
                "",
                &final_url,
                self.loader.as_ref(),
                Some(storage),
                Some(&self.site),
            );
            empty.runtime.cookie_jar = self.cookie_jar.clone();
            empty
        } else {
            Document::from_response_with_session_subresources_in_site(
                &response,
                &self.navigation,
                Some(storage),
                Some(self.cookie_jar.clone()),
                Some(&self.site),
            )
        };
        Ok((
            document,
            final_url,
            document_referrer,
            renderer_source_html,
            committed_policies,
        ))
    }

    /// Navigate to `url`, pushing a history entry.
    ///
    /// A URL that differs only by fragment does not refetch the document, the
    /// same way a real browser jumps within the current page.
    pub fn navigate(&mut self, url: &Url) -> Result<(), LoadError> {
        let history_url = if !url.same_document(self.url()) {
            let (document, final_url, document_referrer, renderer_source_html, committed_policies) =
                self.load_navigation_document(url, Method::Get)?;
            self.replace_document(
                document,
                document_referrer,
                renderer_source_html,
                committed_policies,
            );
            final_url
        } else {
            url.clone()
        };
        self.history.truncate(self.index + 1);
        self.history.push(history_url);
        self.index = self.history.len() - 1;
        Ok(())
    }

    /// Resolve `href` against the current document and navigate to it.
    pub fn follow_link(&mut self, href: &str) -> Result<(), LoadError> {
        let url = self
            .document
            .resolve(href)
            .ok_or_else(|| LoadError::InvalidUrl(href.to_string()))?;
        self.navigate(&url)
    }

    /// Navigate an activated link using policy metadata supplied by the
    /// Renderer after its click handlers have run.
    pub fn follow_link_with_policy(
        &mut self,
        url: &Url,
        referrerpolicy: Option<String>,
        rel: Option<String>,
    ) -> Result<(), LoadError> {
        let activation = HyperlinkActivation {
            url: url.clone(),
            referrerpolicy,
            rel,
        };
        self.navigate_hyperlink(&activation)
    }

    /// Snapshot the live `<a>` default-action state after click listeners ran.
    ///
    /// This deliberately mirrors `Document::link_at`'s ancestor walk, but also
    /// retains the element-only policy inputs Browser needs to dispatch the
    /// navigation correctly. Reading after event dispatch means authored code
    /// may still change `href`, `referrerpolicy`, or `rel` before the default
    /// action is selected.
    fn hyperlink_at(&self, path: &[usize]) -> Option<HyperlinkActivation> {
        for ancestor in crate::script::dom_api::ancestor_paths(path) {
            let node = crate::script::dom_api::node_at(&self.document.dom, &ancestor)?;
            let Some(element) = node.as_element() else {
                continue;
            };
            if element.tag_name != "a" {
                continue;
            }
            let href = element.get_attr("href")?;
            let url = self.document.resolve(href)?;
            return Some(HyperlinkActivation {
                url,
                referrerpolicy: element
                    .get_attr("referrerpolicy")
                    .map(|value| value.to_string()),
                rel: element.get_attr("rel").map(|value| value.to_string()),
            });
        }
        None
    }

    /// Perform one hyperlink default action while preserving ordinary history
    /// and same-document fragment semantics.
    fn navigate_hyperlink(&mut self, activation: &HyperlinkActivation) -> Result<(), LoadError> {
        let history_url = if !activation.url.same_document(self.url()) {
            let (document, final_url, document_referrer, renderer_source_html, committed_policies) =
                self.load_hyperlink_document(activation)?;
            self.replace_document(
                document,
                document_referrer,
                renderer_source_html,
                committed_policies,
            );
            final_url
        } else {
            activation.url.clone()
        };
        self.history.truncate(self.index + 1);
        self.history.push(history_url);
        self.index = self.history.len() - 1;
        Ok(())
    }

    /// Reload the current entry from its source.
    pub fn reload(&mut self) -> Result<(), LoadError> {
        let url = self.url().clone();
        let (document, _final_url, document_referrer, renderer_source_html, committed_policies) =
            self.load_navigation_document(&url, Method::Get)?;
        self.replace_document(
            document,
            document_referrer,
            renderer_source_html,
            committed_policies,
        );
        Ok(())
    }

    /// Start an asynchronous non-blocking navigation to `url`.
    ///
    /// Returns `Ok(None)` when `url` differs from the active URL only by
    /// fragment (committed immediately into history without spawning a worker),
    /// or `Ok(Some(state))` when a background hop thread has been dispatched.
    pub fn begin_async_navigate(
        &mut self,
        url: &Url,
        nav_id: u64,
    ) -> Result<Option<AsyncNavigationState>, LoadError> {
        if url.same_document(self.url()) {
            self.history.truncate(self.index + 1);
            self.history.push(url.clone());
            self.index = self.history.len() - 1;
            return Ok(None);
        }
        Ok(Some(self.start_async_hop_request(url, false, nav_id)))
    }

    /// Start an asynchronous non-blocking reload of the current history entry.
    pub fn begin_async_reload(&self, nav_id: u64) -> AsyncNavigationState {
        let url = self.url().clone();
        self.start_async_hop_request(&url, true, nav_id)
    }

    fn start_async_hop_request(
        &self,
        url: &Url,
        is_reload: bool,
        nav_id: u64,
    ) -> AsyncNavigationState {
        let effective_target = self.navigation.effective_url(url);
        let hop_context = top_level_context(&self.document.url, &effective_target, Method::Get);
        let raw_req = FetchRequest::get(effective_target);
        let current_request = self.navigation.prepare_request_hop(&raw_req, hop_context);
        let rx = AsyncNavigationState::spawn_hop(
            self.navigation.loader().clone(),
            current_request.clone(),
        );
        AsyncNavigationState {
            id: nav_id,
            target_url: url.clone(),
            is_reload,
            planner: crate::redirect_policy::RedirectPlanner::default(),
            hop_context,
            current_request,
            rx,
        }
    }

    /// Non-blocking poll of an in-flight [`AsyncNavigationState`].
    ///
    /// Drives redirect hops through `NavigationNetwork` on the Broker/UI thread
    /// without ever blocking the event loop on socket I/O.
    pub fn poll_async_navigate(&mut self, state: &mut AsyncNavigationState) -> AsyncNavOutcome {
        let Some(hop_result) = state.try_recv_hop() else {
            return AsyncNavOutcome::Pending;
        };

        let mut response = match hop_result {
            Ok(resp) => resp,
            Err(err) => {
                return AsyncNavOutcome::Failed {
                    url: state.target_url.clone(),
                    error: load_error_from_fetch(&state.target_url, err),
                };
            }
        };

        self.navigation.absorb_response_hop(&mut response);

        match state
            .planner
            .next_request(&state.current_request, &response)
        {
            Ok(Some(mut next)) => {
                let next_effective = self.navigation.effective_url(&next.url);
                let chain_same_site = state.hop_context.same_site
                    && conservative_same_site_url(&state.current_request.url, &next_effective);
                next.url = next_effective;
                let next_ctx = SameSiteRequestContext::new(
                    chain_same_site,
                    state.hop_context.top_level_navigation,
                    next.method,
                );
                let effective = self.navigation.prepare_request_hop(&next, next_ctx);
                state.hop_context = next_ctx;
                state.current_request = effective.clone();
                state.rx =
                    AsyncNavigationState::spawn_hop(self.navigation.loader().clone(), effective);
                AsyncNavOutcome::Pending
            }
            Ok(None) => {
                if !response.ok() {
                    return AsyncNavOutcome::Failed {
                        url: state.target_url.clone(),
                        error: LoadError::HttpStatus {
                            url: response.url.to_string(),
                            status: response.status,
                        },
                    };
                }
                if state.planner.followed() > 0 {
                    response.redirected = true;
                }
                let document_referrer = committed_referrer_context_from_response(&response);
                let committed_policies = CommittedDocumentPolicies::from_response(&response);
                let final_url = response.url.clone();
                let storage = self.storage_for_url(&final_url);
                let renderer_source_html = self
                    .renderer_source_html
                    .as_ref()
                    .map(|_| String::from_utf8_lossy(&response.body).into_owned());
                let document = if renderer_source_html.is_some() {
                    let mut empty = Document::from_html_in_site(
                        "",
                        &final_url,
                        self.loader.as_ref(),
                        Some(storage),
                        Some(&self.site),
                    );
                    empty.runtime.cookie_jar = self.cookie_jar.clone();
                    empty
                } else {
                    Document::from_response_with_session_subresources_in_site(
                        &response,
                        &self.navigation,
                        Some(storage),
                        Some(self.cookie_jar.clone()),
                        Some(&self.site),
                    )
                };
                self.replace_document(
                    document,
                    document_referrer,
                    renderer_source_html,
                    committed_policies,
                );
                if !state.is_reload {
                    self.history.truncate(self.index + 1);
                    self.history.push(final_url.clone());
                    self.index = self.history.len() - 1;
                }
                AsyncNavOutcome::Committed(final_url)
            }
            Err(redir_err) => {
                let error = match redir_err {
                    crate::redirect_policy::RedirectError::InvalidLocation(l) => {
                        LoadError::InvalidUrl(l)
                    }
                    crate::redirect_policy::RedirectError::UnsupportedScheme(s) => {
                        LoadError::UnsupportedScheme(s)
                    }
                    crate::redirect_policy::RedirectError::TooManyRedirects(u) => {
                        LoadError::TooManyRedirects(u)
                    }
                };
                AsyncNavOutcome::Failed {
                    url: state.target_url.clone(),
                    error,
                }
            }
        }
    }

    /// Put a freshly loaded document and its committed policy on screen.
    ///
    /// The outgoing document — and with it every timer, interval and
    /// animation-frame callback its scripts registered — is dropped here, so a
    /// page that has been navigated away from cannot keep running.
    fn replace_document(
        &mut self,
        mut document: Document,
        document_referrer: DocumentReferrerContext,
        renderer_source_html: Option<String>,
        committed_policies: CommittedDocumentPolicies,
    ) {
        // Cancelling first drops the outgoing page's fetch registry, and with
        // it every pending promise: an answer that arrives afterwards has
        // nothing left to settle and is discarded.
        self.document.cancel_all_tasks();
        // Internal navigation paths inject the jar before bootstrap scripts.
        // Reassert the invariant here as well for any future replacement path
        // that hands Browser an already-built Document.
        document.runtime.cookie_jar = self.cookie_jar.clone();
        document.runtime.fetches.clamp_limit(MAX_IN_FLIGHT_FETCHES);
        if let Some(counter) = page_fetch_id_counter_for_jar(&self.cookie_jar) {
            document.runtime.fetches.bind_id_counter(counter);
        }
        document.set_network(self.network.clone());
        self.document = document;
        self.document_referrer = document_referrer;
        self.rotate_reporting_coordinator(committed_policies.reporting_endpoints.clone());
        self.committed_policies = committed_policies;
        self.renderer_source_html = renderer_source_html;
        if self.renderer_source_html.is_some() {
            self.renderer_generation = self.renderer_generation.wrapping_add(1);
        }
        self.document_epoch_ms = self.clock.now_ms();
    }

    /// Step back in history. Returns false at the start of the session.
    pub fn back(&mut self) -> bool {
        if !self.can_go_back() {
            return false;
        }
        self.index -= 1;
        self.restore_current_entry();
        true
    }

    /// Step forward in history. Returns false at the most recent entry.
    pub fn forward(&mut self) -> bool {
        if !self.can_go_forward() {
            return false;
        }
        self.index += 1;
        self.restore_current_entry();
        true
    }

    /// Reload the entry at the current index (no back/forward cache, so a
    /// revisited page starts fresh).
    fn restore_current_entry(&mut self) {
        let url = self.history[self.index].clone();
        if url.same_document(&self.document.url) {
            return;
        }
        match self.load_navigation_document(&url, Method::Get) {
            Ok((
                document,
                _final_url,
                document_referrer,
                renderer_source_html,
                committed_policies,
            )) => self.replace_document(
                document,
                document_referrer,
                renderer_source_html,
                committed_policies,
            ),
            Err(error) => self.document.diagnostics.push(crate::document::Diagnostic {
                url: url.to_string(),
                message: error.to_string(),
            }),
        }
    }

    /// Deliver a click at a DOM node: scripts first, then link activation.
    ///
    /// A handler that calls `preventDefault()` suppresses the navigation, as
    /// in a real browser.
    pub fn click_node(&mut self, path: &NodePath) -> ClickOutcome {
        // Focus moves on press, before the click event — that is the order a
        // handler sees when it reads `document.activeElement`.
        self.document.focus_from_click(path);

        let outcome = {
            let document = &mut self.document;
            document
                .runtime
                .dispatch_event(&mut document.dom, path, "click")
        };
        let submitted = self.document.apply_pending_actions();
        // A listener is a task like any other, so its microtasks run now
        // rather than waiting for the next turn of the loop: a promise
        // resolved in a click handler settles before the click returns.
        self.document.run_microtask_checkpoint();
        // Handlers may have added images or rewritten the page. Keep those
        // loads above the same CORS/credential boundary as parser-time images,
        // using the exact policy frozen when this document was committed.
        if outcome.dispatched {
            let referrer = self.document_referrer.clone();
            self.document
                .refresh_images_with_committed_referrer(&self.navigation, &referrer);
        }
        if let Some(submission) = submitted {
            // `form.submit()` is the programmatic path: by design it bypasses
            // interactive constraint validation as well as the submit event.
            return self.perform_submission(submission);
        }

        if outcome.default_prevented {
            return ClickOutcome::Script;
        }

        // Preserve the activated submitter through validation and the form's
        // submit event. A submit listener may edit values or override
        // attributes, so the final Submission is rebuilt from the live DOM
        // after activation rather than trusting Document's no-submitter one.
        let submit_context = self.submitter_for_activation(path);
        if let Some((form_path, submitter_path)) = submit_context.as_ref() {
            let skips_validation = forms::submission_skips_validation(
                &self.document.dom,
                form_path,
                Some(submitter_path),
            );
            if !skips_validation && !self.report_constraint_violations(form_path) {
                return ClickOutcome::Script;
            }
        }

        // Default action: activate the control, then follow a link.
        if let PageAction::Submit(fallback) = self.document.activate(path) {
            let submission = submit_context
                .and_then(|(form_path, submitter_path)| {
                    forms::prepare_submission_with_submitter(
                        &self.document.dom,
                        &form_path,
                        Some(&submitter_path),
                        &self.document.base_url,
                    )
                })
                .unwrap_or(fallback);
            return self.perform_submission(submission);
        }
        match self.hyperlink_at(path) {
            Some(activation) => {
                let url = activation.url.clone();
                match self.navigate_hyperlink(&activation) {
                    Ok(()) => ClickOutcome::Navigated(url),
                    Err(error) => ClickOutcome::NavigationFailed { url, error },
                }
            }
            None if outcome.dispatched => ClickOutcome::Script,
            None => ClickOutcome::Ignored,
        }
    }

    // ── Event loop ────────────────────────────────────────────────────────

    /// Loop time, in milliseconds since the current document was loaded.
    pub fn now_ms(&self) -> f64 {
        (self.clock.now_ms() - self.document_epoch_ms).max(0.0)
    }

    /// Run one turn of the event loop at the current time.
    ///
    /// This is step 3–4 of a frame: due timers, then animation-frame
    /// callbacks. The caller renders afterwards, so anything a callback
    /// changed is in the next paint. Dynamic element subresources created by
    /// the turn (including its microtasks) are activated before that paint as
    /// long as the turn did not already request a top-level navigation.
    pub fn tick(&mut self) -> LoopReport {
        let now = self.now_ms();
        let mut report = self.document.run_event_loop(now);
        if let Some(submission) = report.submission.take() {
            // A callback called `form.submit()`; carry it out like any other.
            // Do not start old-document subresources immediately before
            // replacing that document.
            self.perform_submission(submission);
        } else {
            let referrer = self.document_referrer.clone();
            self.document
                .refresh_images_with_committed_referrer(&self.navigation, &referrer);
        }
        self.pump_reporting();
        report
    }

    /// Move a manual clock forward and run a turn.
    ///
    /// With the real clock this simply ticks — time advances on its own.
    pub fn advance_time(&mut self, delta: Duration) -> LoopReport {
        self.clock.advance_ms(delta.as_secs_f64() * 1000.0);
        self.tick()
    }

    /// Advance in fixed steps, running a turn after each one.
    ///
    /// Timers only fire when the loop actually runs, so stepping is how a test
    /// gives an interval the chances to fire that a real frame cadence would.
    pub fn advance_time_in_steps(&mut self, total: Duration, step: Duration) -> LoopReport {
        let mut combined = LoopReport::default();
        let step_ms = step.as_secs_f64().max(0.001) * 1000.0;
        let mut remaining = total.as_secs_f64() * 1000.0;
        while remaining > 0.0 {
            let slice = step_ms.min(remaining);
            let report = self.advance_time(Duration::from_secs_f64(slice / 1000.0));
            combined.timers_run += report.timers_run;
            combined.frames_run += report.frames_run;
            combined.network_completions += report.network_completions;
            combined.requests_sent += report.requests_sent;
            remaining -= slice;
        }
        combined
    }

    /// When the page next needs a turn, in milliseconds from now.
    ///
    /// `Some(0)` means "right away", `None` means the page is idle and the
    /// driver can block on input instead of spinning.
    pub fn next_wakeup_in_ms(&self) -> Option<f64> {
        let now = self.now_ms();
        let page_wakeup = self
            .document
            .next_wakeup_ms()
            .map(|deadline| (deadline - now).max(0.0));

        let coordinators = self
            .retired_reporting_coordinators
            .iter()
            .chain(std::iter::once(&self.reporting_coordinator));
        let pending_reports = coordinators
            .clone()
            .any(|coordinator| coordinator.borrow().has_pending_reports());
        let session_now = self.clock.now_ms().max(0.0) as u64;
        let reporting_wakeup = if pending_reports {
            Some(0.0)
        } else {
            coordinators
                .filter_map(|coordinator| coordinator.borrow().next_retry_at_ms())
                .min()
                .map(|deadline| deadline.saturating_sub(session_now) as f64)
        };

        match (page_wakeup, reporting_wakeup) {
            (Some(page), Some(reporting)) => Some(page.min(reporting)),
            (Some(page), None) => Some(page),
            (None, Some(reporting)) => Some(reporting),
            (None, None) => None,
        }
    }

    /// True while the page has timers, frame callbacks or requests outstanding.
    pub fn has_pending_tasks(&self) -> bool {
        self.document.has_pending_tasks()
            || !self.reporting_coordinator.borrow().is_idle()
            || self
                .retired_reporting_coordinators
                .iter()
                .any(|coordinator| !coordinator.borrow().is_idle())
    }

    /// Cancel a document-owned Fetch request. The shared policy backend is
    /// intentionally not exposed: arbitrary IDs or polling would bypass
    /// page/reporting ownership and could steal another owner's completion.
    pub fn cancel_page_fetch(&mut self, id: FetchId) -> bool {
        if is_reporting_fetch_id(id) {
            return false;
        }
        self.document.cancel_page_fetch(id)
    }

    /// Drain page Fetch work and currently-dispatchable Reporting API deliveries.
    ///
    /// A request needs one turn to be sent and another to be collected, and
    /// its reactions may start more work, so a caller that just wants the
    /// network to settle would otherwise have to guess how many ticks to run.
    /// Future backoff retries remain scheduled for the normal event loop.
    ///
    /// When a turn finds nothing to do but something is still in flight, this
    /// blocks on the network rather than spinning — the same thing an idle
    /// event loop does, and the reason a socket-backed fetch does not need a
    /// sleep to be waited for. `limit` bounds the number of turns, so a page
    /// that fetches in a loop cannot hang a driver.
    pub fn settle_network(&mut self, limit: usize) -> LoopReport {
        self.pump_reporting();
        let mut combined = LoopReport::default();
        for _ in 0..limit {
            if !self.document.has_pending_network() && !self.has_pending_reporting_transport() {
                break;
            }
            let report = self.tick();
            let idle = !report.did_work() && report.requests_sent == 0;
            combined.timers_run += report.timers_run;
            combined.frames_run += report.frames_run;
            combined.network_completions += report.network_completions;
            combined.requests_sent += report.requests_sent;

            if idle
                && (self.document.has_pending_network() || self.has_pending_reporting_transport())
            {
                // Nothing to run and an answer still owed: wait for it. A wait
                // that times out only means "not yet" — a slow connection can
                // take several. It is a backend with no work in progress that
                // is never going to deliver, and only then is turning the loop
                // again pointless.
                if !self.network.wait(NETWORK_WAIT) && !self.network.is_busy() {
                    break;
                }
            }
        }
        combined
    }

    fn has_pending_reporting_transport(&self) -> bool {
        self.retired_reporting_coordinators
            .iter()
            .chain(std::iter::once(&self.reporting_coordinator))
            .any(|coordinator| {
                let coordinator = coordinator.borrow();
                coordinator.has_pending_reports() || coordinator.in_flight_len() > 0
            })
    }

    // ── Keyboard ──────────────────────────────────────────────────────────

    /// Deliver a key press to the focused element, performing whatever default
    /// action survives the `keydown` listeners.
    pub fn key_down(&mut self, event: &KeyEvent) -> ClickOutcome {
        // Single-line Enter submission needs validation *before* the submit
        // event, so Browser owns this default action instead of asking
        // Document::key_down to combine both steps. Every other key stays on
        // the normal Document path.
        if let Some((target, form_path, submitter)) = self.implicit_submission_context(event) {
            return self.perform_implicit_key_submission(event, target, form_path, submitter);
        }

        let action = self.document.key_down(event);
        self.after_document_action(action)
    }

    /// Deliver the matching release.
    pub fn key_up(&mut self, event: &KeyEvent) {
        self.document.key_up(event);
        self.document.apply_pending_actions();
    }

    /// Deliver a key press without releasing it, also returning whether a
    /// `keydown` listener called `preventDefault()`.
    pub fn key_down_with_default_check(&mut self, event: &KeyEvent) -> (ClickOutcome, bool) {
        if let Some((target, form_path, submitter)) = self.implicit_submission_context(event) {
            return (
                self.perform_implicit_key_submission(event, target, form_path, submitter),
                false,
            );
        }

        let (action, prevented) = self.document.key_down_outcome(event);
        (self.after_document_action(action), prevented)
    }

    /// A complete press and release.
    pub fn press_key(&mut self, event: &KeyEvent) -> ClickOutcome {
        self.press_key_with_default_check(event).0
    }

    /// Like [`Browser::press_key`], also returning whether `keydown` called
    /// `preventDefault()`.
    pub fn press_key_with_default_check(&mut self, event: &KeyEvent) -> (ClickOutcome, bool) {
        let (outcome, prevented) = self.key_down_with_default_check(event);
        // A navigation replaced the document; the release belongs to the old one.
        if !matches!(outcome, ClickOutcome::Navigated(_)) {
            self.key_up(event);
        }
        (outcome, prevented)
    }

    /// Type a string into the focused control, one key at a time.
    pub fn type_text(&mut self, text: &str) {
        for character in text.chars() {
            self.press_key(&KeyEvent::character(character));
        }
    }

    /// Submit a form as if its submit button had been pressed.
    pub fn submit_form(&mut self, form_path: &NodePath) -> ClickOutcome {
        let skips_validation =
            forms::submission_skips_validation(&self.document.dom, form_path, None);
        if !skips_validation && !self.report_constraint_violations(form_path) {
            return ClickOutcome::Script;
        }
        let action = self.document.submit_form(form_path);
        self.after_document_action(action)
    }

    /// Carry out a form submission prepared inside the confined Renderer.
    ///
    /// The Renderer owns the form DOM and successful-control calculation; the
    /// Broker still owns network dispatch, cookies, redirects and document commit.
    pub fn submit_renderer_form(&mut self, submission: Submission) -> ClickOutcome {
        self.perform_submission(submission)
    }

    /// Carry out whatever the document asked the session to do.
    fn after_document_action(&mut self, action: PageAction) -> ClickOutcome {
        match action {
            PageAction::None => {
                if let Some(submission) = self.document.apply_pending_actions() {
                    // Pending submissions are `form.submit()` and therefore
                    // deliberately bypass interactive validation.
                    return self.perform_submission(submission);
                }
                ClickOutcome::Script
            }
            PageAction::Submit(submission) => self.perform_submission(submission),
        }
    }

    /// Return the owning form and the actual submit control for a click.
    fn submitter_for_activation(&self, target: &[usize]) -> Option<(NodePath, NodePath)> {
        let element = crate::script::dom_api::node_at(&self.document.dom, target)?.as_element()?;
        if !forms::is_submit_control(element) {
            return None;
        }
        let form = forms::owning_form(&self.document.dom, target)?;
        Some((form, target.to_vec()))
    }

    /// Recognise the Enter default action that performs implicit form submit.
    fn implicit_submission_context(
        &self,
        event: &KeyEvent,
    ) -> Option<(NodePath, NodePath, Option<NodePath>)> {
        if event.key != Key::Enter {
            return None;
        }
        let target = self.document.focused_path()?;
        let element = crate::script::dom_api::node_at(&self.document.dom, &target)?.as_element()?;
        if element.tag_name != "input" || !element.is_text_entry() {
            return None;
        }
        let form = forms::owning_form(&self.document.dom, &target)?;
        if !forms::allows_implicit_submission(&self.document.dom, &form) {
            return None;
        }
        let submitter = forms::implicit_submitter(&self.document.dom, &form);
        Some((target, form, submitter))
    }

    /// Run the Enter submission default action in standards order:
    /// keydown → validation → submit → navigation.
    fn perform_implicit_key_submission(
        &mut self,
        event: &KeyEvent,
        target: NodePath,
        form_path: NodePath,
        submitter: Option<NodePath>,
    ) -> ClickOutcome {
        let key_outcome = {
            let document = &mut self.document;
            document.runtime.dispatch_event_init(
                &mut document.dom,
                &target,
                "keydown",
                browser_key_event_init(event),
            )
        };
        let requested = self.document.apply_pending_actions();
        self.document.run_microtask_checkpoint();
        if let Some(submission) = requested {
            // A key listener explicitly called `form.submit()`; that API is
            // programmatic and bypasses interactive validation.
            return self.perform_submission(submission);
        }
        if key_outcome.default_prevented {
            return ClickOutcome::Script;
        }

        let skips_validation = forms::submission_skips_validation(
            &self.document.dom,
            &form_path,
            submitter.as_deref(),
        );
        if !skips_validation && !self.report_constraint_violations(&form_path) {
            return ClickOutcome::Script;
        }

        let submit_outcome = {
            let document = &mut self.document;
            document.runtime.dispatch_event_init(
                &mut document.dom,
                &form_path,
                "submit",
                EventInit::bubbling(),
            )
        };
        let requested = self.document.apply_pending_actions();
        self.document.run_microtask_checkpoint();
        if let Some(submission) = requested {
            return self.perform_submission(submission);
        }
        if submit_outcome.default_prevented {
            return ClickOutcome::Script;
        }

        match forms::prepare_submission_with_submitter(
            &self.document.dom,
            &form_path,
            submitter.as_deref(),
            &self.document.base_url,
        ) {
            Some(submission) => self.perform_submission(submission),
            None => ClickOutcome::Script,
        }
    }

    /// Run interactive constraint validation for `form_path`.
    ///
    /// `invalid` does not bubble. Every failing control receives it in document
    /// order, then the first invalid control receives focus. Returning `false`
    /// tells the caller to suppress the submission's default action.
    fn report_constraint_violations(&mut self, form_path: &[usize]) -> bool {
        let invalid = validation::invalid_controls(&self.document.dom, form_path);
        if invalid.is_empty() {
            return true;
        }

        for path in &invalid {
            let document = &mut self.document;
            document.runtime.dispatch_event_init(
                &mut document.dom,
                path,
                "invalid",
                EventInit::non_bubbling(),
            );
            document.apply_pending_actions();
            document.run_microtask_checkpoint();
        }
        if let Some(first) = invalid.first() {
            self.document.focus_path(first);
        }
        false
    }

    /// Navigate to a prepared form submission.
    fn perform_submission(&mut self, submission: Submission) -> ClickOutcome {
        match submission.method {
            SubmissionMethod::Get => match self.navigate(&submission.url) {
                Ok(()) => ClickOutcome::Navigated(submission.url),
                Err(error) => ClickOutcome::NavigationFailed {
                    url: submission.url,
                    error,
                },
            },
            SubmissionMethod::Post => self.perform_post_submission(submission),
        }
    }

    /// Submit a URL-encoded form body and navigate to the HTML response.
    fn perform_post_submission(&mut self, submission: Submission) -> ClickOutcome {
        let body = encode_form_entries(&submission.entries).into_bytes();
        let mut headers = HeaderMap::new();
        headers.insert_raw(
            "content-type",
            "application/x-www-form-urlencoded; charset=UTF-8",
        );
        let request = FetchRequest::new(submission.url.clone(), Method::Post, headers, Some(body));
        let effective_target = self.navigation.effective_url(&submission.url);
        let context = top_level_context(&self.document.url, &effective_target, Method::Post);

        match self.navigation.fetch(&request, context) {
            Ok(response) if response.ok() => {
                let document_referrer = committed_referrer_context_from_response(&response);
                let committed_policies = CommittedDocumentPolicies::from_response(&response);
                let final_url = response.url.clone();
                let storage = self.storage_for_url(&final_url);
                let renderer_source_html = self
                    .renderer_source_html
                    .as_ref()
                    .map(|_| String::from_utf8_lossy(&response.body).into_owned());
                let document = if renderer_source_html.is_some() {
                    let mut empty = Document::from_html_in_site(
                        "",
                        &final_url,
                        self.loader.as_ref(),
                        Some(storage),
                        Some(&self.site),
                    );
                    empty.runtime.cookie_jar = self.cookie_jar.clone();
                    empty
                } else {
                    Document::from_response_with_session_subresources_in_site(
                        &response,
                        &self.navigation,
                        Some(storage),
                        Some(self.cookie_jar.clone()),
                        Some(&self.site),
                    )
                };
                self.replace_document(
                    document,
                    document_referrer,
                    renderer_source_html,
                    committed_policies,
                );
                self.history.truncate(self.index + 1);
                self.history.push(final_url.clone());
                self.index = self.history.len() - 1;
                ClickOutcome::Navigated(final_url)
            }
            Ok(response) => ClickOutcome::NavigationFailed {
                url: response.url.clone(),
                error: LoadError::HttpStatus {
                    url: response.url.to_string(),
                    status: response.status,
                },
            },
            Err(error) => ClickOutcome::NavigationFailed {
                url: submission.url.clone(),
                error: load_error_from_fetch(&submission.url, error),
            },
        }
    }

    /// Hit-test a point in page coordinates and deliver a click there.
    pub fn click_at(&mut self, x: f32, y: f32, viewport_width: f32) -> ClickOutcome {
        self.click_at_with_shift(x, y, viewport_width, false)
    }

    /// Hit-test a point in page coordinates, place (or with `shift`, extend)
    /// the caret in a text control at `(x, y)`, and deliver a click there.
    pub fn click_at_with_shift(
        &mut self,
        x: f32,
        y: f32,
        viewport_width: f32,
        shift: bool,
    ) -> ClickOutcome {
        match self.document.hit_test(x, y, viewport_width) {
            Some(path) => {
                self.document
                    .place_caret_from_point(&path, x, y, viewport_width, shift);
                self.click_node(&path)
            }
            None => ClickOutcome::Ignored,
        }
    }

    /// Extend a pointer-drag text selection inside the focused text control.
    pub fn drag_selection_to(&mut self, x: f32, y: f32, viewport_width: f32) {
        if let Some(focused) = self.document.focused_path() {
            self.document
                .place_caret_from_point(&focused, x, y, viewport_width, true);
        }
    }

    /// One-line description of the session for a title bar.
    pub fn status_line(&self) -> String {
        let position = format!("{}/{}", self.index + 1, self.history.len());
        match self.document.title() {
            Some(title) => format!("{title} — {} [{position}]", self.url()),
            None => format!("{} [{position}]", self.url()),
        }
    }

    /// Render the current document.
    pub fn render(
        &self,
        width: usize,
        height: usize,
        scroll_y: f32,
        pointer: &PointerState,
    ) -> crate::paint::Canvas {
        self.document.render(width, height, scroll_y, pointer)
    }
}

/// Conservative schemeful-site approximation used until the URL/security layer
/// owns a Public Suffix List. Exact scheme+host equality is never more
/// permissive than real schemeful same-site and therefore cannot expose a
/// Strict/Lax cookie to a broader site than intended. Subdomains that would be
/// same-site under registrable-domain rules are deliberately treated as
/// cross-site for now.
fn conservative_same_site(source: &Url, target: &Url) -> bool {
    source.scheme() == target.scheme() && source.host().eq_ignore_ascii_case(target.host())
}

fn top_level_context(source: &Url, target: &Url, method: Method) -> SameSiteRequestContext {
    SameSiteRequestContext::new(conservative_same_site(source, target), true, method)
}

fn browser_key_event_init(event: &KeyEvent) -> EventInit {
    EventInit::bubbling()
        .with_field("key", JsValue::Str(event.key.key_value()))
        .with_field("code", JsValue::Str(event.key.code_value()))
        .with_field("shiftKey", JsValue::Bool(event.modifiers.shift))
        .with_field("ctrlKey", JsValue::Bool(event.modifiers.ctrl))
        .with_field("altKey", JsValue::Bool(event.modifiers.alt))
}

fn load_error_from_fetch(url: &Url, error: FetchError) -> LoadError {
    match error {
        FetchError::InvalidUrl(text) => LoadError::InvalidUrl(text),
        FetchError::UnsupportedScheme(scheme) => LoadError::UnsupportedScheme(scheme),
        FetchError::TooManyRedirects(target) => LoadError::TooManyRedirects(target),
        other => LoadError::Io {
            url: url.to_string(),
            message: other.to_string(),
        },
    }
}

#[cfg(test)]
mod r3_1_contract_tests {
    use super::*;
    use crate::cookie::CookieJar;
    use crate::eventloop::ManualClock;
    use crate::hsts::HstsCache;
    use crate::net::ManualNetwork;
    use std::collections::BTreeSet;

    fn request() -> FetchRequest {
        FetchRequest::get(Url::parse("https://contract.test/item").unwrap())
    }

    fn policy(inner: Rc<dyn NetworkBackend>) -> ReportingAwareNetwork {
        ReportingAwareNetwork::new(
            inner,
            Rc::new(RefCell::new(CookieJar::new())),
            Rc::new(RefCell::new(HstsCache::new())),
            Rc::new(ManualClock::new()),
            None,
            None,
            None,
        )
    }

    #[test]
    fn c3_31_requests_are_admitted_or_synchronously_refused() {
        let inner = Rc::new(ManualNetwork::new());
        let net = policy(inner.clone());
        for id in 1..=23 {
            assert_eq!(net.start(id, request()), Ok(()));
        }
        assert_eq!(net.active_inner_ids.borrow().len(), 23);
        assert_eq!(net.start(24, request()), Ok(()));
        for id in 25..=31 {
            assert_eq!(
                net.start(id, request()),
                Err(FetchError::TooManyRequests),
                "id {id}"
            );
        }
        assert_eq!(net.active_inner_ids.borrow().len(), 24);
        assert!(matches!(
            net.start(1, request()),
            Err(FetchError::DuplicateRequestId(_))
        ));
        for id in 32..=10_031 {
            assert_eq!(net.start(id, request()), Err(FetchError::TooManyRequests));
        }
        assert_eq!(inner.pending_count(), 24);
        assert_eq!(inner.requests().len(), 24);
        assert!(net.page_completions.borrow().is_empty());
        assert_eq!(inner.complete_all(), 24);
        net.poll_inner();
        assert_eq!(net.active_inner_ids.borrow().len(), 0);
        assert_eq!(net.page_completions.borrow().len(), 24);
        assert_eq!(
            net.start(10_032, request()),
            Err(FetchError::TooManyRequests)
        );
        assert!(matches!(
            net.start(1, request()),
            Err(FetchError::DuplicateRequestId(_))
        ));
        let ids: Vec<_> = net.poll().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, (1..=24).collect::<Vec<_>>());
        assert!(net.poll().is_empty());
        assert_eq!(net.start(10_033, request()), Ok(()));
        net.cancel(10_033);
        net.cancel(10_033);
        assert!(!inner.complete(10_033));
        assert!(net.poll().is_empty());
        assert_eq!(net.start(10_034, request()), Ok(()));
        assert!(inner.complete(10_034));
        assert_eq!(
            net.poll().into_iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![10_034]
        );
        assert!(!net.is_busy());
    }

    #[test]
    fn c3_reporting_reservations_are_separate_and_bounded() {
        let inner = Rc::new(ManualNetwork::new());
        let net = policy(inner.clone());
        // No committed source origin: accepted policy denial is terminal,
        // not dispatched, and occupies its own reporting reservation.
        for i in 0..MAX_BUFFERED_REPORTING_COMPLETIONS as u64 {
            assert_eq!(net.start(REPORTING_FETCH_ID_BASE + i, request()), Ok(()));
        }
        assert_eq!(
            net.start(
                REPORTING_FETCH_ID_BASE + MAX_BUFFERED_REPORTING_COMPLETIONS as u64,
                request()
            ),
            Err(FetchError::TooManyRequests)
        );
        assert!(matches!(
            net.start(REPORTING_FETCH_ID_BASE, request()),
            Err(FetchError::DuplicateRequestId(_))
        ));
        assert_eq!(net.start(1, request()), Ok(()));
        assert!(inner.complete(1));
        assert_eq!(
            net.poll().into_iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![1]
        );
        let reports = net.take_reporting_completions();
        assert_eq!(reports.len(), MAX_BUFFERED_REPORTING_COMPLETIONS);
        assert!(reports
            .iter()
            .all(|c| is_reporting_fetch_id(c.id) && c.result.is_err()));
        assert!(net.take_reporting_completions().is_empty());
    }

    // Deliberately adversarial transport emits cancelled/duplicate/foreign
    // completions, to exercise the outer ownership filter.
    #[derive(Default)]
    struct LateBackend {
        ready: RefCell<Vec<FetchCompletion>>,
    }
    impl NetworkBackend for LateBackend {
        // Deliberately emit a late result despite cancellation in this test.
        fn cancel(&self, _id: FetchId) {}
        fn start(&self, _id: FetchId, _request: FetchRequest) -> Result<(), FetchError> {
            Ok(())
        }
        fn poll(&self) -> Vec<FetchCompletion> {
            std::mem::take(&mut *self.ready.borrow_mut())
        }
    }
    #[test]
    fn c3_late_and_duplicate_completions_do_not_consume_reservations() {
        let inner = Rc::new(LateBackend::default());
        let net = policy(inner.clone());
        net.start(1, request()).unwrap();
        net.cancel(1);
        net.start(2, request()).unwrap();
        for id in [1, 2, 2, 999, REPORTING_FETCH_ID_BASE + 99] {
            inner.ready.borrow_mut().push(FetchCompletion {
                id,
                result: Err(FetchError::Aborted),
            });
        }
        assert_eq!(
            net.poll().into_iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![2]
        );
        assert!(net.take_reporting_completions().is_empty());
        assert!(net.poll().is_empty());
        assert!(net.active_inner_ids.borrow().is_empty());
    }

    #[test]
    fn c3_deterministic_admission_state_machine() {
        let inner = Rc::new(ManualNetwork::new());
        let net = policy(inner.clone());
        let mut active = BTreeSet::new();
        let mut buffered = BTreeSet::new();
        let mut next = 1u64;
        let mut seed = 0x7263_331u64;
        for _ in 0..4900 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            match (seed >> 32) % 8 {
                0..=3 => {
                    let id = next;
                    next += 1;
                    let result = net.start(id, request());
                    if active.len() + buffered.len() == MAX_BUFFERED_PAGE_COMPLETIONS {
                        assert_eq!(result, Err(FetchError::TooManyRequests));
                    } else {
                        assert_eq!(result, Ok(()));
                        active.insert(id);
                    }
                }
                4 => {
                    if let Some(id) = active.iter().next().copied() {
                        assert!(inner.complete(id));
                        net.poll_inner();
                        active.remove(&id);
                        buffered.insert(id);
                    }
                }
                5 => {
                    if let Some(id) = active
                        .iter()
                        .next()
                        .or_else(|| buffered.iter().next())
                        .copied()
                    {
                        net.cancel(id);
                        active.remove(&id);
                        buffered.remove(&id);
                    }
                }
                6 => {
                    let got: Vec<_> = net.poll().into_iter().map(|c| c.id).collect();
                    assert_eq!(got.len(), buffered.len());
                    assert_eq!(got.into_iter().collect::<BTreeSet<_>>(), buffered);
                    buffered.clear();
                }
                _ => {
                    if let Some(id) = active
                        .iter()
                        .next()
                        .or_else(|| buffered.iter().next())
                        .copied()
                    {
                        assert!(matches!(
                            net.start(id, request()),
                            Err(FetchError::DuplicateRequestId(_))
                        ));
                    }
                }
            }
            assert_eq!(
                net.active_inner_ids
                    .borrow()
                    .iter()
                    .copied()
                    .collect::<BTreeSet<_>>(),
                active
            );
            assert_eq!(
                net.page_completions
                    .borrow()
                    .iter()
                    .map(|c| c.id)
                    .collect::<BTreeSet<_>>(),
                buffered
            );
            assert!(active.len() + buffered.len() <= MAX_BUFFERED_PAGE_COMPLETIONS);
            assert_eq!(inner.pending_count(), active.len());
        }
        for id in active {
            assert!(inner.complete(id));
            buffered.insert(id);
        }
        let got: Vec<_> = net.poll().into_iter().map(|c| c.id).collect();
        assert_eq!(got.len(), buffered.len());
        assert_eq!(got.into_iter().collect::<BTreeSet<_>>(), buffered);
        assert!(net.poll().is_empty());
        assert!(!net.is_busy());
    }

    #[test]
    fn csp_sandbox_storage_opaque_parsing() {
        let headers_with = |pairs: &[(&str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.append_raw(k, v);
            }
            h
        };

        // No CSP or unrelated directives do not force opaque storage.
        assert!(!parse_csp_sandbox_storage_opaque(&HeaderMap::new()));
        assert!(!parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "default-src 'self'; script-src 'none'",
        )])));

        // Report-only CSP does not enforce sandbox opacity.
        assert!(!parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy-Report-Only",
            "sandbox",
        )])));

        // Valid sandbox with allow-same-origin permits tuple-origin storage.
        assert!(!parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "sandbox allow-same-origin",
        )])));
        assert!(!parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "default-src 'self'; SANDBOX ALLOW-SCRIPTS ALLOW-SAME-ORIGIN",
        )])));

        // Missing allow-same-origin forces opaque storage.
        assert!(parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "sandbox",
        )])));
        assert!(parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "sandbox allow-scripts allow-forms",
        )])));

        // Duplicate sandbox directives or duplicate tokens fail closed.
        assert!(parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "sandbox allow-same-origin; sandbox allow-same-origin",
        )])));
        assert!(parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "sandbox allow-same-origin allow-same-origin",
        )])));

        // Malformed sandbox directives or tokens fail closed.
        assert!(parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "sandbox 'allow-same-origin'",
        )])));
        assert!(parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "sandbox allow-same-origin bad!tok",
        )])));
        assert!(parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "sandbox=allow-same-origin",
        )])));
        assert!(parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "sandbox allow-same-origin\x00",
        )])));

        // Multiple comma-separated policies or multiple header lines intersect (strictest wins).
        assert!(parse_csp_sandbox_storage_opaque(&headers_with(&[(
            "Content-Security-Policy",
            "sandbox allow-same-origin, sandbox",
        )])));
        assert!(parse_csp_sandbox_storage_opaque(&headers_with(&[
            ("Content-Security-Policy", "sandbox allow-same-origin"),
            ("Content-Security-Policy", "sandbox allow-scripts"),
        ])));
    }
}
