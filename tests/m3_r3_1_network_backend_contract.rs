use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use browser_engine::document::Document;
use browser_engine::eventloop::ManualClock;
use browser_engine::net::fetch::MAX_BACKEND_ADMISSIONS;
use browser_engine::net::{
    FetchCompletion, FetchError, FetchId, FetchRequest, FetchResponse, LocalNetwork, ManualNetwork,
    MemoryLoader, NetworkBackend, OfflineNetwork, ThreadedNetwork, Url,
};
use browser_engine::SessionNetwork;

fn url(s: &str) -> Url {
    Url::parse(s).unwrap()
}
fn request() -> FetchRequest {
    FetchRequest::get(url("https://contract.test/item"))
}

#[test]
fn c3_public_backends_capacity_duplicate_and_forward_progress() {
    let manual = ManualNetwork::new();
    manual.set_auto_complete(true);
    let offline = OfflineNetwork::new();
    let local = LocalNetwork::new(Arc::new(MemoryLoader::new()));
    let threaded = ThreadedNetwork::new_single_hop(Arc::new(MemoryLoader::new()));
    for net in [&manual as &dyn NetworkBackend, &offline, &local, &threaded] {
        let limit = MAX_BACKEND_ADMISSIONS as u64;
        for id in 1..=limit {
            net.start(id, request()).unwrap();
        }
        assert!(matches!(
            net.start(1, request()),
            Err(FetchError::DuplicateRequestId(_))
        ));
        for id in limit + 1..limit + 1001 {
            assert_eq!(net.start(id, request()), Err(FetchError::TooManyRequests));
        }
        net.cancel(1);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut ids = Vec::new();
        while ids.len() < MAX_BACKEND_ADMISSIONS - 1 && Instant::now() < deadline {
            ids.extend(net.poll().into_iter().map(|c| c.id));
            if ids.len() < MAX_BACKEND_ADMISSIONS - 1 {
                net.wait(Duration::from_millis(20));
            }
        }
        ids.sort_unstable();
        assert_eq!(ids, (2..=limit).collect::<Vec<_>>());
        assert!(net.poll().is_empty());
        // Worker handles can finish just after sending their terminal result;
        // retry the fresh ID without allowing duplicate ownership.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match net.start(limit + 1001, request()) {
                Ok(()) => break,
                Err(FetchError::TooManyRequests) if Instant::now() < deadline => {
                    net.wait(Duration::from_millis(10));
                }
                other => panic!("forward progress failed: {other:?}"),
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = Vec::new();
        while got.is_empty() && Instant::now() < deadline {
            got.extend(net.poll());
            if got.is_empty() {
                net.wait(Duration::from_millis(20));
            }
        }
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, limit + 1001);
        assert!(net.poll().is_empty());
    }
    assert_eq!(manual.requests().len(), MAX_BACKEND_ADMISSIONS + 1);
}

#[derive(Default)]
struct Refusing {
    calls: Cell<usize>,
    cancels: Cell<usize>,
}
impl NetworkBackend for Refusing {
    fn start(&self, _id: FetchId, _request: FetchRequest) -> Result<(), FetchError> {
        self.calls.set(self.calls.get() + 1);
        Err(FetchError::TooManyRequests)
    }
    fn poll(&self) -> Vec<FetchCompletion> {
        Vec::new()
    }
    fn cancel(&self, _id: FetchId) {
        self.cancels.set(self.cancels.get() + 1);
    }
}

#[test]
fn c3_synchronous_refusal_settles_js_promises_once() {
    let loader = MemoryLoader::new();
    let mut doc = Document::from_html(
        r#"<script>
        fetch('/one').then(function(){console.log('unexpected');})
            .catch(function(){console.log('one rejected');});
        fetch('/two').then(function(){console.log('unexpected');})
            .catch(function(){console.log('two rejected');});
    </script>"#,
        &url("https://contract.test/page"),
        &loader,
    );
    let net = Rc::new(Refusing::default());
    doc.set_network(net.clone());
    doc.run_event_loop(0.0);
    doc.run_event_loop(1.0);
    assert_eq!(net.calls.get(), 2);
    assert_eq!(doc.runtime.console, vec!["one rejected", "two rejected"]);
    assert_eq!(doc.in_flight_requests(), 0);
    assert!(!doc.has_pending_network());
    assert_eq!(net.cancels.get(), 0);
}

struct RefuseAfterFirst {
    inner: ManualNetwork,
    calls: Cell<usize>,
}
impl NetworkBackend for RefuseAfterFirst {
    fn start(&self, id: FetchId, request: FetchRequest) -> Result<(), FetchError> {
        let n = self.calls.get();
        self.calls.set(n + 1);
        if n == 1 {
            return Err(FetchError::TooManyRequests);
        }
        self.inner.start(id, request)
    }
    fn poll(&self) -> Vec<FetchCompletion> {
        self.inner.poll()
    }
    fn cancel(&self, id: FetchId) {
        self.inner.cancel(id);
    }
    fn is_busy(&self) -> bool {
        self.inner.is_busy()
    }
}

#[test]
fn c3_accepted_redirect_continuation_refusal_is_terminal_once() {
    let transport = Rc::new(RefuseAfterFirst {
        inner: ManualNetwork::new(),
        calls: Cell::new(0),
    });
    let mut redirect = FetchResponse::synthetic(
        url("https://contract.test/start"),
        302,
        Some("text/plain"),
        Vec::new(),
    );
    redirect.headers.insert_raw("location", "/next");
    transport
        .inner
        .respond("https://contract.test/start", redirect);
    let session =
        SessionNetwork::with_new_state_redirecting(transport.clone(), Rc::new(ManualClock::new()));
    session
        .start(1, FetchRequest::get(url("https://contract.test/start")))
        .unwrap();
    assert!(transport.inner.complete(1));
    let results = session.poll();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, 1);
    assert!(matches!(
        &results[0].result,
        Err(FetchError::TooManyRequests)
    ));
    assert!(session.poll().is_empty());
    assert!(!session.is_busy());
    session.start(2, request()).unwrap();
    assert!(transport.inner.complete(2));
    assert_eq!(session.poll()[0].id, 2);
}
