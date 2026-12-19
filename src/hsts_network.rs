// ============================================================
//  hsts_network.rs — HSTS enforcement around NetworkBackend
// ============================================================

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use crate::eventloop::Clock;
use crate::hsts::HstsCache;
use crate::net::{FetchCompletion, FetchError, FetchId, FetchRequest, NetworkBackend};

/// Shared HSTS state for one browser session/profile.
pub type HstsCacheRef = Rc<RefCell<HstsCache>>;

/// Applies learned HTTP Strict Transport Security state at the network boundary.
///
/// The wrapped backend remains transport-only. This decorator owns the two
/// user-agent policy transitions required by RFC 6797:
///
/// - before dispatch, expired Known HSTS Host state is evicted and an HTTP
///   request to a still-known HSTS Host is rewritten to HTTPS (including the
///   RFC port mapping performed by [`HstsCache`]);
/// - after a successful HTTPS response arrives, the first
///   `Strict-Transport-Security` field is processed into the shared cache.
///
/// Keeping HSTS here means every caller of the decorated backend gets the same
/// policy without teaching JavaScript, cookies, or an individual HTTP client
/// about HSTS.
pub struct HstsNetwork {
    inner: Rc<dyn NetworkBackend>,
    cache: HstsCacheRef,
    clock: Rc<dyn Clock>,
    active_ids: RefCell<HashSet<FetchId>>,
}

impl HstsNetwork {
    pub fn new(
        inner: Rc<dyn NetworkBackend>,
        cache: HstsCacheRef,
        clock: Rc<dyn Clock>,
    ) -> HstsNetwork {
        if !cache.borrow().has_bound_clock() {
            cache.borrow_mut().bind_clock(clock.clone());
        }
        HstsNetwork {
            inner,
            cache,
            clock,
            active_ids: RefCell::new(HashSet::new()),
        }
    }

    pub fn with_new_cache(inner: Rc<dyn NetworkBackend>, clock: Rc<dyn Clock>) -> HstsNetwork {
        HstsNetwork::new(
            inner,
            Rc::new(RefCell::new(HstsCache::with_clock(clock.clone()))),
            clock,
        )
    }

    pub fn cache(&self) -> HstsCacheRef {
        self.cache.clone()
    }

    pub fn inner(&self) -> &Rc<dyn NetworkBackend> {
        &self.inner
    }

    fn now_ms(&self) -> u64 {
        self.clock.now_ms().max(0.0) as u64
    }

    fn prepare_request(&self, mut request: FetchRequest) -> FetchRequest {
        request.url = self
            .cache
            .borrow_mut()
            .upgrade_url_purging(&request.url, self.now_ms());
        request
    }

    fn absorb_completion(&self, completion: &mut FetchCompletion) {
        let Ok(response) = &mut completion.result else {
            return;
        };

        // RFC 6797 §8.1 requires a UA receiving duplicate STS fields over
        // secure transport to process only the first one. HeaderMap::get()
        // would join duplicates with a comma, so inspect the ordered fields.
        let first_sts = response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("strict-transport-security"))
            .map(|(_, value)| value.to_string());

        if let Some(value) = first_sts {
            self.cache
                .borrow_mut()
                .observe_response(&response.url, &value, self.now_ms());
        }
    }
}

impl NetworkBackend for HstsNetwork {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        {
            let active = self.active_ids.borrow();
            crate::net::check_backend_admission(
                id,
                active.contains(&id),
                active.len(),
                crate::net::fetch::MAX_BACKEND_ADMISSIONS,
            )?;
        }
        self.inner.start(id, self.prepare_request(request))?;
        self.active_ids.borrow_mut().insert(id);
        Ok(())
    }

    fn poll(&self) -> Vec<FetchCompletion> {
        let mut completions = self.inner.poll();
        completions.retain(|completion| self.active_ids.borrow_mut().remove(&completion.id));
        for completion in &mut completions {
            self.absorb_completion(completion);
        }
        completions
    }

    fn cancel(&self, id: FetchId) {
        if self.active_ids.borrow_mut().remove(&id) {
            self.inner.cancel(id);
        }
    }

    fn is_busy(&self) -> bool {
        !self.active_ids.borrow().is_empty() || self.inner.is_busy()
    }

    fn wait(&self, timeout: Duration) -> bool {
        self.inner.wait(timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eventloop::ManualClock;
    use crate::net::{ManualNetwork, Url};

    fn url(input: &str) -> Url {
        Url::parse(input).unwrap()
    }

    #[test]
    fn request_boundary_evicts_expired_entries_before_hsts_lookup() {
        let clock = Rc::new(ManualClock::new());
        let transport = Rc::new(ManualNetwork::new());
        let network = HstsNetwork::with_new_cache(transport, clock.clone());

        network.cache().borrow_mut().observe_response(
            &url("https://expired.test/"),
            "max-age=1",
            0,
        );
        assert_eq!(network.cache().borrow().len(), 1);

        clock.set(1_000.0);
        let prepared = network.prepare_request(FetchRequest::get(url("http://expired.test/data")));

        assert_eq!(prepared.url.to_string(), "http://expired.test/data");
        assert!(network.cache().borrow().is_empty());
    }

    #[test]
    fn request_boundary_never_upgrades_legacy_ipv4_spelling() {
        let clock = Rc::new(ManualClock::new());
        let transport = Rc::new(ManualNetwork::new());
        let network = HstsNetwork::with_new_cache(transport, clock);

        assert!(!network.cache().borrow_mut().observe_response(
            &url("https://2130706433/"),
            "max-age=60",
            0,
        ));
        assert!(network.cache().borrow().is_empty());
        let prepared = network.prepare_request(FetchRequest::get(url("http://2130706433/data")));
        assert_eq!(prepared.url.to_string(), "http://2130706433/data");
    }
}
