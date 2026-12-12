use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use browser_engine::broker::{BrokerResourceMediator, TabSecurityContext};
use browser_engine::eventloop::{Clock, ManualClock};
use browser_engine::ipc::{BrokerToRenderer, RendererToBroker};
use browser_engine::net::{
    FetchError, FetchRequest, FetchResponse, LoadError, ManualNetwork, Resource, ResourceLoader,
    Url,
};
use browser_engine::Browser;

const PAGE: &str = "https://page.test/index.html";
const CROSS_SITE_SCRIPT: &str = "https://cdn.test/app.js";
const REPORT_ENDPOINT: &str = "https://reports.test/collect";
const SAME_ORIGIN_ENDPOINT: &str = "https://page.test/collect";

fn url(value: &str) -> Url {
    Url::parse(value).expect("valid URL")
}

#[derive(Clone, Default)]
struct PolicyLoader {
    responses: Arc<Mutex<HashMap<String, FetchResponse>>>,
    fetches: Arc<Mutex<Vec<FetchRequest>>>,
}

impl PolicyLoader {
    fn insert(&self, response: FetchResponse) {
        self.responses
            .lock()
            .expect("response map lock")
            .insert(response.url.to_string(), response);
    }

    fn response(&self, target: &Url) -> Option<FetchResponse> {
        self.responses
            .lock()
            .expect("response map lock")
            .get(&target.to_string())
            .cloned()
    }
}

impl ResourceLoader for PolicyLoader {
    fn load(&self, target: &Url) -> Result<Resource, LoadError> {
        let response = self
            .response(target)
            .ok_or_else(|| LoadError::NotFound(target.to_string()))?;
        Ok(Resource::new(
            response.url,
            Some("text/html".into()),
            response.body,
        ))
    }

    fn load_response(&self, target: &Url) -> Result<FetchResponse, LoadError> {
        self.response(target)
            .ok_or_else(|| LoadError::NotFound(target.to_string()))
    }

    fn fetch_once(&self, request: &FetchRequest) -> Result<FetchResponse, FetchError> {
        self.fetches
            .lock()
            .expect("request log lock")
            .push(request.clone());
        Ok(self.response(&request.url).unwrap_or_else(|| {
            FetchResponse::synthetic(
                request.url.clone(),
                200,
                Some("application/javascript"),
                b"void 0;".to_vec(),
            )
        }))
    }
}

fn response(target: &str, mime: &str, body: &[u8], headers: &[(&str, &str)]) -> FetchResponse {
    let mut response = FetchResponse::synthetic(url(target), 200, Some(mime), body.to_vec());
    for (name, value) in headers {
        response.headers.append_raw(name, value);
    }
    response
}

fn browser_with_policies(
    headers: &[(&str, &str)],
) -> (Browser, Rc<ManualNetwork>, Rc<ManualClock>) {
    let loader = PolicyLoader::default();
    loader.insert(response(
        PAGE,
        "text/html",
        b"<html><head><title>Reporting test</title></head><body></body></html>",
        headers,
    ));
    loader.insert(response(
        CROSS_SITE_SCRIPT,
        "application/javascript",
        b"void 0;",
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    let clock = Rc::new(ManualClock::new());
    let browser = Browser::open_with_single_hop_network(
        Box::new(loader),
        network.clone(),
        &url(PAGE),
        clock.clone(),
    )
    .expect("Browser commits the top-level response");
    (browser, network, clock)
}

fn browser_with_policies_single_hop(
    headers: &[(&str, &str)],
) -> (Browser, Rc<ManualNetwork>, Rc<ManualClock>) {
    let loader = PolicyLoader::default();
    loader.insert(response(
        PAGE,
        "text/html",
        b"<html><head><title>Reporting test</title></head><body></body></html>",
        headers,
    ));
    loader.insert(response(
        CROSS_SITE_SCRIPT,
        "application/javascript",
        b"void 0;",
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    let clock = Rc::new(ManualClock::new());
    let browser = Browser::open_with_single_hop_network(
        Box::new(loader),
        network.clone(),
        &url(PAGE),
        clock.clone(),
    )
    .expect("Browser commits the top-level response");
    (browser, network, clock)
}

fn mediate_script(browser: &Browser, request_id: u64) -> BrokerToRenderer {
    let tab_id = 41;
    let context = TabSecurityContext::from_document_url(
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
        &context,
        &RendererToBroker::RequestSubresource {
            tab_id,
            request_id,
            url: CROSS_SITE_SCRIPT.into(),
            destination: "script".into(),
            mode: "no-cors".into(),
            integrity: None,
            extra_headers: Vec::new(),
        },
    )
}

fn report_body(network: &ManualNetwork) -> String {
    report_body_for(network, REPORT_ENDPOINT)
}

fn report_body_for(network: &ManualNetwork, endpoint: &str) -> String {
    let requests = network.requests();
    let posts: Vec<_> = requests
        .iter()
        .filter(|request| request.method.as_str() == "POST")
        .collect();
    assert_eq!(
        posts.len(),
        1,
        "one endpoint should receive one coalesced POST"
    );
    assert_eq!(posts[0].url, url(endpoint));
    String::from_utf8(posts[0].body.clone().expect("report POST has a body"))
        .expect("report body is UTF-8")
}

fn cors_report_response(target: &str, status: u16) -> FetchResponse {
    let mut response =
        FetchResponse::synthetic(url(target), status, Some("text/plain"), Vec::new());
    response
        .headers
        .insert_raw("access-control-allow-origin", "*");
    response
        .headers
        .insert_raw("access-control-allow-methods", "POST");
    response
        .headers
        .insert_raw("access-control-allow-headers", "content-type");
    response
}

fn drain_reporting(browser: &mut Browser) {
    for _ in 0..8 {
        browser.document_mut().deliver_network_completions();
        browser.pump_reporting();
        if browser.reporting_coordinator_handle().borrow().is_idle() {
            return;
        }
    }
    panic!("Reporting API delivery did not settle within the bounded test turns");
}

#[test]
fn report_only_coep_and_integrity_violations_are_sent_without_blocking_or_credentials() {
    let (mut browser, network, _) = browser_with_policies(&[
        (
            "Reporting-Endpoints",
            r#"coep="https://reports.test/collect", sri="https://reports.test/collect""#,
        ),
        (
            "Cross-Origin-Embedder-Policy-Report-Only",
            r#"require-corp; report-to="coep""#,
        ),
        (
            "Integrity-Policy-Report-Only",
            "blocked-destinations=(script), endpoints=(sri)",
        ),
    ]);

    assert!(browser.cookie_jar().borrow_mut().store_set_cookie(
        "report-secret=1; Path=/; Secure; SameSite=None",
        &url(REPORT_ENDPOINT),
        0,
    ));
    let mut report_response = cors_report_response(REPORT_ENDPOINT, 204);
    report_response.headers.insert_raw(
        "set-cookie",
        "reply-secret=1; Path=/; Secure; SameSite=None",
    );
    network.respond(REPORT_ENDPOINT, report_response);
    network.set_auto_complete(true);

    let result = mediate_script(&browser, 1);
    assert!(
        matches!(result, BrokerToRenderer::SubresourceResponse { .. }),
        "report-only policy violations must not block subresource delivery: {result:?}"
    );

    browser.pump_reporting();
    drain_reporting(&mut browser);
    let requests = network.requests();
    assert_eq!(
        requests.len(),
        2,
        "cross-origin report delivery needs preflight"
    );
    let preflight = requests
        .iter()
        .find(|request| request.method.as_str() == "OPTIONS")
        .expect("cross-origin report must preflight");
    let post = requests
        .iter()
        .find(|request| request.method.as_str() == "POST")
        .expect("successful preflight must be followed by report POST");
    assert_eq!(post.url, url(REPORT_ENDPOINT));
    assert!(post.headers.get("cookie").is_none());
    assert_eq!(
        post.headers.get("origin").as_deref(),
        Some("https://page.test")
    );
    assert!(post.headers.get("referer").is_none());
    assert_eq!(
        preflight.headers.get("origin").as_deref(),
        Some("https://page.test")
    );
    assert_eq!(
        preflight
            .headers
            .get("access-control-request-method")
            .as_deref(),
        Some("POST")
    );
    assert_eq!(
        preflight
            .headers
            .get("access-control-request-headers")
            .as_deref(),
        Some("content-type")
    );
    assert!(preflight.headers.get("cookie").is_none());
    assert!(preflight.headers.get("referer").is_none());

    let body = report_body(&network);
    assert!(body.contains(r#""type":"coep""#));
    assert!(body.contains(r#""disposition":"reporting""#));
    assert!(body.contains(r#""type":"corp""#));
    assert!(body.contains(r#""type":"integrity-violation""#));
    assert!(body.contains(r#""reportOnly":true"#));

    // The Document's page Fetch registry must never see a Reporting API
    // completion, even though both use the same underlying transport.
    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());

    let cookies = browser
        .cookie_jar()
        .borrow()
        .get_document_cookie(&url(REPORT_ENDPOINT), 0);
    assert!(cookies.contains("report-secret=1"));
    assert!(
        !cookies.contains("reply-secret=1"),
        "credentials=omit must ignore Set-Cookie from report delivery: {cookies}"
    );
}

#[test]
fn cross_origin_reporting_requires_cors_preflight_and_fails_closed_without_approval() {
    let (mut browser, network, _) = browser_with_policies(&[
        (
            "Reporting-Endpoints",
            r#"sri="https://reports.test/collect""#,
        ),
        (
            "Integrity-Policy-Report-Only",
            "blocked-destinations=(script), endpoints=(sri)",
        ),
    ]);
    // A successful HTTP response without the required CORS grant must not
    // authorize the report POST to the cross-origin endpoint.
    network.respond_with(REPORT_ENDPOINT, 204, "text/plain", Vec::new());
    network.set_auto_complete(true);

    assert!(matches!(
        mediate_script(&browser, 11),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();
    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();

    let requests = network.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method.as_str(), "OPTIONS");
    assert!(requests[0]
        .headers
        .get("access-control-request-method")
        .is_some());
    assert_eq!(
        browser.reporting_coordinator_handle().borrow().retry_len(),
        0,
        "failed CORS preflight is a permanent policy block and must not retry"
    );
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());
}

#[test]
fn actual_cors_failure_invalidates_the_cached_reporting_preflight_grant() {
    let (mut browser, network, _clock) = browser_with_policies(&[
        (
            "Reporting-Endpoints",
            r#"sri="https://reports.test/collect""#,
        ),
        (
            "Integrity-Policy-Report-Only",
            "blocked-destinations=(script), endpoints=(sri)",
        ),
    ]);
    network.set_auto_complete(false);

    assert!(matches!(
        mediate_script(&browser, 12),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();

    let (preflight_id, _) = network
        .pending()
        .first()
        .cloned()
        .expect("cross-origin report must begin with OPTIONS");
    assert_eq!(network.requests()[0].method.as_str(), "OPTIONS");
    assert!(network.complete_with(preflight_id, Ok(cors_report_response(REPORT_ENDPOINT, 204)),));
    assert_eq!(browser.document_mut().deliver_network_completions(), 0);

    let (post_id, _) = network
        .pending()
        .first()
        .cloned()
        .expect("successful preflight must dispatch POST");
    assert_eq!(network.requests()[1].method.as_str(), "POST");
    let missing_cors_grant =
        FetchResponse::synthetic(url(REPORT_ENDPOINT), 204, Some("text/plain"), Vec::new());
    assert!(network.complete_with(post_id, Ok(missing_cors_grant)));
    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();
    assert_eq!(
        browser.reporting_coordinator_handle().borrow().retry_len(),
        0,
        "permanent CORS failure must not enter retry queue"
    );
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());

    assert!(matches!(
        mediate_script(&browser, 13),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();
    let requests = network.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[2].method.as_str(),
        "OPTIONS",
        "an actual-response CORS failure must clear the cached preflight grant"
    );
}

#[test]
fn report_delivery_redirect_is_rejected_and_credentials_remain_omitted() {
    const REDIRECTED_ENDPOINT: &str = "https://page.test/collect-v2";
    let (mut browser, network, _) = browser_with_policies_single_hop(&[
        ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
        (
            "Integrity-Policy-Report-Only",
            "blocked-destinations=(script), endpoints=(sri)",
        ),
    ]);
    assert!(browser.cookie_jar().borrow_mut().store_set_cookie(
        "report-secret=1; Path=/; Secure; SameSite=None",
        &url(SAME_ORIGIN_ENDPOINT),
        0,
    ));

    let mut redirect = FetchResponse::synthetic(
        url(SAME_ORIGIN_ENDPOINT),
        302,
        Some("text/plain"),
        Vec::new(),
    );
    redirect.headers.insert_raw("location", REDIRECTED_ENDPOINT);
    redirect.headers.insert_raw(
        "set-cookie",
        "redirect-secret=1; Path=/; Secure; SameSite=None",
    );
    network.respond(SAME_ORIGIN_ENDPOINT, redirect);

    let mut final_response = FetchResponse::synthetic(
        url(REDIRECTED_ENDPOINT),
        204,
        Some("text/plain"),
        Vec::new(),
    );
    final_response.headers.insert_raw(
        "set-cookie",
        "final-secret=1; Path=/; Secure; SameSite=None",
    );
    network.respond(REDIRECTED_ENDPOINT, final_response);
    network.set_auto_complete(true);

    assert!(matches!(
        mediate_script(&browser, 9),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();

    assert_eq!(network.requests().len(), 1);
    assert_eq!(network.requests()[0].url, url(SAME_ORIGIN_ENDPOINT));
    assert!(network.requests()[0].headers.get("cookie").is_none());

    // Reporting POSTs refuse redirects rather than forwarding report contents.
    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();
    assert_eq!(network.requests().len(), 1);
    assert_eq!(
        browser.reporting_coordinator_handle().borrow().retry_len(),
        0,
        "a permanently rejected redirect must not enter retry queue"
    );
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());

    let cookies = browser
        .cookie_jar()
        .borrow()
        .get_document_cookie(&url(SAME_ORIGIN_ENDPOINT), 0);
    assert!(cookies.contains("report-secret=1"));
    assert!(!cookies.contains("redirect-secret=1"));
    assert!(!cookies.contains("final-secret=1"));
}

#[test]
fn report_delivery_cross_origin_redirect_is_blocked() {
    const ATTACKER_ENDPOINT: &str = "https://attacker.test/collect";
    let (mut browser, network, _) = browser_with_policies_single_hop(&[
        (
            "Reporting-Endpoints",
            r#"sri="https://reports.test/collect""#,
        ),
        (
            "Integrity-Policy-Report-Only",
            "blocked-destinations=(script), endpoints=(sri)",
        ),
    ]);
    network.set_auto_complete(false);

    assert!(matches!(
        mediate_script(&browser, 10),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();

    let (preflight_id, _) = network
        .pending()
        .first()
        .cloned()
        .expect("cross-origin CORS preflight starts");
    assert!(network.complete_with(preflight_id, Ok(cors_report_response(REPORT_ENDPOINT, 204)),));
    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();

    let (post_id, _) = network
        .pending()
        .first()
        .cloned()
        .expect("report POST follows successful preflight");
    let mut redirect = cors_report_response(REPORT_ENDPOINT, 302);
    redirect.headers.insert_raw("location", ATTACKER_ENDPOINT);
    assert!(network.complete_with(post_id, Ok(redirect)));
    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();

    assert_eq!(
        network.requests().len(),
        2,
        "the endpoint redirect must not dispatch a request to another origin"
    );
    assert!(network
        .requests()
        .iter()
        .all(|request| request.url != url(ATTACKER_ENDPOINT)));
    assert_eq!(
        browser.reporting_coordinator_handle().borrow().retry_len(),
        0,
        "a rejected redirect is a permanent policy failure and must not retry"
    );
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());
}

#[test]
fn enforced_coep_and_report_only_integrity_violations_still_block_and_report() {
    let (mut browser, network, _) = browser_with_policies(&[
        (
            "Reporting-Endpoints",
            r#"coep="https://reports.test/collect", sri="https://reports.test/collect""#,
        ),
        (
            "Cross-Origin-Embedder-Policy",
            r#"require-corp; report-to="coep""#,
        ),
        (
            "Integrity-Policy-Report-Only",
            "blocked-destinations=(script), endpoints=(sri)",
        ),
    ]);
    network.respond(REPORT_ENDPOINT, cors_report_response(REPORT_ENDPOINT, 204));
    network.set_auto_complete(true);

    let result = mediate_script(&browser, 2);
    assert!(
        matches!(result, BrokerToRenderer::SubresourceDenied { .. }),
        "enforced policy violations must continue to block the resource: {result:?}"
    );

    browser.pump_reporting();
    drain_reporting(&mut browser);
    let body = report_body(&network);
    assert!(body.contains(r#""type":"coep""#));
    assert!(body.contains(r#""disposition":"enforce""#));
    assert!(body.contains(r#""type":"integrity-violation""#));
    assert!(body.contains(r#""reportOnly":true"#));

    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());
}

#[test]
fn enforced_integrity_policy_blocks_before_fetch_and_sends_violation_report() {
    let loader = PolicyLoader::default();
    loader.insert(response(
        PAGE,
        "text/html",
        b"<html><body>Integrity preflight</body></html>",
        &[
            ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
            (
                "Integrity-Policy",
                "blocked-destinations=(script), endpoints=(sri)",
            ),
        ],
    ));
    loader.insert(response(
        CROSS_SITE_SCRIPT,
        "application/javascript",
        b"void 0;",
        &[],
    ));
    let fetches = loader.fetches.clone();
    let network = Rc::new(ManualNetwork::new());
    let clock = Rc::new(ManualClock::new());
    let mut browser =
        Browser::open_with_single_hop_network(Box::new(loader), network.clone(), &url(PAGE), clock)
            .expect("Browser commits the enforced Integrity-Policy document");
    network.respond_with(SAME_ORIGIN_ENDPOINT, 204, "text/plain", Vec::new());
    network.set_auto_complete(true);

    let result = mediate_script(&browser, 12);
    assert!(
        matches!(result, BrokerToRenderer::SubresourceDenied { ref reason, .. }
            if reason.contains("PolicyBlocked")),
        "enforced Integrity-Policy must deny a no-cors script before fetch: {result:?}"
    );
    assert!(
        fetches.lock().expect("request log lock").is_empty(),
        "the blocked subresource must never reach ResourceLoader::fetch_once"
    );

    browser.pump_reporting();
    drain_reporting(&mut browser);
    let requests = network.requests();
    assert_eq!(
        requests.len(),
        1,
        "the violation report uses its same-origin endpoint"
    );
    assert_eq!(requests[0].method.as_str(), "POST");
    assert_eq!(requests[0].url, url(SAME_ORIGIN_ENDPOINT));
    let body = report_body_for(&network, SAME_ORIGIN_ENDPOINT);
    assert!(body.contains(r#""type":"integrity-violation""#));
    assert!(body.contains(r#""reportOnly":false"#));
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());
}

#[test]
fn report_delivery_retries_after_backoff_and_completes_through_reporting_router() {
    let (mut browser, network, clock) = browser_with_policies(&[
        ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
        (
            "Integrity-Policy-Report-Only",
            "blocked-destinations=(script), endpoints=(sri)",
        ),
    ]);
    network.respond_with(SAME_ORIGIN_ENDPOINT, 503, "text/plain", Vec::new());
    network.set_auto_complete(true);

    assert!(matches!(
        mediate_script(&browser, 3),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();
    assert_eq!(network.requests().len(), 1);

    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();
    assert_eq!(
        browser.reporting_coordinator_handle().borrow().retry_len(),
        1
    );

    network.respond_with(SAME_ORIGIN_ENDPOINT, 204, "text/plain", Vec::new());
    clock.advance_ms(1_000.0);
    browser.pump_reporting();
    assert_eq!(network.requests().len(), 2, "the due retry must dispatch");

    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());
}

#[test]
fn settle_network_drains_reporting_delivery_without_page_fetches() {
    let (mut browser, network, _) = browser_with_policies(&[
        (
            "Reporting-Endpoints",
            r#"sri="https://reports.test/collect""#,
        ),
        (
            "Integrity-Policy-Report-Only",
            "blocked-destinations=(script), endpoints=(sri)",
        ),
    ]);
    network.respond(REPORT_ENDPOINT, cors_report_response(REPORT_ENDPOINT, 204));
    network.set_auto_complete(true);

    assert!(matches!(
        mediate_script(&browser, 8),
        BrokerToRenderer::SubresourceResponse { .. }
    ));

    // No page Fetch is pending here: the only outstanding network operations
    // are the Reporting API's OPTIONS preflight and POST, both drained by
    // settle_network.
    browser.settle_network(8);
    let requests = network.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method.as_str(), "OPTIONS");
    assert_eq!(requests[1].method.as_str(), "POST");
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());
    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
}

#[test]
fn endpoint_410_removes_group_and_prevents_future_delivery() {
    let (mut browser, network, _) = browser_with_policies(&[
        ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
        (
            "Integrity-Policy-Report-Only",
            "blocked-destinations=(script), endpoints=(sri)",
        ),
    ]);
    network.respond_with(SAME_ORIGIN_ENDPOINT, 410, "text/plain", Vec::new());
    network.set_auto_complete(true);

    assert!(matches!(
        mediate_script(&browser, 4),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();
    assert_eq!(network.requests().len(), 1);

    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();
    assert!(browser
        .reporting_coordinator_handle()
        .borrow()
        .endpoint_state()
        .is_removed(&url(SAME_ORIGIN_ENDPOINT)));

    assert!(matches!(
        mediate_script(&browser, 5),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();
    assert_eq!(
        network.requests().len(),
        1,
        "a removed endpoint must not receive later reports"
    );
}

#[test]
fn previous_document_reports_survive_navigation_with_separate_endpoint_maps() {
    const NEXT_PAGE: &str = "https://page.test/next.html";
    const OLD_ENDPOINT: &str = "https://page.test/old";
    const NEW_ENDPOINT: &str = "https://page.test/new";

    let loader = PolicyLoader::default();
    loader.insert(response(
        PAGE,
        "text/html",
        b"<html><body>old document</body></html>",
        &[
            ("Reporting-Endpoints", r#"sri-old="https://page.test/old""#),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(sri-old)",
            ),
        ],
    ));
    loader.insert(response(
        NEXT_PAGE,
        "text/html",
        b"<html><body>new document</body></html>",
        &[
            ("Reporting-Endpoints", r#"sri-new="https://page.test/new""#),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(sri-new)",
            ),
        ],
    ));
    loader.insert(response(
        CROSS_SITE_SCRIPT,
        "application/javascript",
        b"void 0;",
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    let clock = Rc::new(ManualClock::new());
    let mut browser =
        Browser::open_with_single_hop_network(Box::new(loader), network.clone(), &url(PAGE), clock)
            .expect("Browser commits the old document");

    network.respond_with(OLD_ENDPOINT, 204, "text/plain", Vec::new());
    network.respond_with(NEW_ENDPOINT, 204, "text/plain", Vec::new());
    network.set_auto_complete(true);

    assert!(matches!(
        mediate_script(&browser, 6),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser
        .navigate(&url(NEXT_PAGE))
        .expect("navigation commits the replacement document");
    assert!(matches!(
        mediate_script(&browser, 7),
        BrokerToRenderer::SubresourceResponse { .. }
    ));

    browser.pump_reporting();
    let requests = network.requests();
    assert_eq!(requests.len(), 2);
    let urls: Vec<String> = requests
        .iter()
        .map(|request| request.url.to_string())
        .collect();
    assert!(urls.iter().any(|value| value == OLD_ENDPOINT));
    assert!(urls.iter().any(|value| value == NEW_ENDPOINT));

    assert_eq!(browser.document_mut().deliver_network_completions(), 0);
    browser.pump_reporting();
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());
}

#[test]
fn retired_reporting_coordinators_are_bounded_and_cancel_old_in_flight_deliveries() {
    const DOCUMENTS_WITH_REPORTS: usize = 8;
    const MAX_RETIRED: usize = 4;

    let loader = PolicyLoader::default();
    for index in 0..=DOCUMENTS_WITH_REPORTS {
        let page_url = format!("https://page.test/{index}.html");
        loader.insert(response(
            &page_url,
            "text/html",
            b"<html><body>reporting retention test</body></html>",
            &[
                ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
                (
                    "Integrity-Policy-Report-Only",
                    "blocked-destinations=(script), endpoints=(sri)",
                ),
            ],
        ));
    }
    loader.insert(response(
        CROSS_SITE_SCRIPT,
        "application/javascript",
        b"void 0;",
        &[],
    ));

    let network = Rc::new(ManualNetwork::new());
    let clock = Rc::new(ManualClock::new());
    let mut browser = Browser::open_with_single_hop_network(
        Box::new(loader),
        network.clone(),
        &url("https://page.test/0.html"),
        clock,
    )
    .expect("Browser commits the first document");

    for index in 0..DOCUMENTS_WITH_REPORTS {
        assert!(matches!(
            mediate_script(&browser, 100 + index as u64),
            BrokerToRenderer::SubresourceResponse { .. }
        ));
        browser.pump_reporting();

        let next_url = url(&format!("https://page.test/{}.html", index + 1));
        browser
            .navigate(&next_url)
            .expect("navigation commits the next document");

        assert_eq!(
            browser.retired_reporting_coordinator_count(),
            (index + 1).min(MAX_RETIRED),
            "retired coordinator count must remain session-bounded"
        );
        assert_eq!(
            network.pending_count(),
            (index + 1).min(MAX_RETIRED),
            "eviction must cancel the oldest in-flight reporting request"
        );
    }

    assert_eq!(network.requests().len(), DOCUMENTS_WITH_REPORTS);
    assert_eq!(
        browser.discarded_reporting_report_count(),
        DOCUMENTS_WITH_REPORTS - MAX_RETIRED,
        "evicted document reports must be accounted for"
    );
}
