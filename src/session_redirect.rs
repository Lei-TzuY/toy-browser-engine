// ============================================================
//  session_redirect.rs — per-hop async Fetch redirect orchestration
// ============================================================

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use crate::cookie_network::{
    CookieCredentials, CookieJarRef, CookiePolicyRegistry, CookieRequestPolicy,
};
use crate::cookie_same_site::SameSiteRequestContext;
use crate::eventloop::Clock;
use crate::fetch_cors::{
    cors_unsafe_request_header_names, is_cors_safelisted_method, validate_cors_response_origin,
    CORS_REDIRECT_ORIGIN_HEADER,
};
use crate::fetch_cors_preflight::{
    build_preflight_request, cache_allows as preflight_cache_allows,
    clear_permissions as clear_preflight_permissions, is_transient_preflight_http_status,
    preflight_cookie_policy, store_permissions as store_preflight_permissions,
    validate_preflight_response,
};
use crate::fetch_cors_redirect::{
    FetchCorsRedirectPolicy, FetchCorsRedirectPolicyRegistry, FetchCredentialsMode,
    FetchRequestMode,
};
use crate::fetch_redirect_policy::{FetchRedirectMode, FetchRedirectPolicyRegistry};
use crate::hsts_network::HstsCacheRef;
use crate::net::scope::{is_mixed_content, is_mixed_content_origin};
use crate::net::{
    FetchCompletion, FetchError, FetchId, FetchRequest, FetchResponse, NetworkBackend, Origin, Url,
};
use crate::redirect_policy::{RedirectError, RedirectPlanner};
use crate::referrer_policy::RedirectReferrerState;

struct RedirectPreflight {
    actual_request: FetchRequest,
    effective_url: Url,
    actual_cookie_policy: CookieRequestPolicy,
    serialized_origin: String,
    credentialed: bool,
    requested_method: crate::net::Method,
    requested_headers: Vec<String>,
    reevaluated: bool,
}

struct RedirectChain {
    current_request: FetchRequest,
    initial_origin: Origin,
    fallback_credentials: CookieCredentials,
    redirect_mode: FetchRedirectMode,
    request_policy: Option<FetchCorsRedirectPolicy>,
    cors_tainted: bool,
    cors_origin: String,
    referrer: RedirectReferrerState,
    pending_preflight: Option<RedirectPreflight>,
    /// Post-HSTS effective URL of the current hop's preflight grant.
    /// Keep the exact cache key so an error can revoke the exact permission tuple.
    current_preflight_target: Option<Url>,
    /// Per-request HTTP response body ceiling preserved across redirect hops
    /// and redirect-triggered CORS preflights.
    max_response_body_bytes: Option<usize>,
    planner: RedirectPlanner,
}

pub(crate) struct SessionRedirectNetwork {
    inner: Rc<dyn NetworkBackend>,
    cookie_jar: CookieJarRef,
    cookie_policies: CookiePolicyRegistry,
    hsts_cache: HstsCacheRef,
    clock: Rc<dyn Clock>,
    redirect_policies: FetchRedirectPolicyRegistry,
    cors_redirect_policies: FetchCorsRedirectPolicyRegistry,
    chains: RefCell<HashMap<FetchId, RedirectChain>>,
    /// Rejections that must settle as normal asynchronous Fetch completions,
    /// without dispatching any bytes to the wrapped network transport.
    blocked: RefCell<Vec<FetchCompletion>>,
}

impl SessionRedirectNetwork {
    pub(crate) fn new(
        inner: Rc<dyn NetworkBackend>,
        cookie_jar: CookieJarRef,
        cookie_policies: CookiePolicyRegistry,
        hsts_cache: HstsCacheRef,
        clock: Rc<dyn Clock>,
        redirect_policies: FetchRedirectPolicyRegistry,
        cors_redirect_policies: FetchCorsRedirectPolicyRegistry,
    ) -> SessionRedirectNetwork {
        SessionRedirectNetwork {
            inner,
            cookie_jar,
            cookie_policies,
            hsts_cache,
            clock,
            redirect_policies,
            cors_redirect_policies,
            chains: RefCell::new(HashMap::new()),
            blocked: RefCell::new(Vec::new()),
        }
    }

    fn now_ms(&self) -> u64 {
        self.clock.now_ms().max(0.0) as u64
    }

    fn effective_url(&self, request: &FetchRequest) -> Url {
        self.hsts_cache
            .borrow_mut()
            .upgrade_url_purging(&request.url, self.now_ms())
    }

    fn request_policy(&self, id: FetchId, request: &FetchRequest) -> CookieRequestPolicy {
        self.cookie_policies
            .get(id)
            .unwrap_or_else(|| CookieRequestPolicy::same_site(request.method))
    }

    fn conservative_same_site(source: &Url, target: &Url) -> bool {
        source.scheme() == target.scheme() && source.host().eq_ignore_ascii_case(target.host())
    }

    fn credentials_for_target(policy: &FetchCorsRedirectPolicy, target: &Url) -> CookieCredentials {
        match policy.credentials {
            FetchCredentialsMode::Omit => CookieCredentials::Omit,
            FetchCredentialsMode::Include => CookieCredentials::Include,
            FetchCredentialsMode::SameOrigin
                if Origin::of(&policy.source_url).can_fetch(target) =>
            {
                CookieCredentials::Include
            }
            FetchCredentialsMode::SameOrigin => CookieCredentials::Omit,
        }
    }

    fn redirect_cookie_policy(
        chain: &RedirectChain,
        target: &Url,
        method: crate::net::Method,
    ) -> CookieRequestPolicy {
        if let Some(policy) = &chain.request_policy {
            let credentials = Self::credentials_for_target(policy, target);
            let same_site = if Self::conservative_same_site(&policy.source_url, target) {
                SameSiteRequestContext::same_site(method)
            } else {
                SameSiteRequestContext::cross_site_subresource(method)
            };
            CookieRequestPolicy::new(credentials, same_site)
        } else {
            CookieRequestPolicy::new(
                chain.fallback_credentials,
                SameSiteRequestContext::same_site(method),
            )
        }
    }

    fn redirect_error(error: RedirectError, response_url: &Url) -> FetchError {
        match error {
            RedirectError::InvalidLocation(_) => {
                FetchError::MalformedResponse(response_url.to_string())
            }
            RedirectError::UnsupportedScheme(scheme) => FetchError::UnsupportedScheme(scheme),
            RedirectError::TooManyRedirects(url) => FetchError::TooManyRedirects(url),
        }
    }

    fn destinations_match(expected: &Url, actual: &Url) -> bool {
        actual.scheme() == expected.scheme()
            && Origin::of(actual) == Origin::of(expected)
            && actual.path() == expected.path()
            && actual.query() == expected.query()
    }

    fn preflight_partition_key(chain: &RedirectChain) -> Option<String> {
        chain
            .request_policy
            .as_ref()
            .map(|policy| Origin::of(&policy.source_url).header_value())
    }

    fn clear_current_preflight_tuple(&self, chain: &RedirectChain) {
        let Some(target) = chain.current_preflight_target.as_ref() else {
            return;
        };
        let Some(partition_key) = Self::preflight_partition_key(chain) else {
            return;
        };
        clear_preflight_permissions(&self.cookie_jar, &partition_key, &chain.cors_origin, target);
    }

    fn clear_redirect_preflight_permissions(
        &self,
        chain: &RedirectChain,
        preflight: &RedirectPreflight,
    ) {
        let Some(partition_key) = Self::preflight_partition_key(chain) else {
            return;
        };
        clear_preflight_permissions(
            &self.cookie_jar,
            &partition_key,
            &preflight.serialized_origin,
            &preflight.actual_request.url,
        );
        if preflight.effective_url != preflight.actual_request.url {
            clear_preflight_permissions(
                &self.cookie_jar,
                &partition_key,
                &preflight.serialized_origin,
                &preflight.effective_url,
            );
        }
    }

    fn current_cors_response_must_pass(chain: &RedirectChain) -> bool {
        let Some(policy) = &chain.request_policy else {
            return false;
        };
        policy.mode == FetchRequestMode::Cors
            && !Origin::of(&policy.source_url).can_fetch(&chain.current_request.url)
    }

    fn is_preflight(request: &FetchRequest) -> bool {
        request.method == crate::net::Method::Options
            && request.headers.has("access-control-request-method")
    }

    /// Referrer Policy is evaluated against the HSTS-effective target, while
    /// the inner HSTS layer still owns the actual URL rewrite. Temporarily
    /// substitute that target only for Referer computation, then restore the
    /// authored URL before dispatch.
    fn prepare_referrer_for_effective_target(
        state: &RedirectReferrerState,
        request: &mut FetchRequest,
        effective_target: &Url,
    ) {
        let authored_url = request.url.clone();
        request.url = effective_target.clone();
        state.prepare_request(request);
        request.url = authored_url;
    }
}

impl SessionRedirectNetwork {
    fn start_owned_hop(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        if let Err(error) = self.inner.start(id, request) {
            if let Some(chain) = self.chains.borrow_mut().remove(&id) {
                if let Some(preflight) = chain.pending_preflight.as_ref() {
                    self.clear_redirect_preflight_permissions(&chain, preflight);
                } else {
                    self.clear_current_preflight_tuple(&chain);
                }
            }
            self.cookie_policies.remove(id);
            self.redirect_policies.remove(id);
            self.cors_redirect_policies.remove(id);
            return Err(error);
        }
        Ok(())
    }
}

impl NetworkBackend for SessionRedirectNetwork {
    fn start(&self, id: FetchId, mut request: FetchRequest) -> Result<(), FetchError> {
        let admission = {
            let chains = self.chains.borrow();
            let blocked = self.blocked.borrow();
            crate::net::check_backend_admission(
                id,
                chains.contains_key(&id) || blocked.iter().any(|c| c.id == id),
                chains.len() + blocked.len(),
                crate::net::fetch::MAX_BACKEND_ADMISSIONS,
            )
        };
        if let Err(error) = admission {
            if !matches!(error, FetchError::DuplicateRequestId(_)) {
                self.cookie_policies.remove(id);
                self.redirect_policies.remove(id);
                self.cors_redirect_policies.remove(id);
            }
            return Err(error);
        }
        let cookie_policy = self.request_policy(id, &request);
        let redirect_mode = self.redirect_policies.remove(id).unwrap_or_default();
        let request_policy = self.cors_redirect_policies.remove(id);
        let referrer = request_policy
            .as_ref()
            .map(|policy| policy.referrer.clone())
            .unwrap_or_else(RedirectReferrerState::no_referrer);
        let effective_url = self.effective_url(&request);
        // The authoritative mixed-content boundary is after HSTS, so an
        // http: spelling for a Known HSTS Host is allowed only when the
        // actual wire request is upgraded to https:. Reject before any
        // Cookie, preflight or transport dispatch.
        if request_policy
            .as_ref()
            .is_some_and(|policy| is_mixed_content(&policy.source_url, &effective_url))
            || request
                .initiator
                .as_ref()
                .is_some_and(|source| is_mixed_content_origin(source, &effective_url))
        {
            self.cookie_policies.remove(id);
            self.blocked.borrow_mut().push(FetchCompletion {
                id,
                result: Err(FetchError::Blocked(format!(
                    "mixed content: HTTPS document cannot fetch insecure {}",
                    effective_url
                ))),
            });
            return Ok(());
        }
        Self::prepare_referrer_for_effective_target(&referrer, &mut request, &effective_url);
        request.url = effective_url;
        let effective_request = request.clone();
        let initial_origin = Origin::of(&effective_request.url);
        let (cors_tainted, cors_origin) = match &request_policy {
            Some(policy) if policy.mode == FetchRequestMode::Cors => {
                let source_origin = Origin::of(&policy.source_url);
                (
                    !source_origin.can_fetch(&effective_request.url),
                    source_origin.header_value(),
                )
            }
            _ => (false, String::new()),
        };

        let max_response_body_bytes = request.max_response_body_bytes;
        self.chains.borrow_mut().insert(
            id,
            RedirectChain {
                current_request: effective_request,
                initial_origin,
                fallback_credentials: cookie_policy.credentials,
                redirect_mode,
                request_policy,
                cors_tainted,
                cors_origin,
                referrer,
                pending_preflight: None,
                current_preflight_target: None,
                max_response_body_bytes,
                planner: RedirectPlanner::default(),
            },
        );
        self.start_owned_hop(id, request)
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        let mut visible = std::mem::take(&mut *self.blocked.borrow_mut());
        let completions = self.inner.poll();

        for mut completion in completions {
            let id = completion.id;
            let Some(mut chain) = self.chains.borrow_mut().remove(&id) else {
                continue;
            };

            let response_url = match completion.result.as_ref() {
                Ok(response) => response.url.clone(),
                Err(_) => {
                    if let Some(preflight) = chain.pending_preflight.as_ref() {
                        self.clear_redirect_preflight_permissions(&chain, preflight);
                    } else {
                        self.clear_current_preflight_tuple(&chain);
                    }
                    visible.push(completion);
                    continue;
                }
            };
            chain.current_request.url = response_url.clone();

            if let Some(mut preflight) = chain.pending_preflight.take() {
                let response = completion.result.as_ref().expect("checked above");
                if !Self::destinations_match(&preflight.effective_url, &response.url) {
                    self.clear_redirect_preflight_permissions(&chain, &preflight);
                    completion.result = Err(FetchError::Blocked(
                        "CORS: redirect preflight destination did not match authorized target"
                            .into(),
                    ));
                    visible.push(completion);
                    continue;
                }
                if let Err(error) = validate_preflight_response(
                    &preflight.serialized_origin,
                    preflight.credentialed,
                    preflight.requested_method,
                    &preflight.requested_headers,
                    response,
                ) {
                    self.clear_redirect_preflight_permissions(&chain, &preflight);
                    completion.result = Err(error);
                    visible.push(completion);
                    continue;
                }

                let current_effective = self.effective_url(&preflight.actual_request);
                if current_effective != preflight.effective_url {
                    self.clear_redirect_preflight_permissions(&chain, &preflight);
                    let mixed = chain.request_policy.as_ref().is_some_and(|policy| {
                        is_mixed_content(&policy.source_url, &current_effective)
                    });
                    if preflight.reevaluated || mixed {
                        completion.result = Err(FetchError::Blocked(
                            "CORS: redirect effective destination changed during preflight".into(),
                        ));
                        visible.push(completion);
                        continue;
                    }
                    preflight.actual_cookie_policy = Self::redirect_cookie_policy(
                        &chain,
                        &current_effective,
                        preflight.actual_request.method,
                    );
                    preflight.actual_request.url = current_effective.clone();
                    preflight.effective_url = current_effective.clone();
                    preflight.reevaluated = true;
                    let mut preflight_request = build_preflight_request(
                        current_effective.clone(),
                        &preflight.serialized_origin,
                        preflight.requested_method,
                        &preflight.requested_headers,
                    );
                    preflight_request.max_response_body_bytes = chain.max_response_body_bytes;
                    Self::prepare_referrer_for_effective_target(
                        &chain.referrer,
                        &mut preflight_request,
                        &current_effective,
                    );
                    self.cookie_policies.set(id, preflight_cookie_policy());
                    chain.current_preflight_target = Some(current_effective);
                    chain.current_request = preflight_request.clone();
                    chain.pending_preflight = Some(preflight);
                    self.chains.borrow_mut().insert(id, chain);
                    if let Err(error) = self.start_owned_hop(id, preflight_request) {
                        completion.result = Err(error);
                        visible.push(completion);
                    }
                    continue;
                }

                let partition_key = Self::preflight_partition_key(&chain)
                    .expect("redirect preflight requires CORS request policy");
                store_preflight_permissions(
                    &self.cookie_jar,
                    &partition_key,
                    self.now_ms(),
                    &preflight.serialized_origin,
                    &preflight.effective_url,
                    preflight.credentialed,
                    response,
                );
                self.cookie_policies.set(id, preflight.actual_cookie_policy);
                preflight.actual_request.url = preflight.effective_url.clone();
                chain.current_request = preflight.actual_request.clone();
                chain.current_preflight_target = Some(preflight.effective_url);
                self.chains.borrow_mut().insert(id, chain);
                if let Err(error) = self.start_owned_hop(id, preflight.actual_request) {
                    completion.result = Err(error);
                    visible.push(completion);
                }
                continue;
            }

            let next = {
                let response = completion.result.as_ref().expect("checked above");
                chain.planner.next_request(&chain.current_request, response)
            };

            match next {
                Ok(None) => {
                    let target_mismatch = chain
                        .current_preflight_target
                        .as_ref()
                        .zip(completion.result.as_ref().ok())
                        .is_some_and(|(expected_target, response)| {
                            !Self::destinations_match(expected_target, &response.url)
                        });
                    if target_mismatch {
                        self.clear_current_preflight_tuple(&chain);
                        completion.result = Err(FetchError::Blocked(
                            "CORS: redirect response destination changed after authorization"
                                .into(),
                        ));
                        visible.push(completion);
                        continue;
                    }
                    if let Ok(response) = &mut completion.result {
                        let preserve_transient_preflight_status =
                            Self::is_preflight(&chain.current_request)
                                && chain.planner.followed() == 0
                                && is_transient_preflight_http_status(response.status);
                        if preserve_transient_preflight_status {
                            self.clear_current_preflight_tuple(&chain);
                            let mut sanitized = FetchResponse::synthetic(
                                response.url.clone(),
                                response.status,
                                None,
                                Vec::new(),
                            );
                            if let Some(retry_after) = response.headers.get("retry-after") {
                                sanitized.headers.insert_raw("retry-after", &retry_after);
                            }
                            *response = sanitized;
                            visible.push(completion);
                            continue;
                        }
                        if chain.cors_tainted
                            && chain
                                .request_policy
                                .as_ref()
                                .is_some_and(|policy| policy.mode == FetchRequestMode::Cors)
                        {
                            let credentialed =
                                chain.request_policy.as_ref().is_some_and(|policy| {
                                    policy.credentials == FetchCredentialsMode::Include
                                });
                            if let Err(error) = validate_cors_response_origin(
                                &chain.cors_origin,
                                credentialed,
                                response,
                            ) {
                                self.clear_current_preflight_tuple(&chain);
                                completion.result = Err(error);
                                visible.push(completion);
                                continue;
                            }
                        }
                        // Never trust an on-the-wire copy of the internal marker.
                        response.headers.delete(CORS_REDIRECT_ORIGIN_HEADER);
                        if chain.cors_tainted
                            && chain
                                .request_policy
                                .as_ref()
                                .is_some_and(|policy| policy.mode == FetchRequestMode::Cors)
                        {
                            response
                                .headers
                                .insert_raw(CORS_REDIRECT_ORIGIN_HEADER, &chain.cors_origin);
                        }
                        response.redirected = chain.planner.followed() > 0;
                    }
                    visible.push(completion);
                }
                Err(error) => {
                    completion.result = Err(Self::redirect_error(error, &response_url));
                    visible.push(completion);
                }
                Ok(Some(mut next_request)) => {
                    if Self::is_preflight(&chain.current_request) {
                        completion.result = Err(FetchError::Blocked(
                            "CORS: redirected preflight responses are not supported".into(),
                        ));
                        visible.push(completion);
                        continue;
                    }

                    let target_mismatch = chain
                        .current_preflight_target
                        .as_ref()
                        .zip(completion.result.as_ref().ok())
                        .is_some_and(|(expected_target, response)| {
                            !Self::destinations_match(expected_target, &response.url)
                        });
                    if target_mismatch {
                        self.clear_current_preflight_tuple(&chain);
                        completion.result = Err(FetchError::Blocked(
                            "CORS: redirect response destination changed after authorization"
                                .into(),
                        ));
                        visible.push(completion);
                        continue;
                    }

                    if chain.redirect_mode == FetchRedirectMode::Follow
                        && Self::current_cors_response_must_pass(&chain)
                    {
                        let credentialed = chain.request_policy.as_ref().is_some_and(|policy| {
                            policy.credentials == FetchCredentialsMode::Include
                        });
                        let response = completion.result.as_ref().expect("checked above");
                        if let Err(error) = validate_cors_response_origin(
                            &chain.cors_origin,
                            credentialed,
                            response,
                        ) {
                            self.clear_current_preflight_tuple(&chain);
                            completion.result = Err(error);
                            visible.push(completion);
                            continue;
                        }
                    }

                    match chain.redirect_mode {
                        FetchRedirectMode::Error => {
                            // Never name the redirecting URL: after same-origin
                            // hops it can be a path the page never saw.
                            completion.result = Err(FetchError::Blocked(
                                "redirect mode \"error\" rejected a redirect".into(),
                            ));
                            visible.push(completion);
                            continue;
                        }
                        FetchRedirectMode::Manual => {
                            if let Ok(response) = &mut completion.result {
                                response.redirected = true;
                            }
                            visible.push(completion);
                            continue;
                        }
                        FetchRedirectMode::Follow => {}
                    }

                    {
                        let response = completion.result.as_ref().expect("checked above");
                        chain.referrer.observe_redirect_response(response);
                    }

                    let effective_next = self.effective_url(&next_request);
                    // HSTS is applied first. An HTTPS page must not fetch
                    // http: on a later redirect, before cookies or preflight.
                    if chain
                        .request_policy
                        .as_ref()
                        .is_some_and(|policy| is_mixed_content(&policy.source_url, &effective_next))
                    {
                        completion.result = Err(FetchError::Blocked(
                            "mixed content: HTTPS document cannot follow a redirect to an insecure URL"
                                .into(),
                        ));
                        self.clear_current_preflight_tuple(&chain);
                        visible.push(completion);
                        continue;
                    }
                    let next_origin = Origin::of(&effective_next);
                    let mut redirect_preflight: Option<Vec<String>> = None;

                    match &chain.request_policy {
                        Some(policy) => {
                            let source_origin = Origin::of(&policy.source_url);
                            match policy.mode {
                                FetchRequestMode::SameOrigin => {
                                    if !source_origin.can_fetch(&effective_next) {
                                        completion.result = Err(FetchError::Blocked(format!(
                                            "{} may not follow a cross-origin redirect in same-origin mode",
                                            source_origin.header_value()
                                        )));
                                        visible.push(completion);
                                        continue;
                                    }
                                }
                                FetchRequestMode::NoCors => {
                                    // Preserve #188's conservative no-CORS redirect boundary.
                                    if next_origin != chain.initial_origin {
                                        // The Location is the server's, not the
                                        // page's: never echo it to script.
                                        completion.result = Err(FetchError::Blocked(format!(
                                            "no-cors redirect from {} crossed origin",
                                            chain.initial_origin.header_value()
                                        )));
                                        visible.push(completion);
                                        continue;
                                    }
                                }
                                FetchRequestMode::Cors => {
                                    let next_is_cross_origin =
                                        !source_origin.can_fetch(&effective_next);
                                    if next_is_cross_origin || chain.cors_tainted {
                                        let current_origin = Origin::of(&chain.current_request.url);
                                        if chain.cors_tainted && current_origin != next_origin {
                                            chain.cors_origin = "null".to_string();
                                        } else if !chain.cors_tainted {
                                            chain.cors_origin = source_origin.header_value();
                                        }
                                        chain.cors_tainted = true;
                                        next_request
                                            .headers
                                            .insert_raw("origin", &chain.cors_origin);

                                        let unsafe_headers =
                                            cors_unsafe_request_header_names(&next_request.headers);
                                        if !is_cors_safelisted_method(next_request.method)
                                            || !unsafe_headers.is_empty()
                                        {
                                            redirect_preflight = Some(unsafe_headers);
                                        }
                                    } else {
                                        next_request.headers.delete("origin");
                                    }
                                }
                            }
                        }
                        None => {
                            // Backward-compatible fallback for non-script callers that do not
                            // publish request mode: retain the old same-origin redirect guard.
                            if next_origin != chain.initial_origin {
                                completion.result = Err(FetchError::Blocked(format!(
                                    "redirect from {} crossed origin",
                                    chain.initial_origin.header_value()
                                )));
                                visible.push(completion);
                                continue;
                            }
                        }
                    }

                    let actual_cookie_policy =
                        Self::redirect_cookie_policy(&chain, &effective_next, next_request.method);
                    // Browser-owned Referer is added after CORS unsafe-header
                    // classification so it can never appear in
                    // Access-Control-Request-Headers.
                    Self::prepare_referrer_for_effective_target(
                        &chain.referrer,
                        &mut next_request,
                        &effective_next,
                    );
                    next_request.url = effective_next.clone();
                    next_request.max_response_body_bytes = chain.max_response_body_bytes;

                    let redirect_requires_preflight = redirect_preflight.is_some();
                    if let Some(requested_headers) = redirect_preflight {
                        let credentialed = chain.request_policy.as_ref().is_some_and(|policy| {
                            policy.credentials == FetchCredentialsMode::Include
                        });
                        let serialized_origin = chain.cors_origin.clone();
                        let requested_method = next_request.method;
                        let partition_key = Self::preflight_partition_key(&chain)
                            .expect("redirect preflight requires CORS request policy");
                        let cached = preflight_cache_allows(
                            &self.cookie_jar,
                            &partition_key,
                            self.now_ms(),
                            &serialized_origin,
                            &effective_next,
                            credentialed,
                            requested_method,
                            &requested_headers,
                        );

                        chain.current_preflight_target = Some(effective_next.clone());
                        if !cached {
                            let mut preflight_request = build_preflight_request(
                                effective_next.clone(),
                                &serialized_origin,
                                requested_method,
                                &requested_headers,
                            );
                            preflight_request.max_response_body_bytes =
                                chain.max_response_body_bytes;
                            // Fetch preflight inherits the actual request's
                            // referrer source/policy but its response must not
                            // mutate that redirect-chain policy.
                            Self::prepare_referrer_for_effective_target(
                                &chain.referrer,
                                &mut preflight_request,
                                &effective_next,
                            );
                            self.cookie_policies.set(id, preflight_cookie_policy());
                            chain.pending_preflight = Some(RedirectPreflight {
                                actual_request: next_request,
                                effective_url: effective_next,
                                actual_cookie_policy,
                                serialized_origin,
                                credentialed,
                                requested_method,
                                requested_headers,
                                reevaluated: false,
                            });
                            chain.current_request = preflight_request.clone();
                            self.chains.borrow_mut().insert(id, chain);
                            if let Err(error) = self.start_owned_hop(id, preflight_request) {
                                completion.result = Err(error);
                                visible.push(completion);
                            }
                            continue;
                        }
                    }

                    self.cookie_policies.set(id, actual_cookie_policy);
                    if !redirect_requires_preflight {
                        chain.current_preflight_target = None;
                    }

                    chain.current_request = next_request.clone();
                    self.chains.borrow_mut().insert(id, chain);
                    if let Err(error) = self.start_owned_hop(id, next_request) {
                        completion.result = Err(error);
                        visible.push(completion);
                    }
                }
            }
        }

        visible
    }

    fn cancel(&self, id: FetchId) {
        self.blocked
            .borrow_mut()
            .retain(|completion| completion.id != id);
        let in_inner = self.chains.borrow_mut().remove(&id).is_some();
        self.redirect_policies.remove(id);
        self.cors_redirect_policies.remove(id);
        self.cookie_policies.remove(id);
        if in_inner {
            self.inner.cancel(id);
        }
    }

    fn is_busy(&self) -> bool {
        !self.blocked.borrow().is_empty()
            || !self.chains.borrow().is_empty()
            || self.inner.is_busy()
    }

    fn wait(&self, timeout: Duration) -> bool {
        !self.blocked.borrow().is_empty() || self.inner.wait(timeout)
    }
}
