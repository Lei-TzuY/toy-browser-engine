use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};

use browser_engine::broker::{BrokerResourceMediator, TabSecurityContext};
use browser_engine::cookie::CookieJar;
use browser_engine::eventloop::ManualClock;
use browser_engine::hsts::HstsCache;
use browser_engine::integrity_policy::{
    IntegrityPolicy, IntegrityPolicyDestination, IntegrityPolicyRequestMode,
};
use browser_engine::integrity_policy_headers::IntegrityPolicyContainer;
use browser_engine::integrity_policy_reporting::{
    IntegrityViolationReport, IntegrityViolationReportBody,
};
use browser_engine::integrity_report_queue::IntegrityReportQueue;
use browser_engine::ipc::{BrokerToRenderer, RendererToBroker};
use browser_engine::net::fetch::MAX_IN_FLIGHT_FETCHES;
use browser_engine::net::{
    FetchCompletion, FetchError, FetchRequest, FetchResponse, LoadError, ManualNetwork, Method,
    NetworkBackend, Resource, ResourceLoader, ThreadedNetwork, Url,
};
use browser_engine::{
    enforce_subresource_integrity, evaluate_subresource_integrity_policy,
    fetch_html_subresource_with_integrity, fetch_html_subresource_with_integrity_reporting,
    integrity_metadata_has_supported_expression, Browser, DocumentReferrerContext, HstsNetwork,
    HtmlSubresourceIntegrityError, NavigationNetwork, ReportingCoordinator, ReportingDeliveryBatch,
    ReportingDeliveryRuntime, ReportingEndpoints, ReportingRetryDecision, ReportingRetryPolicy,
    ResolvedIntegrityViolationReport, SessionNetwork, SubresourceIntegrityError,
};

const SHA256_OK: &str = "sha256-Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8=";
const SHA256_WRONG: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

fn url(value: &str) -> Url {
    Url::parse(value).expect("valid URL")
}

#[derive(Clone, Default)]
struct FixtureLoader {
    responses: Arc<Mutex<HashMap<String, FetchResponse>>>,
    fetches: Arc<Mutex<Vec<FetchRequest>>>,
}

impl FixtureLoader {
    fn insert(&self, response: FetchResponse) {
        self.responses
            .lock()
            .expect("response lock")
            .insert(response.url.to_string(), response);
    }

    fn fetches(&self) -> Vec<FetchRequest> {
        self.fetches.lock().expect("fetch log lock").clone()
    }
}

impl ResourceLoader for FixtureLoader {
    fn load(&self, target: &Url) -> Result<Resource, LoadError> {
        let resp = self
            .responses
            .lock()
            .expect("response lock")
            .get(&target.to_string())
            .cloned()
            .ok_or_else(|| LoadError::NotFound(target.to_string()))?;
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
        self.fetches
            .lock()
            .expect("fetch log lock")
            .push(request.clone());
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

fn sample_batch(endpoint: &str) -> ReportingDeliveryBatch {
    let endpoint_url = url(endpoint);
    ReportingDeliveryBatch {
        endpoint_url: endpoint_url.clone(),
        reports: vec![ResolvedIntegrityViolationReport {
            endpoint_name: "sri".into(),
            endpoint_url,
            report: IntegrityViolationReport {
                report_type: "integrity-violation",
                endpoint: "sri".into(),
                body: IntegrityViolationReportBody {
                    document_url: "https://page.test/index.html".into(),
                    blocked_url: "https://cdn.test/app.js".into(),
                    destination: "script".into(),
                    report_only: false,
                },
            },
        }],
    }
}

fn cors_preflight_ok(target: &str, origin: &str) -> FetchResponse {
    make_response(
        target,
        204,
        "text/plain",
        b"",
        &[
            ("access-control-allow-origin", origin),
            ("access-control-allow-methods", "POST"),
            ("access-control-allow-headers", "content-type"),
        ],
    )
}

// =========================================================================
// N4: Unified Monotonic HSTS Clock Between Browser and Broker
// =========================================================================

#[test]
fn r2_1_n4_browser_and_broker_share_one_monotonic_hsts_time_domain() {
    let page = "https://app.test/index.html";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        b"<html></html>",
        &[
            (
                "Reporting-Endpoints",
                r#"sri="http://sub.broker-learned.localhost/collect""#,
            ),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(sri)",
            ),
        ],
    ));
    // HTTPS response that teaches Broker a 1-second HSTS policy with includeSubDomains.
    loader.insert(make_response(
        "https://broker-learned.localhost/init.js",
        200,
        "application/javascript",
        b"/*init*/",
        &[("strict-transport-security", "max-age=1; includeSubDomains")],
    ));
    loader.insert(make_response(
        "https://browser-learned.test/sub.js",
        200,
        "application/javascript",
        b"/*https-sub*/",
        &[],
    ));
    loader.insert(make_response(
        "http://browser-learned.test/sub.js",
        200,
        "application/javascript",
        b"/*http-sub*/",
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(true);
    let clock = Rc::new(ManualClock::new());
    let mut browser = Browser::open_with_single_hop_network(
        Box::new(loader.clone()),
        network.clone(),
        &url(page),
        clock.clone(),
    )
    .expect("browser opens");

    // 1. Broker learns max-age=1 STS at monotonic t=0 via a normal subresource response.
    let res = mediate_broker(
        &browser,
        1,
        "https://broker-learned.localhost/init.js",
        "script",
        "no-cors",
        None,
    );
    assert!(matches!(res, BrokerToRenderer::SubresourceResponse { .. }));

    // Browser sees the Broker-learned HSTS immediately at t=0.5s (navigation + reporting).
    clock.set(500.0);
    let _ = mediate_broker(
        &browser,
        2,
        "https://cdn.test/blocked.js",
        "script",
        "cors",
        None,
    );
    browser.pump_reporting();
    // HSTS upgraded http://sub.broker-learned.localhost/collect -> https://sub.broker-learned.localhost/collect,
    // avoiding HTTPS mixed-content block and emitting cross-origin OPTIONS to https://.
    assert!(
        network
            .requests()
            .iter()
            .any(|req| req.url.to_string() == "https://sub.broker-learned.localhost/collect"),
        "Browser must honor Broker-learned includeSubDomains HSTS within its 1s window: {:?}",
        network.requests()
    );
    browser.document_mut().deliver_network_completions();
    browser.pump_reporting();

    // 2. After advancing clock to t=1_500ms, the 1-second Broker-learned HSTS MUST expire
    //    in BOTH Broker and Browser (NOT remain valid for ~57 years due to epoch skew).
    clock.set(1_500.0);
    assert!(
        !browser
            .hsts_cache()
            .borrow()
            .is_known_host("sub.broker-learned.localhost", 0),
        "1s Broker-learned HSTS must expire after 1.5s against shared monotonic clock"
    );
    let probe = mediate_broker(
        &browser,
        3,
        "http://sub.broker-learned.localhost/after-expiry.js",
        "script",
        "no-cors",
        None,
    );
    // https://app.test requesting http:// (not upgraded anymore) hits mixed-content block cleanly.
    assert!(matches!(probe, BrokerToRenderer::SubresourceDenied { .. }));
    assert!(
        !loader.fetches().iter().any(|req| req
            .url
            .host()
            .eq_ignore_ascii_case("sub.broker-learned.localhost")),
        "expired HSTS must not upgrade to https:// or hit network over http://"
    );

    // 3. Browser learns max-age=60 at t=1_500ms; Broker must immediately upgrade http:// -> https://!
    assert!(browser.hsts_cache().borrow_mut().observe_response(
        &url("https://browser-learned.test/"),
        "max-age=60",
        1_500,
    ));
    let broker_res = mediate_broker(
        &browser,
        4,
        "http://browser-learned.test/sub.js",
        "script",
        "no-cors",
        None,
    );
    assert!(
        matches!(broker_res, BrokerToRenderer::SubresourceResponse { .. }),
        "Broker must respect Browser-learned HSTS instead of discarding it as < epoch_now: {broker_res:?}"
    );
    let last_broker_req = loader
        .fetches()
        .last()
        .cloned()
        .expect("broker fetch recorded");
    assert_eq!(
        last_broker_req.url.to_string(),
        "https://browser-learned.test/sub.js"
    );

    // 4. Advance clock past t=61_500ms -> Browser-learned 60s policy expires in both.
    clock.set(62_000.0);
    let after_60s = mediate_broker(
        &browser,
        5,
        "http://browser-learned.test/expired.js",
        "script",
        "no-cors",
        None,
    );
    assert!(matches!(
        after_60s,
        BrokerToRenderer::SubresourceDenied { .. }
    ));
}

// =========================================================================
// N1: HSTS/CORS Authorization Atomicity Across Preflight & Dispatch
// =========================================================================

#[test]
fn r2_1_n1_hsts_learned_during_inflight_options_invalidates_http_auth_and_runs_https_preflight() {
    // Part A: HSTS learned while OPTIONS http://b.localhost:8080/collect is in flight;
    // failing the newly required HTTPS preflight blocks POST completely.
    {
        let page = "http://a.localhost:8080/index.html";
        let ep_http = "http://b.localhost:8080/collect";
        let ep_https = "https://b.localhost:8080/collect";
        let loader = FixtureLoader::default();
        loader.insert(make_response(
            page,
            200,
            "text/html",
            b"<html></html>",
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

        assert!(matches!(
            mediate_broker(
                &browser,
                10,
                "http://a.localhost:8080/app.js",
                "script",
                "cors",
                None
            ),
            BrokerToRenderer::SubresourceResponse { .. }
        ));
        browser.pump_reporting();

        assert_eq!(network.pending().len(), 1);
        let (preflight_id, preflight_url) = network.pending()[0].clone();
        assert_eq!(preflight_url, ep_http);
        assert_eq!(network.requests()[0].method, Method::Options);

        // Learn HSTS for b.localhost while HTTP OPTIONS is in flight!
        assert!(browser.hsts_cache().borrow_mut().observe_response(
            &url("https://b.localhost:8080/"),
            "max-age=600",
            0,
        ));
        assert!(network.complete_with(
            preflight_id,
            Ok(cors_preflight_ok(ep_http, "http://a.localhost:8080")),
        ));
        browser.pump_reporting_with_poll();

        // MUST issue HTTPS OPTIONS preflight, NEVER HTTP/HTTPS POST yet!
        let reqs = network.requests();
        assert_eq!(
            reqs.len(),
            2,
            "must re-preflight over HTTPS before POST: {reqs:?}"
        );
        assert_eq!(reqs[1].method, Method::Options);
        assert_eq!(reqs[1].url.to_string(), ep_https);
        assert!(!reqs.iter().any(|r| r.method == Method::Post));

        // Deny the HTTPS preflight -> zero POST ever sent!
        let (https_id, https_url) = network.pending()[0].clone();
        assert_eq!(https_url, ep_https);
        assert!(network.complete_with(
            https_id,
            Ok(make_response(ep_https, 204, "text/plain", b"", &[])),
        ));
        browser.pump_reporting_with_poll();
        assert!(!network.requests().iter().any(|r| r.method == Method::Post));
        assert!(browser.reporting_coordinator_handle().borrow().is_idle());
    }

    // Part B: Completing the fresh HTTPS OPTIONS preflight allows POST https://b.localhost:8080/collect.
    {
        let page = "http://a.localhost:8080/index.html";
        let ep_http = "http://b.localhost:8080/collect";
        let ep_https = "https://b.localhost:8080/collect";
        let loader = FixtureLoader::default();
        loader.insert(make_response(
            page,
            200,
            "text/html",
            b"<html></html>",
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
            clock,
        )
        .expect("browser opens");

        assert!(matches!(
            mediate_broker(
                &browser,
                11,
                "http://a.localhost:8080/app.js",
                "script",
                "cors",
                None
            ),
            BrokerToRenderer::SubresourceResponse { .. }
        ));
        browser.pump_reporting();

        let (id1, _) = network.pending()[0];
        assert!(browser.hsts_cache().borrow_mut().observe_response(
            &url("https://b.localhost:8080/"),
            "max-age=600",
            0,
        ));
        assert!(network.complete_with(
            id1,
            Ok(cors_preflight_ok(ep_http, "http://a.localhost:8080")),
        ));
        browser.pump_reporting_with_poll();

        let (id2, https_url) = network.pending()[0].clone();
        assert_eq!(https_url, ep_https);
        assert!(network.complete_with(
            id2,
            Ok(cors_preflight_ok(ep_https, "http://a.localhost:8080")),
        ));
        browser.pump_reporting_with_poll();

        let (id3, post_url) = network.pending()[0].clone();
        assert_eq!(post_url, ep_https);
        let last = network.requests().last().cloned().expect("POST dispatched");
        assert_eq!(last.method, Method::Post);
        assert_eq!(last.url.to_string(), ep_https);
        assert!(network.complete_with(
            id3,
            Ok(make_response(
                ep_https,
                204,
                "text/plain",
                b"",
                &[("access-control-allow-origin", "http://a.localhost:8080")],
            )),
        ));
        browser.pump_reporting_with_poll();
        assert!(browser.reporting_coordinator_handle().borrow().is_idle());
    }

    // Part C: HSTS expiring while OPTIONS https://... is in flight NEVER downgrades POST back to http://.
    {
        let page = "http://a.localhost:8080/index.html";
        let ep_https = "https://b.localhost:8080/collect";
        let loader = FixtureLoader::default();
        loader.insert(make_response(
            page,
            200,
            "text/html",
            b"<html></html>",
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
        assert!(browser.hsts_cache().borrow_mut().observe_response(
            &url("https://b.localhost:8080/"),
            "max-age=1",
            0,
        ));

        assert!(matches!(
            mediate_broker(
                &browser,
                12,
                "http://a.localhost:8080/app.js",
                "script",
                "cors",
                None
            ),
            BrokerToRenderer::SubresourceResponse { .. }
        ));
        browser.pump_reporting();

        let (id1, req_url) = network.pending()[0].clone();
        assert_eq!(req_url, ep_https);
        // Advance clock past HSTS expiry while HTTPS OPTIONS is in flight.
        clock.set(2_000.0);
        assert!(network.complete_with(
            id1,
            Ok(cors_preflight_ok(ep_https, "http://a.localhost:8080")),
        ));
        browser.pump_reporting_with_poll();

        let (id2, post_url) = network.pending()[0].clone();
        assert_eq!(
            post_url, ep_https,
            "POST must stay on authorized https:// URL"
        );
        assert!(network.complete_with(
            id2,
            Ok(make_response(
                ep_https,
                204,
                "text/plain",
                b"",
                &[("access-control-allow-origin", "http://a.localhost:8080")],
            )),
        ));
        browser.pump_reporting_with_poll();
        assert!(browser.reporting_coordinator_handle().borrow().is_idle());
    }
}

#[test]
fn r2_1_n1_session_redirect_mid_preflight_hsts_upgrade_prevents_unpreflighted_post() {
    let page = "http://a.localhost:8080/index.html";
    let page2_script = r#"
        <script>
            fetch('http://a.localhost:8080/redir', { headers: { 'X-Custom': '1' } })
                .then(function (r) { console.log('status:' + r.status); })
                .catch(function (e) { console.log('err'); });
        </script>
    "#;
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        page2_script.as_bytes(),
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    network.set_auto_complete(false);
    let clock = Rc::new(ManualClock::new());
    let mut browser =
        Browser::open_with_single_hop_network(Box::new(loader), network.clone(), &url(page), clock)
            .expect("browser opens");

    browser.tick();
    let (id1, _) = network.pending()[0];
    let redir = make_response(
        "http://a.localhost:8080/redir",
        302,
        "text/plain",
        b"",
        &[("location", "http://b.localhost:8080/api")],
    );
    assert!(network.complete_with(id1, Ok(redir)));
    browser.tick();

    // Redirect preflight sent to http://b.localhost:8080/api.
    let (id2, preflight_url) = network.pending()[0].clone();
    assert_eq!(preflight_url, "http://b.localhost:8080/api");
    assert_eq!(network.requests().last().unwrap().method, Method::Options);

    // Learn HSTS while redirect OPTIONS is in flight!
    assert!(browser.hsts_cache().borrow_mut().observe_response(
        &url("https://b.localhost:8080/"),
        "max-age=600",
        0,
    ));
    let mut http_preflight_ok =
        cors_preflight_ok("http://b.localhost:8080/api", "http://a.localhost:8080");
    http_preflight_ok
        .headers
        .set("access-control-allow-methods", "GET")
        .unwrap();
    http_preflight_ok
        .headers
        .set("access-control-allow-headers", "x-custom")
        .unwrap();
    assert!(network.complete_with(id2, Ok(http_preflight_ok)));
    browser.tick();

    // Must re-run OPTIONS on https://b.localhost:8080/api rather than sending GET directly!
    let reqs = network.requests();
    assert_eq!(reqs.last().unwrap().method, Method::Options);
    assert_eq!(
        reqs.last().unwrap().url.to_string(),
        "https://b.localhost:8080/api"
    );
}

// =========================================================================
// N5: Session-Monotonic FetchId & Cross-Navigation Lifecycle (Manual & Threaded)
// =========================================================================

#[test]
fn r2_1_n5_pump_reporting_with_poll_plus_navigation_preserves_page2_on_manual_network() {
    let page1 = "https://page.test/one.html";
    let page2 = "https://page.test/two.html";
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        page1,
        200,
        "text/html",
        br#"<script>
            fetch('/data1').then(function (r) { return r.text(); })
                .then(function (t) { console.log('p1:' + t); });
        </script>"#,
        &[],
    ));
    loader.insert(make_response(
        page2,
        200,
        "text/html",
        br#"<script>
            fetch('/data2').then(function (r) { return r.text(); })
                .then(function (t) { console.log('p2:' + t); });
        </script>"#,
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
    .expect("page1 opens");

    // 1. Page 1 sends fetch('/data1').
    browser.tick();
    assert_eq!(network.pending().len(), 1);
    let (id1, _) = network.pending()[0];
    assert_eq!(id1, 1);

    // 2. Complete Page 1 fetch and drain it via pump_reporting_with_poll() before tick().
    assert!(network.complete_with(
        id1,
        Ok(make_response(
            "https://page.test/data1",
            200,
            "text/plain",
            b"old",
            &[]
        ))
    ));
    browser.pump_reporting_with_poll();

    // 3. Navigate to Page 2 (calls replace_document -> cancel_all_tasks -> ReportingAwareNetwork::cancel(1)).
    browser.navigate(&url(page2)).expect("navigate page2");
    browser.tick();
    assert_eq!(network.pending().len(), 1);
    let (id2, _) = network.pending()[0];
    assert!(
        id2 > id1,
        "session-monotonic FetchId must advance past page 1 id {id1}, got {id2}"
    );

    // 4. Complete Page 2 fetch -> must deliver cleanly!
    assert!(network.complete_with(
        id2,
        Ok(make_response(
            "https://page.test/data2",
            200,
            "text/plain",
            b"fresh",
            &[]
        ))
    ));
    let report = browser.tick();
    assert_eq!(report.network_completions, 1);
    assert_eq!(browser.document().runtime.console, vec!["p2:fresh"]);
}

#[derive(Clone)]
struct GatedThreadedLoader {
    gate: Arc<(Mutex<bool>, Condvar)>,
}

impl ResourceLoader for GatedThreadedLoader {
    fn load(&self, target: &Url) -> Result<Resource, LoadError> {
        let resp = self.load_response(target).map_err(|e| LoadError::Io {
            url: target.to_string(),
            message: e.to_string(),
        })?;
        Ok(Resource::new(resp.url, Some("text/html".into()), resp.body))
    }

    fn load_response(&self, target: &Url) -> Result<FetchResponse, LoadError> {
        let html = match target.path() {
            "/one.html" => br#"<script>fetch('/slow1').then(function(r){return r.text();}).then(function(t){console.log('p1:' + t);});</script>"#.to_vec(),
            "/two.html" => br#"<script>fetch('/fast2').then(function(r){return r.text();}).then(function(t){console.log('p2:' + t);});</script>"#.to_vec(),
            _ => b"<html></html>".to_vec(),
        };
        Ok(FetchResponse::synthetic(
            target.clone(),
            200,
            Some("text/html"),
            html,
        ))
    }

    fn fetch_once(&self, request: &FetchRequest) -> Result<FetchResponse, FetchError> {
        match request.url.path() {
            "/one.html" | "/two.html" => self
                .load_response(&request.url)
                .map_err(|err| FetchError::Io(err.to_string())),
            "/slow1" => {
                let (lock, cvar) = &*self.gate;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cvar.wait(released).unwrap();
                }
                Ok(FetchResponse::synthetic(
                    request.url.clone(),
                    200,
                    Some("text/plain"),
                    b"stale-page1".to_vec(),
                ))
            }
            _ => Ok(FetchResponse::synthetic(
                request.url.clone(),
                200,
                Some("text/plain"),
                b"fresh-page2".to_vec(),
            )),
        }
    }
}

#[test]
fn r2_1_n5_threaded_network_late_worker_completion_after_navigation_does_not_affect_page2() {
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let loader = GatedThreadedLoader { gate: gate.clone() };
    let transport = Rc::new(ThreadedNetwork::new_single_hop(Arc::new(loader.clone())));
    let mut browser = Browser::open_with_single_hop_network(
        Box::new(loader),
        transport,
        &url("https://page.test/one.html"),
        Rc::new(ManualClock::new()),
    )
    .expect("open page 1");

    // Start slow1 on worker thread.
    browser.tick();

    // Navigate away while slow1 worker is still blocked!
    browser
        .navigate(&url("https://page.test/two.html"))
        .expect("navigate page 2");

    // Start fast2 on Page 2 while slow1 worker is still running, wait for Page 2 completion.
    browser.tick();
    for _ in 0..40 {
        browser.pump_reporting_with_poll();
        let report = browser.tick();
        if !browser.document().runtime.console.is_empty() {
            assert!(report.network_completions <= 1);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(browser.document().runtime.console, vec!["p2:fresh-page2"]);

    // Release slow1 worker thread after Page 2 has already finished.
    {
        let (lock, cvar) = &*gate;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
    for _ in 0..20 {
        browser.pump_reporting_with_poll();
        browser.tick();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(browser.document().runtime.console, vec!["p2:fresh-page2"]);
}

// =========================================================================
// N2: Redirect-Aware HTML SRI Eligibility
// =========================================================================

#[test]
fn r2_1_n2_html_sri_blocks_redirected_no_cors_before_hashing_or_cross_origin_io() {
    let loader = FixtureLoader::default();
    loader.insert(make_response(
        "https://attacker.test/redir",
        302,
        "text/plain",
        b"",
        &[("location", "https://victim.test/secret.js")],
    ));
    loader.insert(make_response(
        "https://attacker.test/chain",
        302,
        "text/plain",
        b"",
        &[("location", "https://victim.test/secret.js")],
    ));
    loader.insert(make_response(
        "https://attacker.test/same-redir",
        302,
        "text/plain",
        b"",
        &[("location", "https://attacker.test/real.js")],
    ));
    loader.insert(make_response(
        "https://attacker.test/real.js",
        200,
        "application/javascript",
        b"ok",
        &[],
    ));
    loader.insert(make_response(
        "https://victim.test/secret.js",
        200,
        "application/javascript",
        b"ok",
        &[],
    ));
    loader.insert(make_response(
        "https://victim.test/cors-secret.js",
        200,
        "application/javascript",
        b"ok",
        &[("access-control-allow-origin", "https://attacker.test")],
    ));
    loader.insert(make_response(
        "https://attacker.test/cors-redir",
        302,
        "text/plain",
        b"",
        &[("location", "https://victim.test/cors-secret.js")],
    ));

    let clock = Rc::new(ManualClock::new());
    let jar = Rc::new(RefCell::new(CookieJar::with_clock(clock.clone())));
    assert!(jar.borrow_mut().store_set_cookie(
        "session=topsecret; Path=/; Secure; SameSite=None",
        &url("https://victim.test/"),
        0,
    ));
    let hsts = Rc::new(RefCell::new(HstsCache::with_clock(clock.clone())));
    let nav = NavigationNetwork::new(Arc::new(loader.clone()), jar, hsts, clock);
    let doc = DocumentReferrerContext::from_url(url("https://attacker.test/index.html"));
    let policy = IntegrityPolicyContainer::default();

    // 1. Both matching and wrong SHA-256 on same-origin -> cross-origin 302 MUST return identical CorsRequired
    //    and NEVER send an HTTP request to victim.test!
    for digest in [SHA256_OK, SHA256_WRONG] {
        let err = fetch_html_subresource_with_integrity(
            &nav,
            &doc,
            &policy,
            IntegrityPolicyDestination::Script,
            &url("https://attacker.test/redir"),
            None,
            None,
            digest,
        )
        .unwrap_err();
        assert_eq!(err, HtmlSubresourceIntegrityError::CorsRequired);

        let mut queue = IntegrityReportQueue::default();
        let err_rep = fetch_html_subresource_with_integrity_reporting(
            &nav,
            &doc,
            &policy,
            &mut queue,
            IntegrityPolicyDestination::Script,
            &url("https://attacker.test/chain"),
            None,
            None,
            digest,
        )
        .unwrap_err();
        assert_eq!(err_rep, HtmlSubresourceIntegrityError::CorsRequired);
    }
    assert!(
        !loader
            .fetches()
            .iter()
            .any(|req| req.url.host().eq_ignore_ascii_case("victim.test")),
        "no-cors SRI cross-origin redirect must stop before touching victim.test"
    );

    // 2. Same-origin 302 -> same-origin final still verifies SRI cleanly.
    let same = fetch_html_subresource_with_integrity(
        &nav,
        &doc,
        &policy,
        IntegrityPolicyDestination::Script,
        &url("https://attacker.test/same-redir"),
        None,
        None,
        SHA256_OK,
    )
    .expect("same-origin redirected SRI remains valid");
    assert_eq!(same.response.body, b"ok");

    // 3. CORS-enabled cross-origin redirect with valid ACAO still verifies SRI cleanly.
    let cors_ok = fetch_html_subresource_with_integrity(
        &nav,
        &doc,
        &policy,
        IntegrityPolicyDestination::Script,
        &url("https://attacker.test/cors-redir"),
        Some("anonymous"),
        None,
        SHA256_OK,
    )
    .expect("CORS-authorized redirected SRI remains valid");
    assert_eq!(cors_ok.response.body, b"ok");
}

// =========================================================================
// N3: Retry FetchId Namespace Exhaustion Is Panic-Free & Bounded
// =========================================================================

#[test]
fn r2_1_n3_retry_namespace_exhaustion_never_panics_or_strands_state() {
    let endpoint = "https://reports.test/collect";
    let net = ManualNetwork::new();

    // Case A: Exact last ID (u64::MAX - 1); single transient 503 failure must yield
    // DroppedByNamespaceExhaustion cleanly with zero panic.
    let mut runtime =
        ReportingDeliveryRuntime::with_id_base(ReportingRetryPolicy::default(), u64::MAX - 1);
    let id1 = runtime
        .queue_initial(sample_batch(endpoint), 0, "toy/1.0")
        .expect("single remaining namespace ID fits initial batch");
    assert_eq!(runtime.dispatch(&net), 1);

    let (completed, unhandled) = runtime.process_completions_at(
        vec![FetchCompletion {
            id: id1,
            result: Ok(make_response(endpoint, 503, "text/plain", b"", &[])),
        }],
        10,
        0,
    );
    assert!(unhandled.is_empty());
    assert_eq!(completed.len(), 1);
    assert!(matches!(
        completed[0].retry,
        Some(ReportingRetryDecision::DroppedByNamespaceExhaustion { .. })
    ));
    let retried = runtime.queue_ready_retries(65_000, 0, "toy/1.0");
    assert!(retried.is_empty());
    assert_eq!(runtime.retry_len(), 0);
    assert!(runtime.is_idle());
    assert_eq!(runtime.dropped_namespace_exhausted_report_count(), 1);

    // Case B: Partial exhaustion during queue_ready_retries when 2 retries wait for 1 remaining ID.
    let mut partial =
        ReportingDeliveryRuntime::with_id_base(ReportingRetryPolicy::default(), u64::MAX - 3);
    let a = partial
        .queue_initial(sample_batch("https://a.test/c"), 0, "toy/1.0")
        .unwrap();
    let b = partial
        .queue_initial(sample_batch("https://b.test/c"), 0, "toy/1.0")
        .unwrap();
    partial.dispatch(&net);
    partial.process_completions_at(
        vec![
            FetchCompletion {
                id: a,
                result: Ok(make_response(
                    "https://a.test/c",
                    503,
                    "text/plain",
                    b"",
                    &[],
                )),
            },
            FetchCompletion {
                id: b,
                result: Ok(make_response(
                    "https://b.test/c",
                    503,
                    "text/plain",
                    b"",
                    &[],
                )),
            },
        ],
        0,
        0,
    );
    // Two retries queued, only 1 FetchId (u64::MAX - 1) left!
    let dispatched_retries = partial.queue_ready_retries(65_000, 0, "toy/1.0");
    assert_eq!(dispatched_retries.len(), 1);
    assert!(partial.is_namespace_exhausted());
    assert_eq!(
        partial.retry_len(),
        0,
        "remaining doomed retry must be dropped, not stranded"
    );
    assert_eq!(partial.dropped_namespace_exhausted_report_count(), 1);

    // Case C: Coordinator flush on exhausted namespace drains and reaches idle.
    let doc_resp = make_response(
        "https://page.test/",
        200,
        "text/html",
        b"<html></html>",
        &[(
            "reporting-endpoints",
            r#"sri="https://reports.test/collect""#,
        )],
    );
    let endpoints = ReportingEndpoints::from_response(&doc_resp);
    let mut coord = ReportingCoordinator::with_id_base(
        endpoints,
        ReportingRetryPolicy::default(),
        u64::MAX - 1,
    );
    assert!(coord
        .queue_initial_batch(sample_batch(endpoint), 0, "toy/1.0")
        .is_ok());
    coord.enqueue_reports(
        sample_batch(endpoint)
            .reports
            .into_iter()
            .map(|r| r.report)
            .collect::<Vec<_>>(),
    );
    assert_eq!(coord.flush_pending_reports(0, "toy/1.0"), 0);
    assert!(coord.is_namespace_exhausted());
    assert_eq!(coord.dropped_namespace_exhausted_report_count(), 1);
}

// =========================================================================
// N6: SRI Mixed-Token Conformance & Deliberate WSP Policy
// =========================================================================

#[test]
fn r2_1_n6_mixed_valid_and_syntax_invalid_sri_tokens_match_spec_without_weakening_wsp() {
    let policy = IntegrityPolicyContainer {
        enforced: IntegrityPolicy::parse("blocked-destinations=(script), endpoints=(sri)"),
        report_only: IntegrityPolicy::default(),
    };

    // Valid weaker sha256 + syntax-invalid sha512-!!! ignores invalid token cleanly across BOTH gates.
    let mixed_syntax_bad = format!("{SHA256_OK} sha512-!!!");
    assert!(integrity_metadata_has_supported_expression(
        &mixed_syntax_bad
    ));
    assert!(enforce_subresource_integrity(
        &policy,
        IntegrityPolicyDestination::Script,
        &mixed_syntax_bad,
        IntegrityPolicyRequestMode::Cors,
        false,
        b"ok",
    )
    .is_ok());
    assert_eq!(
        enforce_subresource_integrity(
            &policy,
            IntegrityPolicyDestination::Script,
            &mixed_syntax_bad,
            IntegrityPolicyRequestMode::Cors,
            false,
            b"tampered",
        ),
        Err(SubresourceIntegrityError::IntegrityMismatch)
    );

    // Alone, sha512-!!! and newline-prefixed metadata remain blocked at policy gate & fail verification.
    for bad in ["sha512-!!!", &format!("\n{SHA256_OK}")] {
        assert!(!integrity_metadata_has_supported_expression(bad));
        let decision = evaluate_subresource_integrity_policy(
            &policy,
            IntegrityPolicyDestination::Script,
            bad,
            IntegrityPolicyRequestMode::Cors,
            false,
        );
        assert!(decision.blocked);
        assert_eq!(
            enforce_subresource_integrity(
                &policy,
                IntegrityPolicyDestination::Script,
                bad,
                IntegrityPolicyRequestMode::Cors,
                false,
                b"ok",
            ),
            Err(SubresourceIntegrityError::PolicyBlocked)
        );
    }

    // Valid-syntax Base64 with wrong digest length on stronger algorithm still controls verification.
    let stronger_wrong = format!("{SHA256_OK} sha512-wrong sha512-not-the-digest");
    assert_eq!(
        enforce_subresource_integrity(
            &policy,
            IntegrityPolicyDestination::Script,
            &stronger_wrong,
            IntegrityPolicyRequestMode::Cors,
            false,
            b"ok",
        ),
        Err(SubresourceIntegrityError::IntegrityMismatch)
    );
}

// =========================================================================
// N7a: Centralized Legacy Numeric IPv4 HSTS Exclusion Across All Layers
// =========================================================================

#[test]
fn r2_1_n7a_legacy_ipv4_literals_never_learn_or_upgrade_hsts_in_any_layer() {
    for host in ["2130706433", "127.1", "0x7f000001", "0177.0.0.1"] {
        let clock = Rc::new(ManualClock::new());
        let mut cache = HstsCache::with_clock(clock.clone());
        let https_url = url(&format!("https://{host}/"));
        let http_url = url(&format!("http://{host}/api"));
        assert!(!cache.observe_response(&https_url, "max-age=600", 0));
        assert!(cache.is_empty());
        assert_eq!(cache.upgrade_url_purging(&http_url, 0), http_url);

        let shared_cache = Rc::new(RefCell::new(HstsCache::with_clock(clock.clone())));
        let jar = Rc::new(RefCell::new(CookieJar::with_clock(clock.clone())));
        let loader = Arc::new(FixtureLoader::default());
        let nav = NavigationNetwork::new(loader, jar.clone(), shared_cache.clone(), clock.clone());
        assert_eq!(nav.effective_url(&http_url), http_url);

        let transport = Rc::new(ManualNetwork::new());
        let _session = SessionNetwork::new_redirecting(
            transport.clone(),
            jar,
            shared_cache.clone(),
            clock.clone(),
        );
        let hsts_net = HstsNetwork::new(transport, shared_cache, clock);
        hsts_net
            .start(1, FetchRequest::get(http_url.clone()))
            .expect("test request admitted");
    }
}

// =========================================================================
// N7b: Transient Preflight 503/429 Retry vs Permanent 403/410 Preflight Blocks
// =========================================================================

#[test]
fn r2_1_n7b_transient_preflight_retries_honoring_retry_after_while_permanent_does_not() {
    // 1. Transient OPTIONS 503 with Retry-After: 5 retries after delay and delivers once healthy.
    {
        let page = "https://page.test/index.html";
        let ep = "https://reports.test/collect";
        let loader = FixtureLoader::default();
        loader.insert(make_response(
            page,
            200,
            "text/html",
            b"<html></html>",
            &[
                (
                    "Reporting-Endpoints",
                    r#"ep="https://reports.test/collect""#,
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

        assert!(matches!(
            mediate_broker(
                &browser,
                20,
                "https://cdn.test/app.js",
                "script",
                "no-cors",
                None
            ),
            BrokerToRenderer::SubresourceResponse { .. }
        ));
        browser.pump_reporting();

        let (id1, _) = network.pending()[0];
        assert_eq!(network.requests()[0].method, Method::Options);
        assert!(network.complete_with(
            id1,
            Ok(make_response(
                ep,
                503,
                "text/plain",
                b"",
                &[("retry-after", "5")]
            )),
        ));
        browser.pump_reporting_with_poll();

        assert_eq!(
            network.requests().len(),
            1,
            "transient 503 on OPTIONS must never dispatch POST"
        );
        assert_eq!(
            browser.reporting_coordinator_handle().borrow().retry_len(),
            1
        );
        let next_retry = browser
            .reporting_coordinator_handle()
            .borrow()
            .next_retry_at_ms()
            .expect("retry deadline recorded");
        assert!(
            next_retry >= 5_000,
            "Retry-After: 5 must floor delay: {next_retry}"
        );

        // Before 5s deadline, no retry fires.
        clock.set(4_999.0);
        browser.pump_reporting_with_poll();
        assert_eq!(network.requests().len(), 1);

        // After 5s deadline, a full fresh OPTIONS preflight runs and authorizes POST.
        clock.set(5_000.0);
        browser.pump_reporting_with_poll();
        assert_eq!(network.requests().len(), 2);
        assert_eq!(network.requests()[1].method, Method::Options);
        let (id2, _) = network.pending()[0];
        assert!(network.complete_with(id2, Ok(cors_preflight_ok(ep, "https://page.test")),));
        browser.pump_reporting_with_poll();
        assert_eq!(network.requests().len(), 3);
        assert_eq!(network.requests()[2].method, Method::Post);
        let (id3, _) = network.pending()[0];
        assert!(network.complete_with(
            id3,
            Ok(make_response(
                ep,
                204,
                "text/plain",
                b"",
                &[("access-control-allow-origin", "https://page.test")],
            )),
        ));
        browser.pump_reporting_with_poll();
        assert!(browser.reporting_coordinator_handle().borrow().is_idle());
    }

    // 2. Transient OPTIONS 429 (without ACAO) and 503 (with ACAO) retry without dispatching POST,
    //    while OPTIONS 403 and both un-ACAO and ACAO OPTIONS 410 stay PermanentFailure
    //    and OPTIONS 410 NEVER removes the endpoint!
    for (status, with_acao, expect_retry) in [
        (429u16, false, true),
        (503, true, true),
        (403, false, false),
        (410, false, false),
        (410, true, false),
    ] {
        let page = "https://page.test/index.html";
        let ep = "https://reports.test/collect";
        let loader = FixtureLoader::default();
        loader.insert(make_response(
            page,
            200,
            "text/html",
            b"<html></html>",
            &[
                (
                    "Reporting-Endpoints",
                    r#"ep="https://reports.test/collect""#,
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
            clock,
        )
        .expect("browser opens");

        assert!(matches!(
            mediate_broker(
                &browser,
                21,
                "https://cdn.test/app.js",
                "script",
                "no-cors",
                None
            ),
            BrokerToRenderer::SubresourceResponse { .. }
        ));
        browser.pump_reporting();

        let headers: &[(&str, &str)] = if with_acao {
            &[("access-control-allow-origin", "https://page.test")]
        } else {
            &[]
        };
        let (id1, _) = network.pending()[0];
        assert!(network.complete_with(
            id1,
            Ok(make_response(ep, status, "text/plain", b"", headers))
        ));
        browser.pump_reporting_with_poll();

        assert_eq!(network.requests().len(), 1);
        let coord = browser.reporting_coordinator_handle();
        let coord = coord.borrow();
        if expect_retry {
            assert_eq!(
                coord.retry_len(),
                1,
                "{status} (with_acao={with_acao}) on OPTIONS should retry"
            );
        } else {
            assert_eq!(
                coord.retry_len(),
                0,
                "{status} (with_acao={with_acao}) on OPTIONS must be permanent"
            );
            assert!(coord.is_idle());
            assert!(
                !coord.endpoint_state().is_removed(&url(ep)),
                "{status} (with_acao={with_acao}) on OPTIONS must never remove reporting endpoint"
            );
        }
    }
    let _ = MAX_IN_FLIGHT_FETCHES;
}
