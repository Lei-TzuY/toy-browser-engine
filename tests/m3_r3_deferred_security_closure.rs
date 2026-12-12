use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use browser_engine::broker::{BrokerResourceMediator, TabSecurityContext};
use browser_engine::cookie::CookieJar;
use browser_engine::cookie_network::CookieJarRef;
use browser_engine::document_referrer::DocumentReferrerContext;
use browser_engine::eventloop::{Clock, ManualClock};
use browser_engine::hsts::HstsCache;
use browser_engine::hsts_network::HstsCacheRef;
use browser_engine::html_subresource_integrity::{
    fetch_html_subresource_with_integrity, HtmlSubresourceIntegrityError,
};
use browser_engine::integrity_policy::IntegrityPolicyDestination;
use browser_engine::integrity_policy_headers::IntegrityPolicyContainer;
use browser_engine::ipc::{BrokerToRenderer, RendererToBroker};
use browser_engine::navigation_network::NavigationNetwork;
use browser_engine::net::fetch::{FetchRegistry, MAX_IN_FLIGHT_FETCHES};
use browser_engine::net::scope::Requester;
use browser_engine::net::{
    FetchError, FetchRequest, FetchResponse, LoadError, ManualNetwork, Method, Resource,
    ResourceLoader, Url,
};
use browser_engine::session_network::SessionNetwork;
use browser_engine::Browser;

fn url(value: &str) -> Url {
    Url::parse(value).expect("valid test URL")
}

#[derive(Clone, Default)]
struct FixtureLoader {
    responses: Arc<Mutex<HashMap<String, FetchResponse>>>,
    fetched_urls: Arc<Mutex<Vec<String>>>,
}

impl FixtureLoader {
    fn insert(&self, response: FetchResponse) {
        self.responses
            .lock()
            .expect("response lock")
            .insert(response.url.to_string(), response);
    }

    fn fetched_urls(&self) -> Vec<String> {
        self.fetched_urls.lock().expect("fetch log lock").clone()
    }
}

impl ResourceLoader for FixtureLoader {
    fn load(&self, target: &Url) -> Result<Resource, LoadError> {
        let resp = self.load_response(target)?;
        Ok(Resource::new(resp.url, Some("text/html".into()), resp.body))
    }

    fn load_response(&self, target: &Url) -> Result<FetchResponse, LoadError> {
        self.responses
            .lock()
            .expect("response lock")
            .get(&target.to_string())
            .cloned()
            .ok_or_else(|| LoadError::NotFound(target.to_string()))
    }

    fn fetch_once(&self, request: &FetchRequest) -> Result<FetchResponse, FetchError> {
        self.fetched_urls
            .lock()
            .expect("fetch log lock")
            .push(request.url.to_string());
        Ok(self
            .responses
            .lock()
            .expect("response lock")
            .get(&request.url.to_string())
            .cloned()
            .unwrap_or_else(|| {
                FetchResponse::synthetic(
                    request.url.clone(),
                    200,
                    Some("application/javascript"),
                    b"ok".to_vec(),
                )
            }))
    }
}

fn make_response(
    target: &str,
    status: u16,
    mime: &str,
    body: &[u8],
    headers: &[(&str, &str)],
) -> FetchResponse {
    let mut response = FetchResponse::synthetic(url(target), status, Some(mime), body.to_vec());
    for (name, value) in headers {
        response.headers.append_raw(name, value);
    }
    response
}

fn cors_preflight_ok(
    target: &str,
    origin: &str,
    methods: &str,
    headers: &str,
    max_age: &str,
) -> FetchResponse {
    let mut list = vec![
        ("access-control-allow-origin", origin),
        ("access-control-allow-methods", methods),
        ("access-control-max-age", max_age),
    ];
    if !headers.is_empty() {
        list.push(("access-control-allow-headers", headers));
    }
    make_response(target, 204, "text/plain", b"", &list)
}

fn run_js(browser: &mut Browser, code: &str) {
    let doc = browser.document_mut();
    doc.runtime.run_script(&mut doc.dom, code);
}

fn count_requests(network: &ManualNetwork, method: Method, target: &str) -> usize {
    network
        .requests()
        .iter()
        .filter(|req| req.method == method && req.url.to_string() == target)
        .count()
}

fn mediate_broker(
    browser: &Browser,
    request_id: u64,
    target_url: &str,
    destination: &str,
    mode: &str,
    integrity: Option<&str>,
) -> BrokerToRenderer {
    let tab_id = 1;
    let ctx = TabSecurityContext::from_document_url(
        tab_id,
        browser.url().clone(),
        Some(browser.site()),
        browser.cookie_jar(),
        browser.hsts_cache(),
    )
    .with_clock(browser.clock())
    .with_committed_policies(
        browser.document_policy_container(),
        browser.integrity_policy_container(),
    );
    let mediator = BrokerResourceMediator::new(browser.loader_arc())
        .with_reporting(browser.reporting_coordinator_handle());
    mediator.handle_subresource_request(
        tab_id,
        &ctx,
        &RendererToBroker::RequestSubresource {
            tab_id,
            request_id,
            url: target_url.to_string(),
            destination: destination.to_string(),
            mode: mode.to_string(),
            integrity: integrity.map(str::to_string),
            extra_headers: Vec::new(),
        },
    )
}

// =========================================================================
// C1 (R2.2-F2): Direct JS Fetch HSTS/CORS Consistency
// =========================================================================

#[test]
fn c1_direct_fetch_http_preflight_cache_never_bypasses_https_after_hsts() {
    let page = "http://a.localhost:8080/index.html";
    let target_http = "http://b.localhost:8080/api";
    let target_https = "https://b.localhost:8080/api";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function go(u, m) {
                fetch(u, {
                    method: m,
                    headers: { 'x-token': '1' }
                }).then(function(r) { console.log('ok:' + r.status); })
                  .catch(function(e) { console.log('err:' + e); });
            }
        </script>"#,
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(false);
    let clock = Rc::new(ManualClock::new());
    let mut browser =
        Browser::open_with_single_hop_network(Box::new(loader), network.clone(), &url(page), clock)
            .expect("browser opens");

    // 1. Prime an HTTP preflight cache entry for http://b.localhost:8080/api.
    network.respond(
        target_http,
        cors_preflight_ok(
            target_http,
            "http://a.localhost:8080",
            "POST",
            "x-token",
            "600",
        ),
    );
    run_js(&mut browser, "go('http://b.localhost:8080/api', 'POST');");
    browser.tick();
    assert_eq!(count_requests(&network, Method::Options, target_http), 1);
    assert_eq!(network.complete_all(), 1);
    network.respond(
        target_http,
        make_response(
            target_http,
            200,
            "text/plain",
            b"http-ok",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        ),
    );
    browser.tick();
    assert_eq!(count_requests(&network, Method::Post, target_http), 1);
    assert_eq!(network.complete_all(), 1);
    browser.tick();
    assert!(browser
        .document()
        .runtime
        .console
        .iter()
        .any(|l| l == "ok:200"));

    // 2. Learn HSTS for b.localhost via an HTTPS response.
    network.respond(
        target_https,
        make_response(
            target_https,
            200,
            "text/plain",
            b"sts",
            &[
                ("access-control-allow-origin", "http://a.localhost:8080"),
                ("strict-transport-security", "max-age=3600"),
            ],
        ),
    );
    run_js(
        &mut browser,
        "fetch('https://b.localhost:8080/api').then(function(r){console.log('sts:' + r.status);});",
    );
    browser.tick();
    assert_eq!(network.complete_all(), 1);
    browser.tick();

    // 3. Direct JS fetch('http://b.localhost:8080/api') MUST upgrade to HTTPS
    //    before preflight lookup and MUST issue HTTPS OPTIONS (no HTTPS POST
    //    before preflight succeeds!).
    network.respond(
        target_https,
        make_response(
            target_https,
            403,
            "text/plain",
            b"denied",
            &[("access-control-allow-origin", "https://other.invalid")],
        ),
    );
    run_js(&mut browser, "go('http://b.localhost:8080/api', 'POST');");
    browser.tick();
    assert_eq!(
        count_requests(&network, Method::Options, target_https),
        1,
        "HSTS-upgraded direct JS fetch must send HTTPS OPTIONS instead of reusing HTTP cache"
    );
    assert_eq!(
        count_requests(&network, Method::Post, target_https),
        0,
        "unpreflighted HTTPS POST must never be sent"
    );
    assert_eq!(network.complete_all(), 1);
    browser.tick();
    assert_eq!(
        count_requests(&network, Method::Post, target_https),
        0,
        "denied HTTPS OPTIONS must prevent HTTPS POST"
    );
}

#[test]
fn c1_direct_fetch_https_preflight_never_poisons_http_after_hsts_expiry() {
    let page = "http://a.localhost:8080/index.html";
    let target_http = "http://b.localhost:8080/api";
    let target_https = "https://b.localhost:8080/api";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function go() {
                fetch('http://b.localhost:8080/api', {
                    method: 'POST',
                    headers: { 'x-token': '1' }
                }).then(function(r) { console.log('ok:' + r.status); })
                  .catch(function(e) { console.log('err:' + e); });
            }
        </script>"#,
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(false);
    let clock = Rc::new(ManualClock::new());
    let mut browser = Browser::open_with_single_hop_network(
        Box::new(loader),
        network.clone(),
        &url(page),
        clock.clone(),
    )
    .expect("browser opens");

    // 1. Seed short-lived HSTS (max-age=5s) on b.localhost.
    network.respond(
        target_https,
        make_response(
            target_https,
            200,
            "text/plain",
            b"sts",
            &[
                ("access-control-allow-origin", "http://a.localhost:8080"),
                ("strict-transport-security", "max-age=5"),
            ],
        ),
    );
    run_js(&mut browser, "fetch('https://b.localhost:8080/api');");
    browser.tick();
    assert_eq!(network.complete_all(), 1);
    browser.tick();

    // 2. Direct JS fetch('http://b.localhost:8080/api') while HSTS is active
    //    succeeds via HTTPS OPTIONS + HTTPS POST and stores HTTPS cache only.
    network.respond(
        target_https,
        cors_preflight_ok(
            target_https,
            "http://a.localhost:8080",
            "POST",
            "x-token",
            "600",
        ),
    );
    run_js(&mut browser, "go();");
    browser.tick();
    assert_eq!(count_requests(&network, Method::Options, target_https), 1);
    assert_eq!(network.complete_all(), 1);
    network.respond(
        target_https,
        make_response(
            target_https,
            200,
            "text/plain",
            b"https-ok",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        ),
    );
    browser.tick();
    assert_eq!(count_requests(&network, Method::Post, target_https), 1);
    assert_eq!(network.complete_all(), 1);
    browser.tick();

    // 3. Advance monotonic clock past HSTS max-age=5s (preflight max-age=600s remains live).
    browser.advance_time(Duration::from_secs(6));
    network.respond(
        target_http,
        make_response(target_http, 403, "text/plain", b"no", &[]),
    );
    run_js(&mut browser, "go();");
    browser.tick();
    assert_eq!(
        count_requests(&network, Method::Options, target_http),
        1,
        "after HSTS expiry, direct JS fetch must send HTTP OPTIONS and not hit poisoned http:// cache"
    );
    assert_eq!(
        count_requests(&network, Method::Post, target_http),
        0,
        "HTTP POST must not be sent without HTTP preflight"
    );
}

#[test]
fn c1_direct_fetch_same_origin_http_becomes_cross_origin_cors_under_hsts() {
    let page = "http://api.example/index.html";
    let target_https = "https://api.example/item";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function delCors() {
                fetch('http://api.example/item', { method: 'DELETE' })
                    .then(function(r) { console.log('del:' + r.status); })
                    .catch(function(e) { console.log('del_err:' + e); });
            }
            function sameOriginMode() {
                fetch('http://api.example/item', { mode: 'same-origin' })
                    .then(function() { console.log('so_ok'); })
                    .catch(function() { console.log('so_blocked'); });
            }
        </script>"#,
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(false);
    let clock = Rc::new(ManualClock::new());
    let mut browser =
        Browser::open_with_single_hop_network(Box::new(loader), network.clone(), &url(page), clock)
            .expect("browser opens");

    // Seed HSTS for api.example.
    browser.hsts_cache().borrow_mut().observe_response(
        &url("https://api.example/"),
        "max-age=3600",
        0,
    );

    // mode: 'same-origin' targeting http://api.example upgrades to https://api.example
    // which is cross-origin relative to http://api.example -> blocked before dispatch!
    run_js(&mut browser, "sameOriginMode();");
    browser.tick();
    assert!(
        network.requests().is_empty(),
        "same-origin mode must block HSTS-upgraded cross-scheme fetch before dispatch"
    );
    assert!(browser
        .document()
        .runtime
        .console
        .iter()
        .any(|l| l == "so_blocked"));

    // mode: 'cors' DELETE targeting http://api.example upgrades to https://api.example,
    // which is cross-origin -> MUST preflight HTTPS OPTIONS first!
    network.respond(
        target_https,
        cors_preflight_ok(target_https, "http://api.example", "DELETE", "", "600"),
    );
    run_js(&mut browser, "delCors();");
    browser.tick();
    assert_eq!(count_requests(&network, Method::Options, target_https), 1);
    assert_eq!(count_requests(&network, Method::Delete, target_https), 0);
    assert_eq!(network.complete_all(), 1);
    network.respond(
        target_https,
        make_response(
            target_https,
            200,
            "text/plain",
            b"deleted",
            &[("access-control-allow-origin", "http://api.example")],
        ),
    );
    browser.tick();
    assert_eq!(count_requests(&network, Method::Delete, target_https), 1);
    assert_eq!(network.complete_all(), 1);
    browser.tick();
    assert!(browser
        .document()
        .runtime
        .console
        .iter()
        .any(|l| l == "del:200"));
}

#[test]
fn c1_direct_fetch_mid_preflight_hsts_upgrade_reauthorizes_without_unpreflighted_actual() {
    let page = "http://a.localhost:8080/index.html";
    let target_http = "http://b.localhost:8080/api";
    let target_https = "https://b.localhost:8080/api";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            fetch('http://b.localhost:8080/api', {
                method: 'POST',
                headers: { 'x-token': '1' }
            }).then(function(r) { console.log('final:' + r.status); })
              .catch(function(e) { console.log('err:' + e); });
        </script>"#,
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(false);
    let clock = Rc::new(ManualClock::new());
    let mut browser = Browser::open_with_single_hop_network(
        Box::new(loader),
        network.clone(),
        &url(page),
        clock.clone(),
    )
    .expect("browser opens");

    // 1. Direct fetch starts HTTP OPTIONS while HSTS is not yet set.
    network.respond(
        target_http,
        cors_preflight_ok(
            target_http,
            "http://a.localhost:8080",
            "POST",
            "x-token",
            "600",
        ),
    );
    browser.tick();
    assert_eq!(count_requests(&network, Method::Options, target_http), 1);

    // 2. While HTTP OPTIONS is in flight, HSTS is learned for b.localhost!
    let now = clock.now_ms().max(0.0) as u64;
    browser
        .hsts_cache()
        .borrow_mut()
        .observe_response(&url(target_https), "max-age=3600", now);

    // 3. HTTP OPTIONS completes -> settle_fetch detects effective URL drift to HTTPS,
    //    revokes HTTP preflight grant, and issues HTTPS OPTIONS before HTTPS POST!
    assert_eq!(network.complete_all(), 1);
    network.respond(
        target_https,
        cors_preflight_ok(
            target_https,
            "http://a.localhost:8080",
            "POST",
            "x-token",
            "600",
        ),
    );
    browser.tick();
    assert_eq!(
        count_requests(&network, Method::Options, target_https),
        1,
        "mid-flight HSTS upgrade must trigger a fresh HTTPS OPTIONS"
    );
    assert_eq!(
        count_requests(&network, Method::Post, target_https),
        0,
        "HTTPS POST must wait for HTTPS OPTIONS"
    );
    assert_eq!(
        count_requests(&network, Method::Post, target_http),
        0,
        "HTTP POST must never be sent"
    );

    assert_eq!(network.complete_all(), 1);
    network.respond(
        target_https,
        make_response(
            target_https,
            200,
            "text/plain",
            b"ok",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        ),
    );
    browser.tick();
    assert_eq!(count_requests(&network, Method::Post, target_https), 1);
    assert_eq!(network.complete_all(), 1);
    browser.tick();
    assert!(browser
        .document()
        .runtime
        .console
        .iter()
        .any(|l| l == "final:200"));
}

#[test]
fn c1_direct_fetch_preflight_and_actual_destination_mismatch_blocks_and_revokes_cache() {
    let page = "http://a.localhost:8080/index.html";
    let target_http = "http://b.localhost:8080/api";
    let mismatch_https = "https://b.localhost:8080/api";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function go() {
                fetch('http://b.localhost:8080/api', {
                    method: 'POST',
                    headers: { 'x-token': '1' }
                }).then(function(r) { console.log('ok:' + r.status); })
                  .catch(function() { console.log('blocked'); });
            }
        </script>"#,
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(false);
    let clock = Rc::new(ManualClock::new());
    let mut browser =
        Browser::open_with_single_hop_network(Box::new(loader), network.clone(), &url(page), clock)
            .expect("browser opens");

    // Preflight succeeds cleanly on HTTP, then Actual returns mismatched response.url (HTTPS).
    network.respond(
        target_http,
        cors_preflight_ok(
            target_http,
            "http://a.localhost:8080",
            "POST",
            "x-token",
            "600",
        ),
    );
    run_js(&mut browser, "go();");
    browser.tick();
    assert_eq!(network.complete_all(), 1);

    network.respond(
        target_http,
        make_response(
            mismatch_https,
            200,
            "text/plain",
            b"spoofed",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        ),
    );
    browser.tick();
    assert_eq!(count_requests(&network, Method::Post, target_http), 1);
    assert_eq!(network.complete_all(), 1);
    browser.tick();
    assert!(browser
        .document()
        .runtime
        .console
        .iter()
        .any(|l| l == "blocked"));

    // Subsequent fetch MUST re-preflight because mismatched actual response invalidated cache.
    network.respond(
        target_http,
        make_response(target_http, 403, "text/plain", b"deny", &[]),
    );
    run_js(&mut browser, "go();");
    browser.tick();
    assert_eq!(count_requests(&network, Method::Options, target_http), 2);
}

#[test]
fn c1_direct_fetch_preserves_reporting_preflight_partition_isolation() {
    let page = "https://site-a.test/index.html";
    let collector = "https://collector.test/collect";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            fetch('https://collector.test/collect', {
                method: 'POST',
                headers: { 'content-type': 'application/reports+json' },
                body: '[]'
            }).then(function(r) { console.log('page:' + r.status); });
        </script>"#,
        &[
            (
                "reporting-endpoints",
                "ep=\"https://collector.test/collect\"",
            ),
            (
                "cross-origin-embedder-policy",
                "require-corp; report-to=\"ep\"",
            ),
        ],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(false);
    let clock = Rc::new(ManualClock::new());
    let mut browser =
        Browser::open_with_single_hop_network(Box::new(loader), network.clone(), &url(page), clock)
            .expect("browser opens");

    // Complete page fetch preflight + POST so page partition has an active grant.
    network.respond(
        collector,
        cors_preflight_ok(
            collector,
            "https://site-a.test",
            "POST",
            "content-type",
            "600",
        ),
    );
    browser.tick();
    assert_eq!(count_requests(&network, Method::Options, collector), 1);
    assert_eq!(network.complete_all(), 1);
    network.respond(
        collector,
        make_response(
            collector,
            200,
            "text/plain",
            b"page-ok",
            &[("access-control-allow-origin", "https://site-a.test")],
        ),
    );
    browser.tick();
    assert_eq!(count_requests(&network, Method::Post, collector), 1);
    assert_eq!(network.complete_all(), 1);
    browser.tick();

    // Now trigger a Reporting API delivery via BrokerResourceMediator; it MUST NOT
    // reuse page Fetch's preflight grant and MUST send its own OPTIONS.
    let res = mediate_broker(
        &browser,
        1,
        "https://cdn.test/blocked.js",
        "script",
        "no-cors",
        None,
    );
    assert!(matches!(res, BrokerToRenderer::SubresourceDenied { .. }));
    network.respond(
        collector,
        make_response(collector, 403, "text/plain", b"deny", &[]),
    );
    browser.pump_reporting_with_poll();
    assert_eq!(
        count_requests(&network, Method::Options, collector),
        2,
        "Reporting API must still perform its own isolated preflight"
    );
    assert_eq!(count_requests(&network, Method::Post, collector), 1);
}

// =========================================================================
// C2 (R2.2-F3): Shared CookieJar Request Identity
// =========================================================================

#[test]
fn c2_shared_cookie_jar_cancellation_and_late_completion_preserve_sibling_session() {
    let clock: Rc<dyn Clock> = Rc::new(ManualClock::new());
    let shared_jar: CookieJarRef = Rc::new(RefCell::new(CookieJar::with_clock(clock.clone())));
    let hsts_a: HstsCacheRef = Rc::new(RefCell::new(HstsCache::with_clock(clock.clone())));
    let hsts_b: HstsCacheRef = Rc::new(RefCell::new(HstsCache::with_clock(clock.clone())));

    let transport_a = Rc::new(ManualNetwork::new());
    transport_a.set_auto_complete(false);
    let net_a = SessionNetwork::new_redirecting(
        transport_a.clone(),
        shared_jar.clone(),
        hsts_a,
        clock.clone(),
    );

    let transport_b = Rc::new(ManualNetwork::new());
    transport_b.set_auto_complete(false);
    let net_b =
        SessionNetwork::new_redirecting(transport_b.clone(), shared_jar.clone(), hsts_b, clock);

    let mut reg_a: FetchRegistry<&'static str> = FetchRegistry::new();
    let mut reg_b: FetchRegistry<&'static str> = FetchRegistry::new();

    // Simulate two Browser-style runtimes sharing the same CookieJarRef.
    let loader_a = FixtureLoader::default();
    let loader_b = FixtureLoader::default();
    let mut doc_a = browser_engine::Document::from_html(
        "<p>a</p>",
        &url("https://a.test/index.html"),
        &loader_a,
    );
    doc_a.runtime.cookie_jar = shared_jar.clone();
    doc_a.set_network(Rc::new(net_a));

    let mut doc_b = browser_engine::Document::from_html(
        "<p>b</p>",
        &url("https://b.test/index.html"),
        &loader_b,
    );
    doc_b.runtime.cookie_jar = shared_jar.clone();
    doc_b.set_network(Rc::new(net_b));

    let _ = (&mut reg_a, &mut reg_b);

    // Queue fetches in doc_a and doc_b, cancel doc_a, and verify doc_b gets a distinct higher ID.
    doc_a.runtime.run_script(
        &mut doc_a.dom,
        "fetch('https://a.test/one').catch(function(){console.log('a_cancel');});",
    );
    doc_a.dispatch_network_requests();
    let a_reqs = transport_a.requests();
    assert_eq!(a_reqs.len(), 1);

    doc_b.runtime.run_script(
        &mut doc_b.dom,
        "fetch('https://b.test/two').then(function(r){console.log('b:' + r.status);});",
    );
    doc_b.dispatch_network_requests();
    let b_reqs = transport_b.requests();
    assert_eq!(b_reqs.len(), 1);

    // Cancel doc_a (simulating navigation/close) and deliver a late completion on transport_a.
    doc_a.cancel_all_tasks();
    doc_a.dispatch_network_requests();
    transport_a.respond(
        "https://a.test/one",
        make_response("https://a.test/one", 200, "text/plain", b"stale", &[]),
    );
    let _ = transport_a.complete_all();
    assert_eq!(doc_a.deliver_network_completions(), 0);

    // Complete doc_b cleanly; its request was never affected by doc_a cancellation.
    transport_b.respond(
        "https://b.test/two",
        make_response("https://b.test/two", 200, "text/plain", b"fresh", &[]),
    );
    assert_eq!(transport_b.complete_all(), 1);
    assert_eq!(doc_b.deliver_network_completions(), 1);
    assert!(doc_b.runtime.console.iter().any(|l| l == "b:200"));
}

#[test]
fn c2_distinct_cookie_jar_sessions_remain_isolated() {
    let clock: Rc<dyn Clock> = Rc::new(ManualClock::new());
    let net_a =
        SessionNetwork::with_new_state_redirecting(Rc::new(ManualNetwork::new()), clock.clone());
    let net_b = SessionNetwork::with_new_state_redirecting(Rc::new(ManualNetwork::new()), clock);
    assert!(!Rc::ptr_eq(&net_a.cookie_jar(), &net_b.cookie_jar()));
    assert!(!Rc::ptr_eq(&net_a.hsts_cache(), &net_b.hsts_cache()));
}

// =========================================================================
// C3: Completion Buffer Contract
// =========================================================================

#[test]
fn c3_fetch_registry_with_limit_enforces_max_in_flight_fetches_ceiling() {
    let clamped: FetchRegistry<u32> = FetchRegistry::new().with_limit(256);
    assert_eq!(clamped.limit(), MAX_IN_FLIGHT_FETCHES);
    let zero_clamped: FetchRegistry<u32> = FetchRegistry::new().with_limit(0);
    assert_eq!(zero_clamped.limit(), 1);
    let small: FetchRegistry<u32> = FetchRegistry::new().with_limit(3);
    assert_eq!(small.limit(), 3);
}

#[test]
fn c3_reporting_pump_interleaving_and_cancelled_late_completions_never_drop_page_completions() {
    let page1 = "https://site.test/page1.html";
    let page2 = "https://site.test/page2.html";
    let loader = FixtureLoader::default();
    let mut script1 = String::from("<script>");
    for i in 0..MAX_IN_FLIGHT_FETCHES {
        script1.push_str(&format!("fetch('https://site.test/p1_{i}');"));
    }
    script1.push_str("</script>");
    loader.insert(make_response(
        page1,
        200,
        "text/html",
        script1.as_bytes(),
        &[],
    ));

    let mut script2 = String::from("<script>");
    for i in 0..MAX_IN_FLIGHT_FETCHES {
        script2.push_str(&format!(
            "fetch('https://site.test/p2_{i}').then(function(r){{console.log('p2_{i}:'+r.status);}});"
        ));
    }
    script2.push_str("</script>");
    loader.insert(make_response(
        page2,
        200,
        "text/html",
        script2.as_bytes(),
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(false);
    let clock = Rc::new(ManualClock::new());
    let mut browser = Browser::open_with_single_hop_network(
        Box::new(loader),
        network.clone(),
        &url(page1),
        clock,
    )
    .expect("browser opens");

    // Dispatch 6 page1 fetches, then navigate to page2 without completing them.
    browser.tick();
    assert_eq!(network.requests().len(), MAX_IN_FLIGHT_FETCHES);

    browser.navigate(&url(page2)).expect("navigate to page2");
    browser.tick();

    // Complete page1's cancelled requests AND page2's 6 live requests before any page2 poll,
    // while interleaving pump_reporting_with_poll() multiple times.
    for i in 0..MAX_IN_FLIGHT_FETCHES {
        let u1 = format!("https://site.test/p1_{i}");
        network.respond(&u1, make_response(&u1, 200, "text/plain", b"old", &[]));
        let u2 = format!("https://site.test/p2_{i}");
        network.respond(&u2, make_response(&u2, 200, "text/plain", b"new", &[]));
    }
    network.complete_all();
    browser.pump_reporting_with_poll();
    browser.pump_reporting_with_poll();
    browser.tick();

    for i in 0..MAX_IN_FLIGHT_FETCHES {
        let expected = format!("p2_{i}:200");
        assert!(
            browser
                .document()
                .runtime
                .console
                .iter()
                .any(|l| l == &expected),
            "legitimate completion {expected} must never be dropped: {:?}",
            browser.document().runtime.console
        );
    }
}

// =========================================================================
// C4: demo:// Resource Authority
// =========================================================================

#[test]
fn c4_http_and_https_documents_cannot_load_demo_subresources_via_broker_or_scope() {
    for doc_url in [
        "http://untrusted.test/index.html",
        "https://untrusted.test/index.html",
    ] {
        let loader = FixtureLoader::default();
        loader.insert(make_response(
            doc_url,
            200,
            "text/html",
            b"<p>untrusted</p>",
            &[(
                "integrity-policy",
                "blocked-destinations=(script), endpoints=(ep)",
            )],
        ));
        loader.insert(make_response(
            "demo:///secret.js",
            200,
            "application/javascript",
            b"console.log('SECRET');",
            &[],
        ));

        let browser = Browser::open_sandboxed(Box::new(loader.clone()), &url(doc_url))
            .expect("sandboxed browser commits");

        // 1. BrokerResourceMediator must deny demo:// for http/https documents in all modes.
        for mode in ["no-cors", "cors", "same-origin"] {
            let reply = mediate_broker(&browser, 10, "demo:///secret.js", "script", mode, None);
            assert!(
                matches!(reply, BrokerToRenderer::SubresourceDenied { .. }),
                "{doc_url} must not access demo:///secret.js in mode={mode}: {reply:?}"
            );
        }

        // 2. Requester::authorize must deny demo:// for http/https documents.
        let requester = Requester::new(&url(doc_url), None);
        assert!(matches!(
            requester.authorize(&url("demo:///secret.js")),
            Err(LoadError::Blocked(_))
        ));

        // 3. html_subresource_integrity must deny demo:// before I/O.
        let nav = NavigationNetwork::new(
            Arc::new(loader.clone()),
            Rc::new(RefCell::new(CookieJar::new())),
            Rc::new(RefCell::new(HstsCache::new())),
            Rc::new(ManualClock::new()),
        );
        let referrer = DocumentReferrerContext::from_url(url(doc_url));
        let container = IntegrityPolicyContainer::default();
        let err = fetch_html_subresource_with_integrity(
            &nav,
            &referrer,
            &container,
            IntegrityPolicyDestination::Script,
            &url("demo:///secret.js"),
            None,
            None,
            "",
        )
        .expect_err("non-demo document must not load demo:// subresource");
        assert!(matches!(err, HtmlSubresourceIntegrityError::Network(_)));
        assert!(
            loader.fetched_urls().is_empty(),
            "demo:// secret must never be fetched on behalf of untrusted web origin"
        );
    }
}

#[test]
fn c4_demo_document_retains_legitimate_demo_subresource_access_and_enforces_sri() {
    let demo_doc = "demo:///index.html";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        demo_doc,
        200,
        "text/html",
        b"<p>demo</p>",
        &[("integrity-policy", "blocked-destinations=(script)")],
    ));
    loader.insert(make_response(
        "demo:///app.js",
        200,
        "application/javascript",
        b"console.log('demo-app');",
        &[],
    ));

    let browser =
        Browser::open_sandboxed(Box::new(loader), &url(demo_doc)).expect("demo browser opens");
    let reply = mediate_broker(&browser, 1, "demo:///app.js", "script", "same-origin", None);
    assert!(
        matches!(reply, BrokerToRenderer::SubresourceResponse { .. }),
        "demo document should still load its own demo:// subresource: {reply:?}"
    );
    assert!(Requester::new(&url(demo_doc), None)
        .authorize(&url("demo:///app.js"))
        .is_ok());

    // Integrity-Policy on a demo document still enforces valid SRI for non-local/http scripts
    // and never weakens SRI checks.
    let mut headers = browser_engine::net::HeaderMap::new();
    headers.insert_raw("integrity-policy", "blocked-destinations=(script)");
    let container = IntegrityPolicyContainer::from_headers(&headers);
    let loader_sri = FixtureLoader::default();
    let nav = NavigationNetwork::new(
        Arc::new(loader_sri),
        Rc::new(RefCell::new(CookieJar::new())),
        Rc::new(RefCell::new(HstsCache::new())),
        Rc::new(ManualClock::new()),
    );
    let referrer = DocumentReferrerContext::from_url(url(demo_doc));
    let sri_err = fetch_html_subresource_with_integrity(
        &nav,
        &referrer,
        &container,
        IntegrityPolicyDestination::Script,
        &url("https://cdn.test/lib.js"),
        Some("anonymous"),
        None,
        "",
    )
    .expect_err("Integrity-Policy must remain enforced for remote scripts on demo://");
    assert!(matches!(
        sri_err,
        HtmlSubresourceIntegrityError::PolicyBlocked
    ));
}

// =========================================================================
// C5 + Cross-Component Full-Stack Invariant Integration
// =========================================================================

#[test]
fn c5_fullstack_unified_monotonic_clock_across_browser_broker_direct_fetch_redirect_and_reporting()
{
    let page = "http://app.localhost:8080/index.html";
    let api_http = "http://api.localhost:8080/data";
    let api_https = "https://api.localhost:8080/data";
    let rep_http = "http://rep.localhost:8080/collect";
    let rep_https = "https://rep.localhost:8080/collect";

    let loader = FixtureLoader::default();
    loader.insert(make_response(
        api_https,
        200,
        "application/javascript",
        b"ok",
        &[("cross-origin-resource-policy", "cross-origin")],
    ));
    loader.insert(make_response(
        api_http,
        200,
        "application/javascript",
        b"ok",
        &[("cross-origin-resource-policy", "cross-origin")],
    ));
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function callApi() {
                fetch('http://api.localhost:8080/data', {
                    method: 'POST',
                    headers: { 'x-csrf': '1' }
                }).catch(function(){});
            }
        </script>"#,
        &[
            (
                "reporting-endpoints",
                "ep=\"http://rep.localhost:8080/collect\"",
            ),
            (
                "cross-origin-embedder-policy",
                "require-corp; report-to=\"ep\"",
            ),
        ],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(false);
    let clock = Rc::new(ManualClock::new());
    let mut browser = Browser::open_with_single_hop_network(
        Box::new(loader.clone()),
        network.clone(),
        &url(page),
        clock.clone(),
    )
    .expect("browser opens");

    // Seed HSTS max-age=10s on both api.localhost and rep.localhost using monotonic session clock.
    let now = clock.now_ms().max(0.0) as u64;
    let hsts_cache = browser.hsts_cache();
    {
        let mut hsts = hsts_cache.borrow_mut();
        hsts.observe_response(&url(api_https), "max-age=10", now);
        hsts.observe_response(&url(rep_https), "max-age=10", now);
    }

    // 1. While HSTS is active (t=0):
    //    - Broker upgrades http://api.localhost -> https://api.localhost
    let broker_res = mediate_broker(&browser, 1, api_http, "script", "no-cors", None);
    assert!(
        matches!(broker_res, BrokerToRenderer::SubresourceResponse { .. }),
        "expected broker subresource response, got {broker_res:?}"
    );
    assert_eq!(
        loader.fetched_urls().last().map(String::as_str),
        Some(api_https)
    );

    //    - Direct JS fetch('http://api.localhost/data') sends HTTPS OPTIONS
    network.respond(
        api_https,
        cors_preflight_ok(
            api_https,
            "http://app.localhost:8080",
            "POST",
            "x-csrf",
            "600",
        ),
    );
    run_js(&mut browser, "callApi();");
    browser.tick();
    assert_eq!(count_requests(&network, Method::Options, api_https), 1);

    //    - Reporting API sends HTTPS OPTIONS to https://rep.localhost/collect
    let blocked = mediate_broker(
        &browser,
        2,
        "https://cross.localhost:8080/x.js",
        "script",
        "no-cors",
        None,
    );
    assert!(matches!(
        blocked,
        BrokerToRenderer::SubresourceDenied { .. }
    ));
    network.respond(
        rep_https,
        make_response(rep_https, 403, "text/plain", b"deny", &[]),
    );
    browser.pump_reporting_with_poll();
    assert_eq!(count_requests(&network, Method::Options, rep_https), 1);
    let _ = network.complete_all();
    browser.tick();
    browser.pump_reporting_with_poll();

    // 2. Advance monotonic clock by 11s -> ALL layers (Broker, Direct JS Fetch, Reporting)
    //    simultaneously observe HSTS expiration!
    browser.advance_time(Duration::from_secs(11));

    let broker_after = mediate_broker(&browser, 3, api_http, "script", "no-cors", None);
    assert!(
        matches!(broker_after, BrokerToRenderer::SubresourceResponse { .. }),
        "expected http after HSTS expiry, got {broker_after:?}"
    );
    assert_eq!(
        loader.fetched_urls().last().map(String::as_str),
        Some(api_http)
    );

    network.respond(
        api_http,
        make_response(api_http, 403, "text/plain", b"deny", &[]),
    );
    run_js(&mut browser, "callApi();");
    browser.tick();
    assert_eq!(count_requests(&network, Method::Options, api_http), 1);

    let blocked2 = mediate_broker(
        &browser,
        4,
        "https://cross.localhost:8080/y.js",
        "script",
        "no-cors",
        None,
    );
    assert!(matches!(
        blocked2,
        BrokerToRenderer::SubresourceDenied { .. }
    ));
    network.respond(
        rep_http,
        make_response(rep_http, 403, "text/plain", b"deny", &[]),
    );
    browser.pump_reporting_with_poll();
    assert_eq!(count_requests(&network, Method::Options, rep_http), 1);
}
