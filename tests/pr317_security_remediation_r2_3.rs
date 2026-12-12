use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use browser_engine::broker::{BrokerResourceMediator, TabSecurityContext};
use browser_engine::eventloop::ManualClock;
use browser_engine::ipc::{BrokerToRenderer, RendererToBroker};
use browser_engine::net::{
    FetchError, FetchRequest, FetchResponse, LoadError, ManualNetwork, Method, Resource,
    ResourceLoader, Url,
};
use browser_engine::Browser;

fn url(value: &str) -> Url {
    Url::parse(value).expect("valid URL")
}

#[derive(Clone, Default)]
struct FixtureLoader {
    responses: Arc<Mutex<HashMap<String, FetchResponse>>>,
}

impl FixtureLoader {
    fn insert(&self, response: FetchResponse) {
        self.responses
            .lock()
            .expect("response lock")
            .insert(response.url.to_string(), response);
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

fn mediate_broker(
    browser: &Browser,
    request_id: u64,
    target_url: &str,
    destination: &str,
    mode: &str,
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
            integrity: None,
            extra_headers: Vec::new(),
        },
    )
}

fn count_requests(network: &ManualNetwork, method: Method, target: &str) -> usize {
    network
        .requests()
        .iter()
        .filter(|req| req.method == method && req.url.to_string() == target)
        .count()
}

// =========================================================================
// R2.3 Phase A: Close R2.2-F1a (HTTP preflight cache -> HTTPS bypass)
// =========================================================================

#[test]
fn r2_3_f1a_session_redirect_http_cache_never_bypasses_https_preflight_after_hsts() {
    let page = "http://a.localhost:8080/index.html";
    let ep_http = "http://b.localhost:8080/collect";
    let ep_https = "https://b.localhost:8080/collect";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function go(path) {
                fetch('http://a.localhost:8080/' + path, {
                    method: 'POST',
                    headers: { 'content-type': 'application/reports+json' },
                    body: '[]'
                }).then(function(r) { console.log('ok:' + r.status); })
                  .catch(function() { console.log('err'); });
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

    // 1. Populate page SessionRedirectNetwork preflight cache for http://b.localhost:8080/collect.
    run_js(&mut browser, "go('redir1')");
    browser.tick();
    let (id1, u1) = network.pending()[0].clone();
    assert_eq!(u1, "http://a.localhost:8080/redir1");
    assert!(network.complete_with(
        id1,
        Ok(make_response(
            "http://a.localhost:8080/redir1",
            307,
            "text/plain",
            b"",
            &[("location", ep_http)],
        )),
    ));
    browser.tick();

    let (opt_http_id, opt_http_url) = network.pending()[0].clone();
    assert_eq!(opt_http_url, ep_http);
    assert!(network.complete_with(
        opt_http_id,
        Ok(cors_preflight_ok(
            ep_http,
            "http://a.localhost:8080",
            "POST",
            "content-type",
            "600",
        )),
    ));
    browser.tick();

    let (post_http_id, post_http_url) = network.pending()[0].clone();
    assert_eq!(post_http_url, ep_http);
    assert!(network.complete_with(
        post_http_id,
        Ok(make_response(
            ep_http,
            204,
            "text/plain",
            b"",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        )),
    ));
    browser.tick();
    assert_eq!(browser.document().runtime.console, vec!["ok:204"]);

    // 2. Teach HSTS for b.localhost:8080. The prior http:// preflight grant must NOT apply to https://.
    assert!(browser.hsts_cache().borrow_mut().observe_response(
        &url("https://b.localhost:8080/"),
        "max-age=600",
        0,
    ));

    run_js(&mut browser, "go('redir2')");
    browser.tick();
    let (id2, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id2,
        Ok(make_response(
            "http://a.localhost:8080/redir2",
            307,
            "text/plain",
            b"",
            &[("location", ep_http)],
        )),
    ));
    browser.tick();

    assert_eq!(
        count_requests(&network, Method::Options, ep_https),
        1,
        "HSTS upgrade must require a fresh HTTPS OPTIONS preflight: {:?}",
        network.requests()
    );
    assert_eq!(
        count_requests(&network, Method::Post, ep_https),
        0,
        "POST to HTTPS must NOT be dispatched before HTTPS preflight succeeds: {:?}",
        network.requests()
    );

    // Rejecting HTTPS OPTIONS must block POST completely.
    let (opt_https_deny, opt_https_deny_url) = network.pending()[0].clone();
    assert_eq!(opt_https_deny_url, ep_https);
    assert!(network.complete_with(
        opt_https_deny,
        Ok(make_response(ep_https, 204, "text/plain", b"", &[])),
    ));
    browser.tick();
    assert_eq!(count_requests(&network, Method::Post, ep_https), 0);
    assert_eq!(browser.document().runtime.console, vec!["ok:204", "err"]);

    // 3. Approving a fresh HTTPS OPTIONS dispatches POST and populates https:// cache entry.
    run_js(&mut browser, "go('redir3')");
    browser.tick();
    let (id3, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id3,
        Ok(make_response(
            "http://a.localhost:8080/redir3",
            307,
            "text/plain",
            b"",
            &[("location", ep_http)],
        )),
    ));
    browser.tick();

    let (opt_https_ok, opt_https_ok_url) = network.pending()[0].clone();
    assert_eq!(opt_https_ok_url, ep_https);
    assert!(network.complete_with(
        opt_https_ok,
        Ok(cors_preflight_ok(
            ep_https,
            "http://a.localhost:8080",
            "POST",
            "content-type",
            "600",
        )),
    ));
    browser.tick();

    let (post_https_id, post_https_url) = network.pending()[0].clone();
    assert_eq!(post_https_url, ep_https);
    assert!(network.complete_with(
        post_https_id,
        Ok(make_response(
            ep_https,
            204,
            "text/plain",
            b"",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        )),
    ));
    browser.tick();
    assert_eq!(count_requests(&network, Method::Post, ep_https), 1);

    // 4. Subsequent HTTPS redirect hits the valid https:// preflight cache without extra OPTIONS.
    run_js(&mut browser, "go('redir4')");
    browser.tick();
    let (id4, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id4,
        Ok(make_response(
            "http://a.localhost:8080/redir4",
            307,
            "text/plain",
            b"",
            &[("location", ep_http)],
        )),
    ));
    browser.tick();

    let (post_cached_id, post_cached_url) = network.pending()[0].clone();
    assert_eq!(post_cached_url, ep_https);
    assert!(network.complete_with(
        post_cached_id,
        Ok(make_response(
            ep_https,
            204,
            "text/plain",
            b"",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        )),
    ));
    browser.tick();
    assert_eq!(count_requests(&network, Method::Options, ep_https), 2);
    assert_eq!(count_requests(&network, Method::Post, ep_https), 2);
}

// =========================================================================
// R2.3 Phase A: Close R2.2-F1b (HTTPS preflight cache poisoning http://)
// =========================================================================

#[test]
fn r2_3_f1b_session_redirect_https_preflight_never_poisons_http_cache_after_hsts_expiry() {
    let page = "http://a.localhost:8080/index.html";
    let ep_http = "http://b.localhost:8080/collect";
    let ep_https = "https://b.localhost:8080/collect";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function go(path) {
                fetch('http://a.localhost:8080/' + path, {
                    method: 'POST',
                    headers: { 'content-type': 'application/reports+json' },
                    body: '[]'
                }).then(function(r) { console.log('ok:' + r.status); })
                  .catch(function() { console.log('err'); });
            }
        </script>"#,
        &[
            (
                "Reporting-Endpoints",
                r#"ep="http://b.localhost:8080/collect""#,
            ),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(ep)",
            ),
        ],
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

    // 1. Learn 1-second HSTS at t=0.
    assert!(browser.hsts_cache().borrow_mut().observe_response(
        &url("https://b.localhost:8080/"),
        "max-age=1",
        0,
    ));

    // 2. SessionRedirectNetwork executes OPTIONS https://b.localhost:8080/collect with max-age=600.
    run_js(&mut browser, "go('redir1')");
    browser.tick();
    let (id1, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id1,
        Ok(make_response(
            "http://a.localhost:8080/redir1",
            307,
            "text/plain",
            b"",
            &[("location", ep_http)],
        )),
    ));
    browser.tick();

    let (opt_https_id, opt_https_url) = network.pending()[0].clone();
    assert_eq!(opt_https_url, ep_https);
    assert!(network.complete_with(
        opt_https_id,
        Ok(cors_preflight_ok(
            ep_https,
            "http://a.localhost:8080",
            "POST",
            "content-type",
            "600",
        )),
    ));
    browser.tick();

    let (post_https_id, post_https_url) = network.pending()[0].clone();
    assert_eq!(post_https_url, ep_https);
    assert!(network.complete_with(
        post_https_id,
        Ok(make_response(
            ep_https,
            204,
            "text/plain",
            b"",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        )),
    ));
    browser.tick();

    // 3. Advance clock past 1s HSTS expiry. Both page redirect AND Reporting MUST preflight http://.
    clock.set(2_000.0);

    run_js(&mut browser, "go('redir2')");
    browser.tick();
    let (id2, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id2,
        Ok(make_response(
            "http://a.localhost:8080/redir2",
            307,
            "text/plain",
            b"",
            &[("location", ep_http)],
        )),
    ));
    browser.tick();

    assert_eq!(
        count_requests(&network, Method::Options, ep_http),
        1,
        "expired HSTS redirect must require HTTP OPTIONS instead of reusing HTTPS grant: {:?}",
        network.requests()
    );
    assert_eq!(
        count_requests(&network, Method::Post, ep_http),
        0,
        "POST http:// must not run before HTTP OPTIONS approves: {:?}",
        network.requests()
    );
    let (opt_http_id, opt_http_url) = network.pending()[0].clone();
    assert_eq!(opt_http_url, ep_http);
    assert!(network.complete_with(
        opt_http_id,
        Ok(cors_preflight_ok(
            ep_http,
            "http://a.localhost:8080",
            "POST",
            "content-type",
            "600",
        )),
    ));
    browser.tick();
    let (post_http_id, post_http_url) = network.pending()[0].clone();
    assert_eq!(post_http_url, ep_http);
    assert!(network.complete_with(
        post_http_id,
        Ok(make_response(
            ep_http,
            204,
            "text/plain",
            b"",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        )),
    ));
    browser.tick();

    // Also verify ReportingAwareNetwork is not poisoned by the earlier HTTPS redirect preflight.
    assert!(matches!(
        mediate_broker(
            &browser,
            1,
            "http://a.localhost:8080/app.js",
            "script",
            "cors",
        ),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();
    assert_eq!(count_requests(&network, Method::Options, ep_http), 2);
    assert_eq!(count_requests(&network, Method::Post, ep_http), 1);
    let (rep_opt_id, rep_opt_url) = network.pending()[0].clone();
    assert_eq!(rep_opt_url, ep_http);
    assert!(network.complete_with(
        rep_opt_id,
        Ok(cors_preflight_ok(
            ep_http,
            "http://a.localhost:8080",
            "POST",
            "content-type",
            "600",
        )),
    ));
    browser.pump_reporting_with_poll();
    assert_eq!(count_requests(&network, Method::Post, ep_http), 2);
}

// =========================================================================
// R2.3 Phase A: Path/Query Mismatch & Preflight Error Cache Invalidation
// =========================================================================

#[test]
fn r2_3_f1_redirect_preflight_path_query_mismatch_and_error_cache_invalidation() {
    let page = "http://a.localhost:8080/index.html";
    let target_v1_http = "http://b.localhost:8080/collect?v=1";
    let target_v1_https = "https://b.localhost:8080/collect?v=1";
    let target_v2_https = "https://b.localhost:8080/collect?v=2";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function putReq(path, extra) {
                var h = extra ? { 'x-custom': '1', 'x-extra': '1' } : { 'x-custom': '1' };
                fetch('http://a.localhost:8080/' + path, {
                    method: 'PUT',
                    headers: h,
                    body: 'payload'
                }).then(function(r) { console.log('ok:' + r.status); })
                  .catch(function() { console.log('err'); });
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

    assert!(browser.hsts_cache().borrow_mut().observe_response(
        &url("https://b.localhost:8080/"),
        "max-age=600",
        0,
    ));

    // Part A: Redirect preflight response with mismatched query (?v=2 vs ?v=1) must fail closed & not cache.
    run_js(&mut browser, "putReq('r1', false)");
    browser.tick();
    let (id1, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id1,
        Ok(make_response(
            "http://a.localhost:8080/r1",
            307,
            "text/plain",
            b"",
            &[("location", target_v1_http)],
        )),
    ));
    browser.tick();

    let (opt_bad_id, opt_bad_url) = network.pending()[0].clone();
    assert_eq!(opt_bad_url, target_v1_https);
    assert!(network.complete_with(
        opt_bad_id,
        Ok(cors_preflight_ok(
            target_v2_https,
            "http://a.localhost:8080",
            "PUT",
            "x-custom",
            "600",
        )),
    ));
    browser.tick();
    assert_eq!(count_requests(&network, Method::Put, target_v1_https), 0);
    assert_eq!(browser.document().runtime.console, vec!["err"]);

    // Part B: Populate valid https://b.localhost:8080/collect?v=1 grant, then fail a second preflight with Err(_).
    // That transport Err(_) must revoke the effective https:// cache grant!
    run_js(&mut browser, "putReq('r2', false)");
    browser.tick();
    let (id2, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id2,
        Ok(make_response(
            "http://a.localhost:8080/r2",
            307,
            "text/plain",
            b"",
            &[("location", target_v1_http)],
        )),
    ));
    browser.tick();

    let (opt_ok_id, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        opt_ok_id,
        Ok(cors_preflight_ok(
            target_v1_https,
            "http://a.localhost:8080",
            "PUT",
            "x-custom",
            "600",
        )),
    ));
    browser.tick();
    let (put_ok_id, put_ok_url) = network.pending()[0].clone();
    assert_eq!(put_ok_url, target_v1_https);
    assert!(network.complete_with(
        put_ok_id,
        Ok(make_response(
            target_v1_https,
            200,
            "text/plain",
            b"ok",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        )),
    ));
    browser.tick();
    assert_eq!(browser.document().runtime.console, vec!["err", "ok:200"]);

    // Second request adds header `x-extra` -> misses header cache -> preflight errors at transport.
    run_js(&mut browser, "putReq('r3', true)");
    browser.tick();
    let (id3, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id3,
        Ok(make_response(
            "http://a.localhost:8080/r3",
            307,
            "text/plain",
            b"",
            &[("location", target_v1_http)],
        )),
    ));
    browser.tick();

    let (opt_err_id, opt_err_url) = network.pending()[0].clone();
    assert_eq!(opt_err_url, target_v1_https);
    assert!(network.complete_with(opt_err_id, Err(FetchError::Io("connection reset".into()))));
    browser.tick();

    // Re-issuing PUT with ONLY `x-custom` must now send a fresh OPTIONS because Err(_) invalidated the target.
    run_js(&mut browser, "putReq('r4', false)");
    browser.tick();
    let (id4, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id4,
        Ok(make_response(
            "http://a.localhost:8080/r4",
            307,
            "text/plain",
            b"",
            &[("location", target_v1_http)],
        )),
    ));
    browser.tick();

    assert_eq!(
        count_requests(&network, Method::Options, target_v1_https),
        4,
        "preflight transport error must revoke https:// effective cache entry: {:?}",
        network.requests()
    );
    assert_eq!(count_requests(&network, Method::Put, target_v1_https), 1);
}

// =========================================================================
// R2.3 Phase A: Actual Post-Preflight Response Destination Mismatch
// =========================================================================

#[test]
fn r2_3_f1_actual_response_destination_mismatch_after_preflight_blocks_and_invalidates_cache() {
    let page = "http://a.localhost:8080/index.html";
    let target_v1_http = "http://b.localhost:8080/collect?v=1";
    let target_v1_https = "https://b.localhost:8080/collect?v=1";
    let target_v2_https = "https://b.localhost:8080/collect?v=2";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function go(path) {
                fetch('http://a.localhost:8080/' + path, {
                    method: 'POST',
                    headers: { 'x-token': '1' },
                    body: '{}'
                }).then(function(r) { console.log('ok:' + r.status); })
                  .catch(function() { console.log('err'); });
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

    assert!(browser.hsts_cache().borrow_mut().observe_response(
        &url("https://b.localhost:8080/"),
        "max-age=600",
        0,
    ));

    run_js(&mut browser, "go('r1')");
    browser.tick();
    let (id1, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id1,
        Ok(make_response(
            "http://a.localhost:8080/r1",
            307,
            "text/plain",
            b"",
            &[("location", target_v1_http)],
        )),
    ));
    browser.tick();

    let (opt_id, opt_url) = network.pending()[0].clone();
    assert_eq!(opt_url, target_v1_https);
    assert!(network.complete_with(
        opt_id,
        Ok(cors_preflight_ok(
            target_v1_https,
            "http://a.localhost:8080",
            "POST",
            "x-token",
            "600",
        )),
    ));
    browser.tick();

    // Actual response comes back from ?v=2 instead of authorized ?v=1!
    let (post_id, post_url) = network.pending()[0].clone();
    assert_eq!(post_url, target_v1_https);
    assert!(network.complete_with(
        post_id,
        Ok(make_response(
            target_v2_https,
            200,
            "text/plain",
            b"wrong",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        )),
    ));
    browser.tick();
    assert_eq!(browser.document().runtime.console, vec!["err"]);

    // Mismatched response must also invalidate the cached ?v=1 preflight entry.
    run_js(&mut browser, "go('r2')");
    browser.tick();
    let (id2, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id2,
        Ok(make_response(
            "http://a.localhost:8080/r2",
            307,
            "text/plain",
            b"",
            &[("location", target_v1_http)],
        )),
    ));
    browser.tick();
    assert_eq!(
        count_requests(&network, Method::Options, target_v1_https),
        2,
        "post-preflight destination mismatch must invalidate cached entry: {:?}",
        network.requests()
    );
}

// =========================================================================
// R2.3 Phase A: HSTS Expiry During In-Flight Redirect Preflight
// =========================================================================

#[test]
fn r2_3_f1_hsts_expiration_during_inflight_redirect_preflight_keeps_authorized_https_target() {
    let page = "http://a.localhost:8080/index.html";
    let ep_http = "http://b.localhost:8080/collect";
    let ep_https = "https://b.localhost:8080/collect";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function go(path) {
                fetch('http://a.localhost:8080/' + path, {
                    method: 'POST',
                    headers: { 'content-type': 'application/reports+json' },
                    body: '{}'
                }).then(function(r) { console.log('ok:' + r.status); })
                  .catch(function() { console.log('err'); });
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

    assert!(browser.hsts_cache().borrow_mut().observe_response(
        &url("https://b.localhost:8080/"),
        "max-age=1",
        0,
    ));

    run_js(&mut browser, "go('r1')");
    browser.tick();
    let (id1, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id1,
        Ok(make_response(
            "http://a.localhost:8080/r1",
            307,
            "text/plain",
            b"",
            &[("location", ep_http)],
        )),
    ));
    browser.tick();

    // HSTS expires while OPTIONS https://b.localhost:8080/collect is in flight.
    clock.set(2_000.0);
    let (opt_https_id, opt_https_url) = network.pending()[0].clone();
    assert_eq!(opt_https_url, ep_https);
    assert!(network.complete_with(
        opt_https_id,
        Ok(cors_preflight_ok(
            ep_https,
            "http://a.localhost:8080",
            "POST",
            "content-type",
            "600",
        )),
    ));
    browser.tick();

    // Authorized POST must still target the preflighted https:// URL (never downgrade to http://).
    let (post_id, post_url) = network.pending()[0].clone();
    assert_eq!(post_url, ep_https);
    assert_eq!(count_requests(&network, Method::Post, ep_http), 0);
    assert!(network.complete_with(
        post_id,
        Ok(make_response(
            ep_https,
            204,
            "text/plain",
            b"",
            &[("access-control-allow-origin", "http://a.localhost:8080")],
        )),
    ));
    browser.tick();
    assert_eq!(browser.document().runtime.console, vec!["ok:204"]);

    // Subsequent redirect with expired HSTS must preflight http:// independently of the https:// grant.
    run_js(&mut browser, "go('r2')");
    browser.tick();
    let (id2, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        id2,
        Ok(make_response(
            "http://a.localhost:8080/r2",
            307,
            "text/plain",
            b"",
            &[("location", ep_http)],
        )),
    ));
    browser.tick();
    assert_eq!(count_requests(&network, Method::Options, ep_http), 1);
    assert_eq!(count_requests(&network, Method::Post, ep_http), 0);
}

// =========================================================================
// R2.3 Phase B: Strict Cache Partition Isolation (Reporting vs Page Fetch)
// =========================================================================

#[test]
fn r2_3_phase_b_reporting_and_page_fetch_preflight_caches_are_strictly_isolated() {
    let page = "https://page.test/index.html";
    let ep = "https://reports.test/collect";
    let same_ep = "https://page.test/same-collect";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            function pageFetch(tag) {
                fetch('https://reports.test/collect', {
                    method: 'POST',
                    headers: { 'content-type': 'application/reports+json' },
                    body: '{}'
                }).then(function(r) { console.log(tag + ':' + r.status); })
                  .catch(function() { console.log(tag + ':err'); });
            }
        </script>"#,
        &[
            (
                "Reporting-Endpoints",
                r#"ep="https://reports.test/collect", local="https://page.test/same-collect""#,
            ),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(ep)",
            ),
        ],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(false);
    let clock = Rc::new(ManualClock::new());
    let mut browser =
        Browser::open_with_single_hop_network(Box::new(loader), network.clone(), &url(page), clock)
            .expect("browser opens");

    // 1. Page JS fetch caches a cross-origin POST grant in the page partition.
    run_js(&mut browser, "pageFetch('p1')");
    browser.tick();
    let (p_opt_id, p_opt_url) = network.pending()[0].clone();
    assert_eq!(p_opt_url, ep);
    assert_eq!(count_requests(&network, Method::Options, ep), 1);
    assert!(network.complete_with(
        p_opt_id,
        Ok(cors_preflight_ok(
            ep,
            "https://page.test",
            "POST",
            "content-type",
            "600",
        )),
    ));
    browser.tick();
    let (p_post_id, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        p_post_id,
        Ok(make_response(
            ep,
            204,
            "text/plain",
            b"",
            &[("access-control-allow-origin", "https://page.test")],
        )),
    ));
    browser.tick();
    assert_eq!(browser.document().runtime.console, vec!["p1:204"]);

    // 2. Reporting API delivery to the identical endpoint MUST NOT reuse page Fetch's grant.
    assert!(matches!(
        mediate_broker(&browser, 1, "https://cdn.test/one.js", "script", "no-cors"),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();
    assert_eq!(
        count_requests(&network, Method::Options, ep),
        2,
        "Reporting must issue its own preflight even when page Fetch already cached the target: {:?}",
        network.requests()
    );
    assert_eq!(count_requests(&network, Method::Post, ep), 1);

    let (r_opt_id, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        r_opt_id,
        Ok(cors_preflight_ok(
            ep,
            "https://page.test",
            "POST",
            "content-type",
            "600",
        )),
    ));
    browser.pump_reporting_with_poll();
    assert_eq!(count_requests(&network, Method::Post, ep), 2);

    // 3. Deliberate Reporting actual-CORS failure clears ONLY the Reporting partition grant.
    let (r_post_id, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        r_post_id,
        Ok(make_response(ep, 200, "text/plain", b"", &[])),
    ));
    browser.pump_reporting_with_poll();

    // Verify page Fetch partition is STILL intact (POST directly without OPTIONS).
    run_js(&mut browser, "pageFetch('p2')");
    browser.tick();
    assert_eq!(
        count_requests(&network, Method::Options, ep),
        2,
        "Reporting cache clear must not evict page Fetch preflight grant"
    );
    assert_eq!(count_requests(&network, Method::Post, ep), 3);
    let (p2_post_id, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        p2_post_id,
        Ok(make_response(
            ep,
            204,
            "text/plain",
            b"",
            &[("access-control-allow-origin", "https://page.test")],
        )),
    ));
    browser.tick();
    assert_eq!(browser.document().runtime.console, vec!["p1:204", "p2:204"]);

    // 4. Subsequent Reporting deliveries reuse the Reporting partition (once populated) without extra OPTIONS.
    assert!(matches!(
        mediate_broker(&browser, 2, "https://cdn.test/two.js", "script", "no-cors"),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();
    assert_eq!(count_requests(&network, Method::Options, ep), 3);
    let (r2_opt_id, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        r2_opt_id,
        Ok(cors_preflight_ok(
            ep,
            "https://page.test",
            "POST",
            "content-type",
            "600",
        )),
    ));
    browser.pump_reporting_with_poll();
    let (r2_post_id, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        r2_post_id,
        Ok(make_response(
            ep,
            204,
            "text/plain",
            b"",
            &[("access-control-allow-origin", "https://page.test")],
        )),
    ));
    browser.pump_reporting_with_poll();

    assert!(matches!(
        mediate_broker(
            &browser,
            3,
            "https://cdn.test/three.js",
            "script",
            "no-cors"
        ),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();
    assert_eq!(
        count_requests(&network, Method::Options, ep),
        3,
        "Reporting partition must still support preflight cache reuse across Reporting deliveries"
    );
    assert_eq!(count_requests(&network, Method::Post, ep), 5);
    let (r3_post_id, _) = network.pending()[0].clone();
    assert!(network.complete_with(
        r3_post_id,
        Ok(make_response(
            ep,
            204,
            "text/plain",
            b"",
            &[("access-control-allow-origin", "https://page.test")],
        )),
    ));
    browser.pump_reporting_with_poll();

    // 5. Same-origin Reporting remains preflight-free.
    let same_origin_doc = Browser::open_with_single_hop_network(
        Box::new({
            let l = FixtureLoader::default();
            l.insert(make_response(
                page,
                200,
                "text/html",
                b"<html></html>",
                &[
                    (
                        "Reporting-Endpoints",
                        r#"local="https://page.test/same-collect""#,
                    ),
                    (
                        "Integrity-Policy-Report-Only",
                        "blocked-destinations=(script), endpoints=(local)",
                    ),
                ],
            ));
            l
        }),
        network.clone(),
        &url(page),
        Rc::new(ManualClock::new()),
    )
    .expect("same-origin browser opens");
    assert!(matches!(
        mediate_broker(
            &same_origin_doc,
            1,
            "https://cdn.test/four.js",
            "script",
            "no-cors"
        ),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    let mut same_origin_doc = same_origin_doc;
    same_origin_doc.pump_reporting();
    assert_eq!(count_requests(&network, Method::Options, same_ep), 0);
    assert_eq!(count_requests(&network, Method::Post, same_ep), 1);
}
