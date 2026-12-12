use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use browser_engine::broker::{BrokerResourceMediator, TabSecurityContext};
use browser_engine::cookie::CookieJar;
use browser_engine::eventloop::RealClock;
use browser_engine::hsts::HstsCache;
use browser_engine::ipc::{BrokerToRenderer, RendererToBroker};
use browser_engine::net::{
    FetchError, FetchRequest, FetchResponse, LoadError, Resource, ResourceLoader, Url,
};

struct RedirectLoader {
    final_acao: &'static str,
    requests: Mutex<Vec<FetchRequest>>,
}

impl RedirectLoader {
    fn new(final_acao: &'static str) -> Self {
        Self {
            final_acao,
            requests: Mutex::new(Vec::new()),
        }
    }
}

impl ResourceLoader for RedirectLoader {
    fn load(&self, url: &Url) -> Result<Resource, LoadError> {
        Err(LoadError::NotFound(url.to_string()))
    }

    fn fetch_once(&self, request: &FetchRequest) -> Result<FetchResponse, FetchError> {
        self.requests.lock().unwrap().push(request.clone());
        if request.url.host() == "first.test" {
            let mut response = FetchResponse::synthetic(request.url.clone(), 302, None, Vec::new());
            response
                .headers
                .insert_raw("location", "https://second.test/final.js");
            response
                .headers
                .insert_raw("access-control-allow-origin", "https://app.test");
            Ok(response)
        } else if request.url.host() == "second.test" {
            let mut response = FetchResponse::synthetic(
                request.url.clone(),
                200,
                Some("text/javascript"),
                b"/* synthetic final response */".to_vec(),
            );
            response
                .headers
                .insert_raw("access-control-allow-origin", self.final_acao);
            Ok(response)
        } else {
            Err(FetchError::Blocked("unexpected test host".into()))
        }
    }
}

fn context(url: &str) -> TabSecurityContext {
    let clock = Rc::new(RealClock::new());
    TabSecurityContext::from_document_url(
        1,
        Url::parse(url).unwrap(),
        None,
        Rc::new(RefCell::new(CookieJar::with_clock(clock))),
        Rc::new(RefCell::new(HstsCache::new())),
    )
}

fn request() -> RendererToBroker {
    RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 77,
        url: "https://first.test/redirect.js".into(),
        destination: "script".into(),
        mode: "cors".into(),
        integrity: None,
        extra_headers: Vec::new(),
    }
}

#[test]
fn cross_origin_redirect_taints_origin_and_final_response_must_allow_null() {
    let loader = Arc::new(RedirectLoader::new("null"));
    let mediator = BrokerResourceMediator::new(loader.clone());
    let ctx = context("https://app.test/index.html");

    let reply = mediator.handle_subresource_request(1, &ctx, &request());
    assert!(
        matches!(
            reply,
            BrokerToRenderer::SubresourceResponse {
                request_id: 77,
                status: 200,
                ..
            }
        ),
        "expected final response authorized for opaque origin, got {reply:?}"
    );

    let requests = loader.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].headers.get("origin").as_deref(),
        Some("https://app.test")
    );
    assert_eq!(
        requests[1].headers.get("origin").as_deref(),
        Some("null"),
        "the second hop must carry the tainted Origin"
    );
}

#[test]
fn cross_origin_redirect_rejects_final_response_that_only_allows_original_origin() {
    let loader = Arc::new(RedirectLoader::new("https://app.test"));
    let mediator = BrokerResourceMediator::new(loader);
    let ctx = context("https://app.test/index.html");

    let reply = mediator.handle_subresource_request(1, &ctx, &request());
    assert!(
        matches!(reply, BrokerToRenderer::SubresourceDenied { request_id: 77, ref reason } if reason.contains("CORS")),
        "the original origin must not survive a cross-origin redirect: {reply:?}"
    );
}
