// ============================================================
//  session_network.rs — canonical browser-session network stack
// ============================================================

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::Duration;

use crate::cookie::CookieJar;
use crate::cookie_network::{CookieJarRef, CookieNetwork, CookiePolicyRegistry};
use crate::eventloop::Clock;
use crate::fetch_cors_redirect::{
    FetchCorsRedirectPolicyPublication, FetchCorsRedirectPolicyRegistry,
};
use crate::fetch_redirect_policy::{FetchRedirectPolicyPublication, FetchRedirectPolicyRegistry};
use crate::hsts::HstsCache;
use crate::hsts_network::{HstsCacheRef, HstsNetwork};
use crate::net::{
    FetchCompletion, FetchError, FetchId, FetchRequest, NetworkBackend, Origin, PageFetchIdCounter,
};
use crate::session_redirect::SessionRedirectNetwork;

thread_local! {
    static PAGE_FETCH_IDS_BY_JAR: RefCell<HashMap<usize, Vec<Weak<Cell<FetchId>>>>> =
        RefCell::new(HashMap::new());
    static HSTS_CACHES_BY_JAR: RefCell<HashMap<usize, Vec<Weak<RefCell<HstsCache>>>>> =
        RefCell::new(HashMap::new());
}

fn jar_identity(jar: &CookieJarRef) -> usize {
    Rc::as_ptr(jar) as usize
}

struct PageFetchIdPublication {
    jar: CookieJarRef,
    counter: PageFetchIdCounter,
}

impl PageFetchIdPublication {
    fn new(jar: CookieJarRef, counter: PageFetchIdCounter) -> Self {
        let key = jar_identity(&jar);
        PAGE_FETCH_IDS_BY_JAR.with(|all| {
            let mut all = all.borrow_mut();
            let stack = all.entry(key).or_default();
            stack.retain(|weak| weak.strong_count() > 0);
            stack.push(Rc::downgrade(&counter));
        });
        Self { jar, counter }
    }
}

impl Drop for PageFetchIdPublication {
    fn drop(&mut self) {
        let key = jar_identity(&self.jar);
        PAGE_FETCH_IDS_BY_JAR.with(|all| {
            let mut all = all.borrow_mut();
            let remove_key = if let Some(stack) = all.get_mut(&key) {
                if let Some(pos) = stack.iter().rposition(|weak| {
                    weak.upgrade()
                        .is_some_and(|candidate| Rc::ptr_eq(&self.counter, &candidate))
                }) {
                    stack.remove(pos);
                }
                stack.retain(|weak| weak.strong_count() > 0);
                stack.is_empty()
            } else {
                false
            };
            if remove_key {
                all.remove(&key);
            }
        });
    }
}

pub(crate) fn page_fetch_id_counter_for_jar(jar: &CookieJarRef) -> Option<PageFetchIdCounter> {
    let key = jar_identity(jar);
    PAGE_FETCH_IDS_BY_JAR.with(|all| {
        let mut all = all.borrow_mut();
        let stack = all.get_mut(&key)?;
        stack.retain(|weak| weak.strong_count() > 0);
        stack.last()?.upgrade()
    })
}

struct HstsCachePublication {
    jar: CookieJarRef,
    hsts_cache: HstsCacheRef,
}

impl HstsCachePublication {
    fn new(jar: CookieJarRef, hsts_cache: HstsCacheRef) -> Self {
        let key = jar_identity(&jar);
        HSTS_CACHES_BY_JAR.with(|all| {
            let mut all = all.borrow_mut();
            let stack = all.entry(key).or_default();
            stack.retain(|weak| weak.strong_count() > 0);
            stack.push(Rc::downgrade(&hsts_cache));
        });
        Self { jar, hsts_cache }
    }
}

impl Drop for HstsCachePublication {
    fn drop(&mut self) {
        let key = jar_identity(&self.jar);
        HSTS_CACHES_BY_JAR.with(|all| {
            let mut all = all.borrow_mut();
            let remove_key = if let Some(stack) = all.get_mut(&key) {
                if let Some(pos) = stack.iter().rposition(|weak| {
                    weak.upgrade()
                        .is_some_and(|candidate| Rc::ptr_eq(&self.hsts_cache, &candidate))
                }) {
                    stack.remove(pos);
                }
                stack.retain(|weak| weak.strong_count() > 0);
                stack.is_empty()
            } else {
                false
            };
            if remove_key {
                all.remove(&key);
            }
        });
    }
}

pub(crate) fn hsts_cache_for_jar(jar: &CookieJarRef) -> Option<HstsCacheRef> {
    let key = jar_identity(jar);
    HSTS_CACHES_BY_JAR.with(|all| {
        let mut all = all.borrow_mut();
        let stack = all.get_mut(&key)?;
        stack.retain(|weak| weak.strong_count() > 0);
        stack.last()?.upgrade()
    })
}

/// Async Fetch currently implements same-origin mode only. The legacy session
/// constructor keeps its existing final-response redirect guard so embedders
/// that still provide redirect-following transports retain the same behavior.
struct SameOriginRedirectNetwork {
    inner: Rc<dyn NetworkBackend>,
    request_origins: RefCell<HashMap<FetchId, Origin>>,
}

impl SameOriginRedirectNetwork {
    fn new(inner: Rc<dyn NetworkBackend>) -> SameOriginRedirectNetwork {
        SameOriginRedirectNetwork {
            inner,
            request_origins: RefCell::new(HashMap::new()),
        }
    }
}

impl NetworkBackend for SameOriginRedirectNetwork {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        let origin = Origin::of(&request.url);
        {
            let owned = self.request_origins.borrow();
            crate::net::check_backend_admission(
                id,
                owned.contains_key(&id),
                owned.len(),
                crate::net::fetch::MAX_BACKEND_ADMISSIONS,
            )?;
        }
        self.inner.start(id, request)?;
        self.request_origins.borrow_mut().insert(id, origin);
        Ok(())
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        let mut completions = self.inner.poll();
        completions.retain_mut(|completion| {
            let Some(origin) = self.request_origins.borrow_mut().remove(&completion.id) else {
                return false;
            };
            if let Ok(response) = &completion.result {
                if response.redirected && origin != Origin::of(&response.url) {
                    completion.result = Err(FetchError::Blocked(format!(
                        "redirect from {} to {} crossed origin",
                        origin.header_value(),
                        response.url
                    )));
                }
            }
            true
        });
        completions
    }

    fn cancel(&self, id: FetchId) {
        if self.request_origins.borrow_mut().remove(&id).is_some() {
            self.inner.cancel(id);
        }
    }

    fn is_busy(&self) -> bool {
        self.inner.is_busy()
    }

    fn wait(&self, timeout: Duration) -> bool {
        self.inner.wait(timeout)
    }
}

/// Enforces the transport contract of redirect-orchestrating sessions.
///
/// A redirecting SessionNetwork must see every 3xx response itself so Cookie,
/// HSTS, origin, and redirect policy can run between hops. A transport that
/// already followed redirects would skip those browser-policy boundaries. The
/// guard sits *inside* CookieNetwork/HstsNetwork so a pre-followed response is
/// rejected before its final Set-Cookie or STS headers can mutate session state.
struct SingleHopTransportGuard {
    inner: Rc<dyn NetworkBackend>,
}

impl SingleHopTransportGuard {
    fn new(inner: Rc<dyn NetworkBackend>) -> Self {
        Self { inner }
    }
}

impl NetworkBackend for SingleHopTransportGuard {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        self.inner.start(id, request)
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        let mut completions = self.inner.poll();
        for completion in &mut completions {
            let Ok(response) = &completion.result else {
                continue;
            };
            if response.redirected {
                completion.result = Err(FetchError::MalformedResponse(format!(
                    "redirecting session requires a single-hop transport; {} was already redirected",
                    response.url
                )));
            }
        }
        completions
    }

    fn cancel(&self, id: FetchId) {
        self.inner.cancel(id);
    }

    fn is_busy(&self) -> bool {
        self.inner.is_busy()
    }

    fn wait(&self, timeout: Duration) -> bool {
        self.inner.wait(timeout)
    }
}

/// Canonical composition of browser-owned request policies around a transport.
///
/// The existing constructors preserve the historical redirect-following
/// transport contract. The explicit redirecting constructors instead expect a
/// one-hop transport (for example `ThreadedNetwork::new_single_hop`) and move
/// redirect orchestration above HSTS/Cookie policy, so every accepted Location
/// becomes a fresh policy-processed request.
///
/// **Supported Shared-Jar Contract:** Standard `Browser` sessions allocate one
/// isolated [`CookieJarRef`] per session. When multiple `SessionNetwork`
/// instances share one `CookieJarRef`, they share a single monotonic
/// `PageFetchIdCounter` so page `FetchId` allocations remain strictly
/// increasing and collision-free across cancellation, late completions, and
/// namespace exhaustion.
pub struct SessionNetwork {
    network: Rc<dyn NetworkBackend>,
    cookie_jar: CookieJarRef,
    hsts_cache: HstsCacheRef,
    cookie_policies: CookiePolicyRegistry,
    _page_fetch_ids: PageFetchIdPublication,
    _hsts_cache_publication: HstsCachePublication,
    _redirect_policy_publication: Option<FetchRedirectPolicyPublication>,
    _cors_redirect_policy_publication: Option<FetchCorsRedirectPolicyPublication>,
}

impl SessionNetwork {
    /// Build the backward-compatible session stack around a transport that may
    /// already follow redirects internally.
    pub fn new(
        transport: Rc<dyn NetworkBackend>,
        cookie_jar: CookieJarRef,
        hsts_cache: HstsCacheRef,
        clock: Rc<dyn Clock>,
    ) -> SessionNetwork {
        if !hsts_cache.borrow().has_bound_clock() {
            hsts_cache.borrow_mut().bind_clock(clock.clone());
        }
        let cookie_policies = CookiePolicyRegistry::new();
        let page_fetch_id_counter =
            page_fetch_id_counter_for_jar(&cookie_jar).unwrap_or_else(|| Rc::new(Cell::new(1)));
        let page_fetch_id_publication =
            PageFetchIdPublication::new(cookie_jar.clone(), page_fetch_id_counter);
        let hsts_cache_publication =
            HstsCachePublication::new(cookie_jar.clone(), hsts_cache.clone());
        let redirect_guard: Rc<dyn NetworkBackend> =
            Rc::new(SameOriginRedirectNetwork::new(transport));
        let cookie: Rc<dyn NetworkBackend> = Rc::new(CookieNetwork::with_policy_registry(
            redirect_guard,
            cookie_jar.clone(),
            clock.clone(),
            cookie_policies.clone(),
        ));
        let network: Rc<dyn NetworkBackend> =
            Rc::new(HstsNetwork::new(cookie, hsts_cache.clone(), clock));
        SessionNetwork {
            network,
            cookie_jar,
            hsts_cache,
            cookie_policies,
            _page_fetch_ids: page_fetch_id_publication,
            _hsts_cache_publication: hsts_cache_publication,
            _redirect_policy_publication: None,
            _cors_redirect_policy_publication: None,
        }
    }

    /// Build a session stack whose transport exposes exactly one response per
    /// request. Redirects are followed here, above HSTS and Cookie policy.
    ///
    /// Per-hop ordering is:
    ///
    /// `redirect orchestration → HSTS upgrade → Cookie selection → transport`
    ///
    /// On completion the order reverses, so Set-Cookie and STS from an
    /// intermediate response are absorbed before the next Location is planned.
    pub fn new_redirecting(
        transport: Rc<dyn NetworkBackend>,
        cookie_jar: CookieJarRef,
        hsts_cache: HstsCacheRef,
        clock: Rc<dyn Clock>,
    ) -> SessionNetwork {
        if !hsts_cache.borrow().has_bound_clock() {
            hsts_cache.borrow_mut().bind_clock(clock.clone());
        }
        let cookie_policies = CookiePolicyRegistry::new();
        let page_fetch_id_counter =
            page_fetch_id_counter_for_jar(&cookie_jar).unwrap_or_else(|| Rc::new(Cell::new(1)));
        let page_fetch_id_publication =
            PageFetchIdPublication::new(cookie_jar.clone(), page_fetch_id_counter);
        let hsts_cache_publication =
            HstsCachePublication::new(cookie_jar.clone(), hsts_cache.clone());
        let redirect_policies = FetchRedirectPolicyRegistry::new();
        let redirect_publication =
            FetchRedirectPolicyPublication::new(cookie_jar.clone(), redirect_policies.clone());
        let cors_redirect_policies = FetchCorsRedirectPolicyRegistry::new();
        let cors_redirect_publication = FetchCorsRedirectPolicyPublication::new(
            cookie_jar.clone(),
            cors_redirect_policies.clone(),
        );
        let guarded_transport: Rc<dyn NetworkBackend> =
            Rc::new(SingleHopTransportGuard::new(transport));
        let cookie: Rc<dyn NetworkBackend> = Rc::new(CookieNetwork::with_policy_registry(
            guarded_transport,
            cookie_jar.clone(),
            clock.clone(),
            cookie_policies.clone(),
        ));
        let per_hop: Rc<dyn NetworkBackend> =
            Rc::new(HstsNetwork::new(cookie, hsts_cache.clone(), clock.clone()));
        let network: Rc<dyn NetworkBackend> = Rc::new(SessionRedirectNetwork::new(
            per_hop,
            cookie_jar.clone(),
            cookie_policies.clone(),
            hsts_cache.clone(),
            clock,
            redirect_policies,
            cors_redirect_policies,
        ));
        SessionNetwork {
            network,
            cookie_jar,
            hsts_cache,
            cookie_policies,
            _page_fetch_ids: page_fetch_id_publication,
            _hsts_cache_publication: hsts_cache_publication,
            _redirect_policy_publication: Some(redirect_publication),
            _cors_redirect_policy_publication: Some(cors_redirect_publication),
        }
    }

    /// Build an isolated backward-compatible browser-session stack with fresh
    /// cookie and HSTS state.
    pub fn with_new_state(
        transport: Rc<dyn NetworkBackend>,
        clock: Rc<dyn Clock>,
    ) -> SessionNetwork {
        let cookie_jar = Rc::new(RefCell::new(CookieJar::with_clock(clock.clone())));
        let hsts_cache = Rc::new(RefCell::new(HstsCache::with_clock(clock.clone())));
        SessionNetwork::new(transport, cookie_jar, hsts_cache, clock)
    }

    /// Build an isolated redirect-orchestrating session around a one-hop
    /// transport, with fresh cookie and HSTS state.
    pub fn with_new_state_redirecting(
        transport: Rc<dyn NetworkBackend>,
        clock: Rc<dyn Clock>,
    ) -> SessionNetwork {
        let cookie_jar = Rc::new(RefCell::new(CookieJar::with_clock(clock.clone())));
        let hsts_cache = Rc::new(RefCell::new(HstsCache::with_clock(clock.clone())));
        SessionNetwork::new_redirecting(transport, cookie_jar, hsts_cache, clock)
    }

    pub fn cookie_jar(&self) -> CookieJarRef {
        self.cookie_jar.clone()
    }

    pub fn hsts_cache(&self) -> HstsCacheRef {
        self.hsts_cache.clone()
    }

    pub fn cookie_policy_registry(&self) -> CookiePolicyRegistry {
        self.cookie_policies.clone()
    }
}

impl NetworkBackend for SessionNetwork {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        self.network.start(id, request)
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        self.network.poll()
    }

    fn cancel(&self, id: FetchId) {
        self.network.cancel(id);
    }

    fn is_busy(&self) -> bool {
        self.network.is_busy()
    }

    fn wait(&self, timeout: Duration) -> bool {
        self.network.wait(timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eventloop::ManualClock;
    use crate::net::{FetchRegistry, ManualNetwork, Url};

    #[test]
    fn shared_cookie_jar_reuses_monotonic_counter_and_survives_sibling_drop() {
        let clock: Rc<dyn Clock> = Rc::new(ManualClock::new());
        let jar: CookieJarRef = Rc::new(RefCell::new(CookieJar::with_clock(clock.clone())));
        let hsts: HstsCacheRef = Rc::new(RefCell::new(HstsCache::with_clock(clock.clone())));

        let net_a = SessionNetwork::new_redirecting(
            Rc::new(ManualNetwork::new()),
            jar.clone(),
            hsts.clone(),
            clock.clone(),
        );
        let mut reg_a: FetchRegistry<()> = FetchRegistry::new();
        reg_a.bind_id_counter(page_fetch_id_counter_for_jar(&jar).unwrap());
        let id1 = reg_a
            .start(
                FetchRequest::get(Url::parse("https://a.test/1").unwrap()),
                (),
            )
            .unwrap();

        let net_b = SessionNetwork::new_redirecting(
            Rc::new(ManualNetwork::new()),
            jar.clone(),
            hsts.clone(),
            clock,
        );
        let mut reg_b: FetchRegistry<()> = FetchRegistry::new();
        reg_b.bind_id_counter(page_fetch_id_counter_for_jar(&jar).unwrap());
        let id2 = reg_b
            .start(
                FetchRequest::get(Url::parse("https://b.test/2").unwrap()),
                (),
            )
            .unwrap();
        assert_eq!((id1, id2), (1, 2));

        // Dropping one sibling must keep the shared counter published for the live sibling.
        drop(net_a);
        let counter_after_drop = page_fetch_id_counter_for_jar(&jar).expect("sibling still active");
        reg_b.bind_id_counter(counter_after_drop.clone());
        let id3 = reg_b
            .start(
                FetchRequest::get(Url::parse("https://b.test/3").unwrap()),
                (),
            )
            .unwrap();
        assert_eq!(id3, 3);

        // Reaching PAGE_FETCH_ID_END_EXCLUSIVE in one session fails closed across both.
        const PAGE_END: FetchId = 1u64 << 63;
        counter_after_drop.set(PAGE_END - 1);
        let id_last = reg_b
            .start(
                FetchRequest::get(Url::parse("https://b.test/last").unwrap()),
                (),
            )
            .unwrap();
        assert_eq!(id_last, PAGE_END - 1);
        assert!(matches!(
            reg_b.start(
                FetchRequest::get(Url::parse("https://b.test/overflow").unwrap()),
                ()
            ),
            Err(FetchError::TooManyRequests)
        ));

        drop(net_b);
        assert!(page_fetch_id_counter_for_jar(&jar).is_none());
    }
}
