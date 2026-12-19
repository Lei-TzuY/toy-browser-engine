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
use browser_engine::{
    enforce_subresource_integrity, evaluate_subresource_integrity_policy,
    integrity_metadata_has_supported_expression, Browser, IntegrityPolicy,
    IntegrityPolicyContainer, IntegrityPolicyDestination, IntegrityPolicyRequestMode,
    SubresourceIntegrityError,
};

const PAGE: &str = "https://page.test/index.html";
const CROSS_SITE_SCRIPT: &str = "https://cdn.test/app.js";
const SAME_ORIGIN_SCRIPT: &str = "https://page.test/app.js";
const SAME_ORIGIN_ENDPOINT: &str = "https://page.test/collect";

const SHA256_OK: &str = "sha256-Jok2eyBcFs4y7UIAlCuLix4mLfxw2byfvHfElpmk8d8=";
const SHA384_OK: &str = "sha384-xGY5+2SLy7sVzWpRRtIYtTmlK8feFq07VSi1ixAtRoi5HuFeR2Lz+5roxSCgi6m1";
const SHA384_OK_URLSAFE: &str =
    "sha384-xGY5-2SLy7sVzWpRRtIYtTmlK8feFq07VSi1ixAtRoi5HuFeR2Lz-5roxSCgi6m1";
const SHA512_OK: &str = "sha512-n7u7Wg8yn5eC4jVvpB2Jz5s2lDJ8GpNNavKp3y1/k2zoNxf7UTGWpM5VSEcXCM1xNMKumbPDV7yrsur8e5t1cA==";

fn url(value: &str) -> Url {
    Url::parse(value).expect("valid URL")
}

#[derive(Clone, Default)]
struct TestLoader {
    responses: Arc<Mutex<HashMap<String, FetchResponse>>>,
    fetches: Arc<Mutex<Vec<FetchRequest>>>,
}

impl TestLoader {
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

impl ResourceLoader for TestLoader {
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

type BrowserHarness = (
    Browser,
    Rc<ManualNetwork>,
    Rc<ManualClock>,
    Arc<Mutex<Vec<FetchRequest>>>,
);

fn open_browser(loader: TestLoader, page_url: &str) -> BrowserHarness {
    let fetches = loader.fetches.clone();
    let network = Rc::new(ManualNetwork::new());
    let clock = Rc::new(ManualClock::new());
    let browser = Browser::open_with_single_hop_network(
        Box::new(loader),
        network.clone(),
        &url(page_url),
        clock.clone(),
    )
    .expect("Browser commits document");
    (browser, network, clock, fetches)
}

fn mediate(
    browser: &Browser,
    request_id: u64,
    target_url: &str,
    destination: &str,
    mode: &str,
    integrity: Option<&str>,
) -> BrokerToRenderer {
    let tab_id = 1;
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
            url: target_url.to_string(),
            destination: destination.to_string(),
            mode: mode.to_string(),
            integrity: integrity.map(str::to_string),
            extra_headers: Vec::new(),
        },
    )
}

fn drain_reporting(browser: &mut Browser) {
    for _ in 0..8 {
        browser.document_mut().deliver_network_completions();
        browser.pump_reporting();
        if browser.reporting_coordinator_handle().borrow().is_idle() {
            return;
        }
    }
    panic!("Reporting API delivery did not settle within bounded turns");
}

// =========================================================================
// P0: Integrity Parser Differential
// =========================================================================

#[test]
fn p0_leading_newline_cr_ff_integrity_must_fail_closed_before_dispatch_and_never_deliver_tampered_bytes(
) {
    let bogus = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    for prefix in ["\n", "\r", "\x0c"] {
        let metadata = format!("{prefix}sha256-{bogus}");
        assert!(
            !integrity_metadata_has_supported_expression(&metadata),
            "non-WSP prefix {prefix:?} must not count as supported integrity metadata"
        );

        let loader = TestLoader::default();
        loader.insert(make_response(
            PAGE,
            200,
            "text/html",
            b"<html></html>",
            &[
                ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
                (
                    "Integrity-Policy",
                    "blocked-destinations=(script), endpoints=(sri)",
                ),
            ],
        ));
        loader.insert(make_response(
            CROSS_SITE_SCRIPT,
            200,
            "application/javascript",
            b"alert('tampered')",
            &[("access-control-allow-origin", "*")],
        ));
        let (mut browser, network, _clock, fetches) = open_browser(loader, PAGE);
        network.respond_with(SAME_ORIGIN_ENDPOINT, 204, "text/plain", Vec::new());
        network.set_auto_complete(true);

        let res = mediate(
            &browser,
            1,
            CROSS_SITE_SCRIPT,
            "script",
            "cors",
            Some(&metadata),
        );
        assert!(
            matches!(res, BrokerToRenderer::SubresourceDenied { ref reason, .. } if reason.contains("PolicyBlocked")),
            "enforced Integrity-Policy must block {metadata:?} before dispatch: {res:?}"
        );
        assert!(
            fetches.lock().unwrap().is_empty(),
            "enforced Integrity-Policy must block {metadata:?} before fetch_once"
        );

        drain_reporting(&mut browser);
        let posts: Vec<_> = network
            .requests()
            .into_iter()
            .filter(|r| r.method.as_str() == "POST")
            .collect();
        assert_eq!(
            posts.len(),
            1,
            "must emit integrity-violation report for {metadata:?}"
        );
        let body = String::from_utf8(posts[0].body.clone().unwrap()).unwrap();
        assert!(body.contains(r#""type":"integrity-violation""#));
        assert!(body.contains(r#""reportOnly":false"#));
    }
}

#[test]
fn p0_report_only_leading_whitespace_malformed_or_unsupported_never_delivers_tampered_bytes() {
    for metadata in [
        "\nsha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        "\rsha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        "\x0csha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        "sha256-deadbeef",
        "not-a-valid-hash",
        "sha999-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
    ] {
        let loader = TestLoader::default();
        loader.insert(make_response(
            PAGE,
            200,
            "text/html",
            b"<html></html>",
            &[
                ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
                (
                    "Integrity-Policy-Report-Only",
                    "blocked-destinations=(script), endpoints=(sri)",
                ),
            ],
        ));
        loader.insert(make_response(
            SAME_ORIGIN_SCRIPT,
            200,
            "application/javascript",
            b"alert('tampered')",
            &[],
        ));
        let (mut browser, network, _clock, _fetches) = open_browser(loader, PAGE);
        network.respond_with(SAME_ORIGIN_ENDPOINT, 204, "text/plain", Vec::new());
        network.set_auto_complete(true);

        let res = mediate(
            &browser,
            2,
            SAME_ORIGIN_SCRIPT,
            "script",
            "same-origin",
            Some(metadata),
        );
        assert!(
            matches!(res, BrokerToRenderer::SubresourceDenied { ref reason, .. } if reason.contains("IntegrityMismatch")),
            "report-only malformed/unsupported metadata {metadata:?} must still deny tampered bytes: {res:?}"
        );

        drain_reporting(&mut browser);
        let posts: Vec<_> = network
            .requests()
            .into_iter()
            .filter(|r| r.method.as_str() == "POST")
            .collect();
        assert_eq!(
            posts.len(),
            1,
            "report-only must emit report for {metadata:?}"
        );
        let body = String::from_utf8(posts[0].body.clone().unwrap()).unwrap();
        assert!(body.contains(r#""reportOnly":true"#));
    }
}

#[test]
fn p0_url_safe_base64_and_hyphen_differential_is_consistent_and_verifies_real_digests() {
    // 1. Valid URL-safe SHA-384 containing '-' must pass policy AND verify genuine bytes,
    //    while rejecting tampered bytes.
    let policy = IntegrityPolicyContainer {
        enforced: IntegrityPolicy::parse("blocked-destinations=(script), endpoints=(sri)"),
        report_only: IntegrityPolicy::default(),
    };
    assert!(integrity_metadata_has_supported_expression(
        SHA384_OK_URLSAFE
    ));
    assert!(enforce_subresource_integrity(
        &policy,
        IntegrityPolicyDestination::Script,
        SHA384_OK_URLSAFE,
        IntegrityPolicyRequestMode::Cors,
        false,
        b"ok",
    )
    .is_ok());
    assert_eq!(
        enforce_subresource_integrity(
            &policy,
            IntegrityPolicyDestination::Script,
            SHA384_OK_URLSAFE,
            IntegrityPolicyRequestMode::Cors,
            false,
            b"tampered",
        ),
        Err(SubresourceIntegrityError::IntegrityMismatch)
    );

    // 2. Bogus URL-safe digest containing '-' with exact SHA-256 decoded length:
    //    policy and parser must agree, and tampered bytes must fail with IntegrityMismatch.
    let bogus_urlsafe = "sha256-AAAA-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    assert!(integrity_metadata_has_supported_expression(bogus_urlsafe));
    assert_eq!(
        enforce_subresource_integrity(
            &policy,
            IntegrityPolicyDestination::Script,
            bogus_urlsafe,
            IntegrityPolicyRequestMode::Cors,
            false,
            b"tampered",
        ),
        Err(SubresourceIntegrityError::IntegrityMismatch)
    );

    // 3. Mixed standard + URL-safe alphabets or invalid length with '-' must NOT pass
    //    Integrity-Policy request gate (PolicyBlocked before fetch_once).
    for invalid in [
        "sha256-AA+A-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        "sha256-AAAA-AAAA",
    ] {
        assert!(
            !integrity_metadata_has_supported_expression(invalid),
            "invalid {invalid} must not satisfy Integrity-Policy"
        );
        let decision = evaluate_subresource_integrity_policy(
            &policy,
            IntegrityPolicyDestination::Script,
            invalid,
            IntegrityPolicyRequestMode::Cors,
            false,
        );
        assert!(decision.blocked);
        assert!(decision.enforced_violation);
        assert_eq!(
            enforce_subresource_integrity(
                &policy,
                IntegrityPolicyDestination::Script,
                invalid,
                IntegrityPolicyRequestMode::Cors,
                false,
                b"tampered",
            ),
            Err(SubresourceIntegrityError::PolicyBlocked)
        );
    }
}

#[test]
fn p0_valid_sha256_384_512_succeed_on_genuine_bytes_and_reject_tampered_bytes() {
    for valid in [SHA256_OK, SHA384_OK, SHA512_OK] {
        let loader = TestLoader::default();
        loader.insert(make_response(
            PAGE,
            200,
            "text/html",
            b"<html></html>",
            &[
                ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
                (
                    "Integrity-Policy",
                    "blocked-destinations=(script), endpoints=(sri)",
                ),
            ],
        ));
        loader.insert(make_response(
            CROSS_SITE_SCRIPT,
            200,
            "application/javascript",
            b"ok",
            &[("access-control-allow-origin", "*")],
        ));
        let (mut browser, network, _clock, _fetches) = open_browser(loader, PAGE);
        network.set_auto_complete(true);

        let res = mediate(
            &browser,
            3,
            CROSS_SITE_SCRIPT,
            "script",
            "cors",
            Some(valid),
        );
        assert!(
            matches!(res, BrokerToRenderer::SubresourceResponse { ref body, .. } if body == b"ok"),
            "valid metadata {valid} must allow genuine bytes: {res:?}"
        );
        browser.pump_reporting();
        assert!(
            network.requests().is_empty(),
            "valid SRI must emit 0 reports"
        );
    }

    // Tampered bytes must be rejected for all three SHA-2 strengths.
    for valid in [SHA256_OK, SHA384_OK, SHA512_OK] {
        let loader = TestLoader::default();
        loader.insert(make_response(
            PAGE,
            200,
            "text/html",
            b"<html></html>",
            &[(
                "Integrity-Policy",
                "blocked-destinations=(script), endpoints=(sri)",
            )],
        ));
        loader.insert(make_response(
            CROSS_SITE_SCRIPT,
            200,
            "application/javascript",
            b"tampered",
            &[("access-control-allow-origin", "*")],
        ));
        let (browser, _network, _clock, _fetches) = open_browser(loader, PAGE);
        let res = mediate(
            &browser,
            4,
            CROSS_SITE_SCRIPT,
            "script",
            "cors",
            Some(valid),
        );
        assert!(
            matches!(res, BrokerToRenderer::SubresourceDenied { ref reason, .. } if reason.contains("IntegrityMismatch")),
            "tampered bytes must be denied for {valid}: {res:?}"
        );
    }
}

#[test]
fn p0_empty_and_whitespace_only_metadata_are_blocked_before_dispatch_under_enforced_policy() {
    for empty in ["", "   \t  "] {
        let loader = TestLoader::default();
        loader.insert(make_response(
            PAGE,
            200,
            "text/html",
            b"<html></html>",
            &[
                ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
                (
                    "Integrity-Policy",
                    "blocked-destinations=(script), endpoints=(sri)",
                ),
            ],
        ));
        let fetches = loader.fetches.clone();
        let (mut browser, network, _clock, _) = open_browser(loader, PAGE);
        network.respond_with(SAME_ORIGIN_ENDPOINT, 204, "text/plain", Vec::new());
        network.set_auto_complete(true);

        let res = mediate(
            &browser,
            5,
            CROSS_SITE_SCRIPT,
            "script",
            "cors",
            Some(empty),
        );
        assert!(matches!(
            res,
            BrokerToRenderer::SubresourceDenied { ref reason, .. } if reason.contains("PolicyBlocked")
        ));
        assert!(fetches.lock().unwrap().is_empty());
        drain_reporting(&mut browser);
        assert_eq!(network.requests().len(), 1);
    }
}

// =========================================================================
// P1: Cross-Origin Redirect Information Leakage (COEP blockedURL)
// =========================================================================

#[test]
fn p1_coep_report_does_not_leak_cross_origin_redirect_path_or_query_in_blocked_url() {
    let attacker_page = "https://attacker.test/index.html";
    let attacker_collect = "https://attacker.test/collect";
    let victim_start = "https://victim.test/me";
    let victim_secret = "https://victim.test/users/alice-secret?code=oauth123#frag";

    let loader = TestLoader::default();
    loader.insert(make_response(
        attacker_page,
        200,
        "text/html",
        b"<html></html>",
        &[
            (
                "Reporting-Endpoints",
                r#"coep="https://attacker.test/collect""#,
            ),
            (
                "Cross-Origin-Embedder-Policy",
                r#"require-corp; report-to="coep""#,
            ),
        ],
    ));
    let mut redir = make_response(victim_start, 302, "text/plain", b"", &[]);
    redir.headers.insert_raw("location", victim_secret);
    loader.insert(redir);
    loader.insert(make_response(victim_secret, 200, "image/png", b"PNG", &[]));

    let (mut browser, network, _clock, _fetches) = open_browser(loader, attacker_page);
    network.respond_with(attacker_collect, 204, "text/plain", Vec::new());
    network.set_auto_complete(true);

    let res = mediate(&browser, 10, victim_start, "image", "no-cors", None);
    assert!(matches!(res, BrokerToRenderer::SubresourceDenied { .. }));

    drain_reporting(&mut browser);
    let posts: Vec<_> = network
        .requests()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST")
        .collect();
    assert_eq!(posts.len(), 1);
    let body = String::from_utf8(posts[0].body.clone().unwrap()).unwrap();
    assert!(
        body.contains(r#""blockedURL":"https://victim.test/me""#),
        "COEP blockedURL must use initial request URL, got: {body}"
    );
    assert!(
        !body.contains("alice-secret") && !body.contains("oauth123") && !body.contains("frag"),
        "COEP report leaked secret redirect target: {body}"
    );
}

#[test]
fn p1_coep_report_only_same_origin_to_cross_origin_redirect_uses_initial_request_url() {
    let attacker_page = "https://attacker.test/index.html";
    let attacker_redir = "https://attacker.test/redir";
    let attacker_collect = "https://attacker.test/collect";
    let victim_secret = "https://victim.test/private/path?token=topsecret";

    let loader = TestLoader::default();
    loader.insert(make_response(
        attacker_page,
        200,
        "text/html",
        b"<html></html>",
        &[
            (
                "Reporting-Endpoints",
                r#"coep="https://attacker.test/collect""#,
            ),
            (
                "Cross-Origin-Embedder-Policy-Report-Only",
                r#"require-corp; report-to="coep""#,
            ),
        ],
    ));
    let mut redir = make_response(attacker_redir, 302, "text/plain", b"", &[]);
    redir.headers.insert_raw("location", victim_secret);
    loader.insert(redir);
    loader.insert(make_response(
        victim_secret,
        200,
        "application/javascript",
        b"void 0;",
        &[],
    ));

    let (mut browser, network, _clock, _fetches) = open_browser(loader, attacker_page);
    network.respond_with(attacker_collect, 204, "text/plain", Vec::new());
    network.set_auto_complete(true);

    let res = mediate(&browser, 11, attacker_redir, "script", "no-cors", None);
    assert!(matches!(res, BrokerToRenderer::SubresourceResponse { .. }));

    drain_reporting(&mut browser);
    let posts: Vec<_> = network
        .requests()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST")
        .collect();
    assert_eq!(posts.len(), 1);
    let body = String::from_utf8(posts[0].body.clone().unwrap()).unwrap();
    assert!(
        body.contains(r#""blockedURL":"https://attacker.test/redir""#),
        "COEP-Report-Only blockedURL must use initial request URL, got: {body}"
    );
    assert!(
        !body.contains("victim.test") && !body.contains("topsecret"),
        "COEP-Report-Only leaked cross-origin redirect target: {body}"
    );
}

// =========================================================================
// P1: HSTS Upgrade and CORS Preflight Bypass
// =========================================================================

#[test]
fn p1_http_localhost_hsts_upgrade_requires_cors_preflight_and_blocks_post_when_preflight_fails() {
    let page = "http://localhost:8080/index.html";
    let https_collect = "https://localhost:8080/collect";
    let loader = TestLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        b"<html></html>",
        &[
            ("Reporting-Endpoints", r#"sri="/collect""#),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(sri)",
            ),
        ],
    ));
    let (mut browser, network, _clock, _fetches) = open_browser(loader, page);
    assert!(browser.hsts_cache().borrow_mut().observe_response(
        &url("https://localhost:8080/"),
        "max-age=3600",
        0
    ));
    // Return 204 without Access-Control-Allow-Origin -> preflight fails.
    network.respond_with(https_collect, 204, "text/plain", Vec::new());
    network.set_auto_complete(true);

    let res = mediate(
        &browser,
        20,
        "http://cdn.test/app.js",
        "script",
        "no-cors",
        None,
    );
    assert!(matches!(res, BrokerToRenderer::SubresourceResponse { .. }));

    browser.pump_reporting();
    browser.document_mut().deliver_network_completions();
    browser.pump_reporting();

    let requests = network.requests();
    assert_eq!(
        requests.len(),
        1,
        "failed preflight must never dispatch POST; got requests: {requests:?}"
    );
    assert_eq!(requests[0].method.as_str(), "OPTIONS");
    assert_eq!(requests[0].url, url(https_collect));
    assert_eq!(
        requests[0].headers.get("origin").as_deref(),
        Some("http://localhost:8080")
    );
    assert!(requests.iter().all(|r| r.method.as_str() != "POST"));
}

#[test]
fn p1_http_localhost_hsts_upgrade_allows_post_only_after_valid_preflight() {
    let page = "http://localhost:8080/index.html";
    let https_collect = "https://localhost:8080/collect";
    let loader = TestLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        b"<html></html>",
        &[
            ("Reporting-Endpoints", r#"sri="/collect""#),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(sri)",
            ),
        ],
    ));
    let (mut browser, network, _clock, _fetches) = open_browser(loader, page);
    assert!(browser.hsts_cache().borrow_mut().observe_response(
        &url("https://localhost:8080/"),
        "max-age=3600",
        0
    ));

    let mut cors_ok = make_response(https_collect, 204, "text/plain", b"", &[]);
    cors_ok
        .headers
        .insert_raw("access-control-allow-origin", "http://localhost:8080");
    cors_ok
        .headers
        .insert_raw("access-control-allow-methods", "POST");
    cors_ok
        .headers
        .insert_raw("access-control-allow-headers", "content-type");
    network.respond(https_collect, cors_ok);
    network.set_auto_complete(true);

    let res = mediate(
        &browser,
        21,
        "http://cdn.test/app.js",
        "script",
        "no-cors",
        None,
    );
    assert!(matches!(res, BrokerToRenderer::SubresourceResponse { .. }));

    drain_reporting(&mut browser);
    let requests = network.requests();
    assert_eq!(
        requests.len(),
        2,
        "must send OPTIONS then POST: {requests:?}"
    );
    assert_eq!(requests[0].method.as_str(), "OPTIONS");
    assert_eq!(requests[0].url, url(https_collect));
    assert_eq!(requests[1].method.as_str(), "POST");
    assert_eq!(requests[1].url, url(https_collect));
    assert_eq!(
        requests[1].headers.get("origin").as_deref(),
        Some("http://localhost:8080")
    );
    assert!(requests[1].headers.get("cookie").is_none());
    assert!(requests[1].headers.get("authorization").is_none());
    assert!(requests[1].headers.get("referer").is_none());
}

#[test]
fn p1_expired_localhost_hsts_does_not_falsely_upgrade_same_origin_reporting() {
    let page = "http://localhost:8080/index.html";
    let http_collect = "http://localhost:8080/collect";
    let loader = TestLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        b"<html></html>",
        &[
            ("Reporting-Endpoints", r#"sri="/collect""#),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(sri)",
            ),
        ],
    ));
    let (mut browser, network, clock, _fetches) = open_browser(loader, page);
    assert!(browser.hsts_cache().borrow_mut().observe_response(
        &url("https://localhost:8080/"),
        "max-age=1",
        0
    ));
    clock.advance_ms(2_000.0);
    network.respond_with(http_collect, 204, "text/plain", Vec::new());
    network.set_auto_complete(true);

    let res = mediate(
        &browser,
        22,
        "http://cdn.test/app.js",
        "script",
        "no-cors",
        None,
    );
    assert!(matches!(res, BrokerToRenderer::SubresourceResponse { .. }));

    drain_reporting(&mut browser);
    let requests = network.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method.as_str(), "POST");
    assert_eq!(requests[0].url, url(http_collect));
}

// =========================================================================
// P2: Opaque no-CORS SRI Hashing Oracle
// =========================================================================

#[test]
fn p2_no_cors_cross_origin_sri_cannot_oracle_authenticated_opaque_response() {
    let attacker_page = "https://attacker.test/index.html";
    let victim_secret = "https://victim.test/secret.js";
    let secret_body = b"secret-token=12345;";
    let matching_digest = SHA256_OK; // intentional mismatch vs real; let's compute real below
    let _ = matching_digest;
    // SHA-256("ok") vs SHA-256("wrong") - set victim body to b"ok" so SHA256_OK matches!
    let victim_body = b"ok";
    let wrong_digest = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    let setup = || {
        let loader = TestLoader::default();
        loader.insert(make_response(
            attacker_page,
            200,
            "text/html",
            b"<html></html>",
            &[],
        ));
        loader.insert(make_response(
            victim_secret,
            200,
            "application/javascript",
            victim_body,
            &[],
        ));
        let (browser, _network, _clock, fetches) = open_browser(loader, attacker_page);
        assert!(browser.cookie_jar().borrow_mut().store_set_cookie(
            "session=topsecret; Path=/; Secure; SameSite=None",
            &url(victim_secret),
            0,
        ));
        (browser, fetches)
    };

    let (browser_match, fetches_match) = setup();
    let res_match = mediate(
        &browser_match,
        30,
        victim_secret,
        "script",
        "no-cors",
        Some(SHA256_OK),
    );

    let (browser_wrong, fetches_wrong) = setup();
    let res_wrong = mediate(
        &browser_wrong,
        30,
        victim_secret,
        "script",
        "no-cors",
        Some(wrong_digest),
    );

    assert!(
        matches!(res_match, BrokerToRenderer::SubresourceDenied { .. }),
        "cross-origin no-cors with matching integrity must be denied before fetch: {res_match:?}"
    );
    assert_eq!(
        res_match, res_wrong,
        "matching and mismatching digests must be indistinguishable on opaque cross-origin no-cors"
    );
    assert!(
        fetches_match.lock().unwrap().is_empty(),
        "must not dispatch authenticated request to victim.test: {:?}",
        *fetches_match.lock().unwrap()
    );
    assert!(fetches_wrong.lock().unwrap().is_empty());
    let _ = secret_body;
}

#[test]
fn p2_no_cors_same_origin_redirect_to_cross_origin_cannot_oracle_opaque_response() {
    let attacker_page = "https://attacker.test/index.html";
    let attacker_redir = "https://attacker.test/redir";
    let victim_secret = "https://victim.test/secret.js";
    let wrong_digest = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    let setup = || {
        let loader = TestLoader::default();
        loader.insert(make_response(
            attacker_page,
            200,
            "text/html",
            b"<html></html>",
            &[],
        ));
        let mut redir = make_response(attacker_redir, 302, "text/plain", b"", &[]);
        redir.headers.insert_raw("location", victim_secret);
        loader.insert(redir);
        loader.insert(make_response(
            victim_secret,
            200,
            "application/javascript",
            b"ok",
            &[],
        ));
        let (browser, _network, _clock, fetches) = open_browser(loader, attacker_page);
        assert!(browser.cookie_jar().borrow_mut().store_set_cookie(
            "session=topsecret; Path=/; Secure; SameSite=None",
            &url(victim_secret),
            0,
        ));
        (browser, fetches)
    };

    let (browser_match, fetches_match) = setup();
    let res_match = mediate(
        &browser_match,
        31,
        attacker_redir,
        "script",
        "no-cors",
        Some(SHA256_OK),
    );

    let (browser_wrong, fetches_wrong) = setup();
    let res_wrong = mediate(
        &browser_wrong,
        31,
        attacker_redir,
        "script",
        "no-cors",
        Some(wrong_digest),
    );

    assert!(matches!(
        res_match,
        BrokerToRenderer::SubresourceDenied { .. }
    ));
    assert_eq!(res_match, res_wrong);
    assert!(
        fetches_match
            .lock()
            .unwrap()
            .iter()
            .all(|req| req.url != url(victim_secret)),
        "redirect hop to cross-origin victim must be denied before fetching victim"
    );
    assert!(fetches_wrong
        .lock()
        .unwrap()
        .iter()
        .all(|req| req.url != url(victim_secret)));
}

#[test]
fn p2_same_origin_and_cors_sri_verification_remain_preserved() {
    let loader = TestLoader::default();
    loader.insert(make_response(PAGE, 200, "text/html", b"<html></html>", &[]));
    loader.insert(make_response(
        SAME_ORIGIN_SCRIPT,
        200,
        "application/javascript",
        b"ok",
        &[],
    ));
    loader.insert(make_response(
        CROSS_SITE_SCRIPT,
        200,
        "application/javascript",
        b"ok",
        &[("access-control-allow-origin", "https://page.test")],
    ));
    let (browser, _network, _clock, _fetches) = open_browser(loader, PAGE);

    assert!(matches!(
        mediate(&browser, 32, SAME_ORIGIN_SCRIPT, "script", "no-cors", Some(SHA256_OK)),
        BrokerToRenderer::SubresourceResponse { ref body, .. } if body == b"ok"
    ));
    assert!(matches!(
        mediate(
            &browser,
            33,
            SAME_ORIGIN_SCRIPT,
            "script",
            "no-cors",
            Some("sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
        ),
        BrokerToRenderer::SubresourceDenied { ref reason, .. } if reason.contains("IntegrityMismatch")
    ));
    assert!(matches!(
        mediate(&browser, 34, CROSS_SITE_SCRIPT, "script", "cors", Some(SHA256_OK)),
        BrokerToRenderer::SubresourceResponse { ref body, .. } if body == b"ok"
    ));
}

// =========================================================================
// P2: Permanent Policy Failures Must Not Retry
// =========================================================================

#[test]
fn p2_permanent_mixed_content_block_does_not_retry_or_pin_retired_coordinator() {
    let page_one = "https://page.test/one.html";
    let page_two = "https://page.test/two.html";
    let loader = TestLoader::default();
    loader.insert(make_response(
        page_one,
        200,
        "text/html",
        b"<html></html>",
        &[
            (
                "Reporting-Endpoints",
                r#"local="http://127.0.0.1:8080/collect""#,
            ),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(local)",
            ),
        ],
    ));
    loader.insert(make_response(
        page_two,
        200,
        "text/html",
        b"<html></html>",
        &[],
    ));

    let (mut browser, network, _clock, _fetches) = open_browser(loader, page_one);
    network.set_auto_complete(true);

    let res = mediate(&browser, 40, CROSS_SITE_SCRIPT, "script", "no-cors", None);
    assert!(matches!(res, BrokerToRenderer::SubresourceResponse { .. }));

    browser.pump_reporting();
    browser.pump_reporting();
    assert!(
        network.requests().is_empty(),
        "mixed-content reporting endpoint must be blocked before wire dispatch"
    );
    assert_eq!(
        browser.reporting_coordinator_handle().borrow().retry_len(),
        0,
        "permanent mixed-content FetchError::Blocked must not enter retry queue"
    );
    assert!(
        browser.reporting_coordinator_handle().borrow().is_idle(),
        "coordinator must become idle immediately after permanent policy failure"
    );

    browser
        .navigate(&url(page_two))
        .expect("navigation to page two succeeds");
    assert_eq!(
        browser.retired_reporting_coordinator_count(),
        0,
        "retired coordinator with permanent failure must not stay pinned"
    );
}

#[test]
fn p2_permanent_redirect_and_preflight_blocks_do_not_retry_while_transient_503_still_retries() {
    let page = "https://page.test/index.html";
    let same_origin_ep = "https://page.test/collect";
    let cross_origin_ep = "https://reports.test/collect";
    let transient_ep = "https://transient.test/collect";

    // 1. Rejected reporting redirect (302) -> non-retryable.
    {
        let loader = TestLoader::default();
        loader.insert(make_response(
            page,
            200,
            "text/html",
            b"<html></html>",
            &[
                ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
                (
                    "Integrity-Policy-Report-Only",
                    "blocked-destinations=(script), endpoints=(sri)",
                ),
            ],
        ));
        let (mut browser, network, _clock, _fetches) = open_browser(loader, page);
        let mut redir = make_response(same_origin_ep, 302, "text/plain", b"", &[]);
        redir
            .headers
            .insert_raw("location", "https://evil.test/collect");
        network.respond(same_origin_ep, redir);
        network.set_auto_complete(true);

        assert!(matches!(
            mediate(&browser, 41, CROSS_SITE_SCRIPT, "script", "no-cors", None),
            BrokerToRenderer::SubresourceResponse { .. }
        ));
        browser.pump_reporting();
        browser.document_mut().deliver_network_completions();
        browser.pump_reporting();

        assert_eq!(
            browser.reporting_coordinator_handle().borrow().retry_len(),
            0
        );
        assert!(browser.reporting_coordinator_handle().borrow().is_idle());
    }

    // 2. Failed CORS preflight (no ACAO) -> non-retryable.
    {
        let loader = TestLoader::default();
        loader.insert(make_response(
            page,
            200,
            "text/html",
            b"<html></html>",
            &[
                (
                    "Reporting-Endpoints",
                    r#"sri="https://reports.test/collect""#,
                ),
                (
                    "Integrity-Policy-Report-Only",
                    "blocked-destinations=(script), endpoints=(sri)",
                ),
            ],
        ));
        let (mut browser, network, _clock, _fetches) = open_browser(loader, page);
        network.respond_with(cross_origin_ep, 204, "text/plain", Vec::new());
        network.set_auto_complete(true);

        assert!(matches!(
            mediate(&browser, 42, CROSS_SITE_SCRIPT, "script", "no-cors", None),
            BrokerToRenderer::SubresourceResponse { .. }
        ));
        browser.pump_reporting();
        browser.document_mut().deliver_network_completions();
        browser.pump_reporting();

        assert_eq!(
            browser.reporting_coordinator_handle().borrow().retry_len(),
            0
        );
        assert!(browser.reporting_coordinator_handle().borrow().is_idle());
    }

    // 3. Transient HTTP 503 after valid preflight -> STILL retries according to policy!
    {
        let loader = TestLoader::default();
        loader.insert(make_response(
            page,
            200,
            "text/html",
            b"<html></html>",
            &[
                (
                    "Reporting-Endpoints",
                    r#"sri="https://transient.test/collect""#,
                ),
                (
                    "Integrity-Policy-Report-Only",
                    "blocked-destinations=(script), endpoints=(sri)",
                ),
            ],
        ));
        let (mut browser, network, clock, _fetches) = open_browser(loader, page);
        let mut preflight_ok = make_response(transient_ep, 204, "text/plain", b"", &[]);
        preflight_ok
            .headers
            .insert_raw("access-control-allow-origin", "https://page.test");
        preflight_ok
            .headers
            .insert_raw("access-control-allow-methods", "POST");
        preflight_ok
            .headers
            .insert_raw("access-control-allow-headers", "content-type");
        network.respond(transient_ep, preflight_ok);
        network.set_auto_complete(false);

        assert!(matches!(
            mediate(&browser, 43, CROSS_SITE_SCRIPT, "script", "no-cors", None),
            BrokerToRenderer::SubresourceResponse { .. }
        ));
        browser.pump_reporting();

        let (preflight_id, _) = network.pending()[0].clone();
        let mut preflight_resp = make_response(transient_ep, 204, "text/plain", b"", &[]);
        preflight_resp
            .headers
            .insert_raw("access-control-allow-origin", "*");
        preflight_resp
            .headers
            .insert_raw("access-control-allow-methods", "POST");
        preflight_resp
            .headers
            .insert_raw("access-control-allow-headers", "content-type");
        assert!(network.complete_with(preflight_id, Ok(preflight_resp)));
        browser.document_mut().deliver_network_completions();

        let (post_id, _) = network.pending()[0].clone();
        let mut unavailable = make_response(transient_ep, 503, "text/plain", b"", &[]);
        unavailable
            .headers
            .insert_raw("access-control-allow-origin", "*");
        assert!(network.complete_with(post_id, Ok(unavailable)));
        browser.document_mut().deliver_network_completions();
        browser.pump_reporting();

        assert_eq!(
            browser.reporting_coordinator_handle().borrow().retry_len(),
            1,
            "transient 503 must still schedule retry"
        );
        clock.advance_ms(1_000.0);
        browser.pump_reporting();
        assert_eq!(network.requests().len(), 3);
    }
}

// =========================================================================
// P3: Page Fetch Completion Loss
// =========================================================================

#[test]
fn p3_pump_reporting_with_poll_preserves_interleaved_page_fetch_completions() {
    let page = "https://page.test/index.html";
    let data_url = "https://page.test/data";
    let collect_url = "https://page.test/collect";

    let loader = TestLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            fetch('/data')
              .then(function (r) { return r.text(); })
              .then(function (t) { console.log('fetched:' + t); });
        </script>"#,
        &[
            ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(sri)",
            ),
        ],
    ));
    let (mut browser, network, _clock, _fetches) = open_browser(loader, page);
    network.set_auto_complete(false);

    // First tick dispatches the page fetch('/data') outbox to ManualNetwork.
    browser.tick();

    // Queue reporting violation alongside the already-in-flight page fetch('/data').
    assert!(matches!(
        mediate(&browser, 50, CROSS_SITE_SCRIPT, "script", "no-cors", None),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();

    // Both page fetch and reporting POST are now pending in ManualNetwork.
    let pending = network.pending();
    assert_eq!(
        pending.len(),
        2,
        "expected 1 page fetch and 1 reporting POST"
    );
    for (id, req_url) in pending {
        if req_url == data_url {
            assert!(network.complete_with(
                id,
                Ok(make_response(data_url, 200, "text/plain", b"ok", &[])),
            ));
        } else {
            assert_eq!(req_url, collect_url);
            assert!(network.complete_with(
                id,
                Ok(make_response(collect_url, 204, "text/plain", b"", &[])),
            ));
        }
    }

    // Call pump_reporting_with_poll() BEFORE tick().
    browser.pump_reporting_with_poll();
    assert!(
        browser.reporting_coordinator_handle().borrow().is_idle(),
        "reporting completion must be routed to reporting runtime"
    );

    // Subsequent tick() must still deliver the page fetch completion exactly once.
    let report = browser.tick();
    assert_eq!(
        report.network_completions, 1,
        "page fetch completion must not be dropped by pump_reporting_with_poll()"
    );
    assert_eq!(browser.document().runtime.console, vec!["fetched:ok"]);
    assert!(!browser.document().has_pending_network());

    // No duplicate delivery on another tick.
    let second = browser.tick();
    assert_eq!(second.network_completions, 0);
    assert_eq!(browser.document().runtime.console, vec!["fetched:ok"]);
}

#[test]
fn p3_pump_reporting_with_poll_respects_page_fetch_cancel_before_tick() {
    let page = "https://page.test/index.html";
    let data_url = "https://page.test/data";
    let collect_url = "https://page.test/collect";

    let loader = TestLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        br#"<script>
            fetch('/data')
              .then(function () { console.log('unexpected'); });
        </script>"#,
        &[
            ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(sri)",
            ),
        ],
    ));
    let (mut browser, network, _clock, _fetches) = open_browser(loader, page);
    network.set_auto_complete(false);

    browser.tick();

    assert!(matches!(
        mediate(&browser, 51, CROSS_SITE_SCRIPT, "script", "no-cors", None),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    browser.pump_reporting();

    let mut page_fetch_id = None;
    for (id, req_url) in network.pending() {
        if req_url == data_url {
            page_fetch_id = Some(id);
            assert!(network.complete_with(
                id,
                Ok(make_response(data_url, 200, "text/plain", b"ok", &[])),
            ));
        } else {
            assert!(network.complete_with(
                id,
                Ok(make_response(collect_url, 204, "text/plain", b"", &[])),
            ));
        }
    }
    let page_fetch_id = page_fetch_id.expect("page fetch pending");

    browser.pump_reporting_with_poll();
    assert!(browser.reporting_coordinator_handle().borrow().is_idle());
    assert!(browser.cancel_page_fetch(page_fetch_id));
    let report = browser.tick();
    assert_eq!(report.network_completions, 0);
    assert!(browser.document().runtime.console.is_empty());
}

// =========================================================================
// P3: Remaining Reporting Correctness (5 Sub-Items)
// =========================================================================

#[test]
fn p3_reporting_coep_report_only_credentialless_does_not_misattribute_credentials() {
    let page = "https://page.test/index.html";
    let collect = "https://page.test/collect";
    let loader = TestLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        b"<html></html>",
        &[
            ("Reporting-Endpoints", r#"coep="https://page.test/collect""#),
            (
                "Cross-Origin-Embedder-Policy-Report-Only",
                r#"credentialless; report-to="coep""#,
            ),
        ],
    ));
    loader.insert(make_response(
        CROSS_SITE_SCRIPT,
        200,
        "application/javascript",
        b"void 0;",
        &[],
    ));
    let (mut browser, network, _clock, fetches) = open_browser(loader, page);
    assert!(browser.cookie_jar().borrow_mut().store_set_cookie(
        "session=abc; Path=/; Secure; SameSite=None",
        &url(CROSS_SITE_SCRIPT),
        0,
    ));
    network.respond_with(collect, 204, "text/plain", Vec::new());
    network.set_auto_complete(true);

    let res = mediate(&browser, 60, CROSS_SITE_SCRIPT, "script", "no-cors", None);
    assert!(matches!(res, BrokerToRenderer::SubresourceResponse { .. }));

    // Enforced COEP is unsafe-none, so wire request still carried cookies,
    // while counterfactual COEP-Report-Only: credentialless must NOT generate
    // a false-positive report because under credentialless it would omit creds.
    let wire_reqs = fetches.lock().unwrap();
    assert_eq!(wire_reqs.len(), 1);
    assert_eq!(
        wire_reqs[0].headers.get("cookie").as_deref(),
        Some("session=abc")
    );

    drain_reporting(&mut browser);
    assert!(
        network.requests().is_empty(),
        "COEP-Report-Only: credentialless must not emit false-positive report: {:?}",
        network.requests()
    );
}

#[test]
fn p3_reporting_endpoints_rejects_raw_spaces_and_accepts_percent_encoded() {
    let base = url("https://example.test/app/page.html");
    let endpoints = browser_engine::ReportingEndpoints::parse_with_base(
        r#"space_path="https://reports.test/a b", space_query="https://reports.test/collect?q=1 2", space_host="https://rep orts.test/collect", rel_space="/a b", encoded="https://reports.test/a%20b", ok="/collect""#,
        &base,
    );

    assert!(endpoints.get("space_path").is_none());
    assert!(endpoints.get("space_query").is_none());
    assert!(endpoints.get("space_host").is_none());
    assert!(endpoints.get("rel_space").is_none());
    assert_eq!(
        endpoints.get("encoded").unwrap().to_string(),
        "https://reports.test/a%20b"
    );
    assert_eq!(
        endpoints.get("ok").unwrap().to_string(),
        "https://example.test/collect"
    );
}

#[test]
fn p3_reporting_explicit_443_and_implicit_https_port_are_equivalent_for_batching_and_410() {
    let page = "https://page.test/index.html";
    let loader = TestLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        b"<html></html>",
        &[
            (
                "Reporting-Endpoints",
                r#"ep443="https://page.test:443/collect", ep_implicit="https://page.test/collect", ep8443="https://page.test:8443/collect""#,
            ),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(ep443 ep_implicit)",
            ),
        ],
    ));
    let (mut browser, network, _clock, _fetches) = open_browser(loader, page);
    // Return 410 Gone on the first delivery.
    network.respond_with("https://page.test/collect", 410, "text/plain", Vec::new());
    network.set_auto_complete(true);

    assert!(matches!(
        mediate(&browser, 61, CROSS_SITE_SCRIPT, "script", "no-cors", None),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    drain_reporting(&mut browser);

    // ep443 and ep_implicit must coalesce into 1 batch and 1 POST!
    let posts: Vec<_> = network
        .requests()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST")
        .collect();
    assert_eq!(
        posts.len(),
        1,
        ":443 and implicit HTTPS port must coalesce into 1 POST: {posts:?}"
    );
    assert!(
        browser
            .reporting_coordinator_handle()
            .borrow()
            .endpoint_state()
            .is_removed(&url("https://page.test:443/collect")),
        "410 on implicit port must suppress :443 alias"
    );
    assert!(
        browser
            .reporting_coordinator_handle()
            .borrow()
            .endpoint_state()
            .is_removed(&url("https://page.test/collect")),
        "410 must suppress implicit port"
    );
    assert!(
        !browser
            .reporting_coordinator_handle()
            .borrow()
            .endpoint_state()
            .is_removed(&url("https://page.test:8443/collect")),
        "non-default :8443 must remain distinct"
    );
}

#[test]
fn p3_reporting_duplicate_endpoints_in_integrity_policy_are_deduplicated() {
    let page = "https://page.test/index.html";
    let collect = "https://page.test/collect";
    let loader = TestLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        b"<html></html>",
        &[
            ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
            (
                "Integrity-Policy",
                "blocked-destinations=(script), endpoints=(sri sri sri)",
            ),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(sri sri)",
            ),
        ],
    ));
    let (mut browser, network, _clock, _fetches) = open_browser(loader, page);
    network.respond_with(collect, 204, "text/plain", Vec::new());
    network.set_auto_complete(true);

    assert!(matches!(
        mediate(&browser, 62, CROSS_SITE_SCRIPT, "script", "no-cors", None),
        BrokerToRenderer::SubresourceDenied { .. }
    ));
    drain_reporting(&mut browser);

    let posts: Vec<_> = network
        .requests()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST")
        .collect();
    assert_eq!(posts.len(), 1);
    let body = String::from_utf8(posts[0].body.clone().unwrap()).unwrap();
    // Should contain exactly 1 enforced report and 1 report-only report (2 total), not 5!
    assert_eq!(
        body.matches(r#""type":"integrity-violation""#).count(),
        2,
        "duplicate endpoints in Integrity-Policy must be deduplicated, got: {body}"
    );
    assert_eq!(body.matches(r#""reportOnly":false"#).count(), 1);
    assert_eq!(body.matches(r#""reportOnly":true"#).count(), 1);
}

#[test]
fn p3_reporting_initial_report_age_ms_tracks_enqueue_to_dispatch_elapsed_time() {
    let page = "https://page.test/index.html";
    let collect = "https://page.test/collect";
    let loader = TestLoader::default();
    loader.insert(make_response(
        page,
        200,
        "text/html",
        b"<html></html>",
        &[
            ("Reporting-Endpoints", r#"sri="https://page.test/collect""#),
            (
                "Integrity-Policy-Report-Only",
                "blocked-destinations=(script), endpoints=(sri)",
            ),
        ],
    ));
    let (mut browser, network, clock, _fetches) = open_browser(loader, page);
    network.respond_with(collect, 503, "text/plain", Vec::new());
    network.set_auto_complete(true);

    // Enqueue at t = 1_000 ms, then advance 375 ms before pumping reporting.
    clock.advance_ms(1_000.0);
    assert!(matches!(
        mediate(&browser, 63, CROSS_SITE_SCRIPT, "script", "no-cors", None),
        BrokerToRenderer::SubresourceResponse { .. }
    ));
    clock.advance_ms(375.0);
    browser.pump_reporting();

    let requests = network.requests();
    assert_eq!(requests.len(), 1);
    let initial_body = String::from_utf8(requests[0].body.clone().unwrap()).unwrap();
    assert!(
        initial_body.contains(r#""age":375"#),
        "initial report age must reflect 375 ms elapsed since enqueue, got: {initial_body}"
    );

    // Process 503 at t = 1_375 ms -> scheduled at 2_375 ms with min_age = 1_375 ms.
    // Advance 1_200 ms (200 ms overrun) to t = 2_575 ms -> retry age must be 1_575 ms.
    browser.pump_reporting_with_poll();
    clock.advance_ms(1_200.0);
    browser.pump_reporting();

    let requests = network.requests();
    assert_eq!(requests.len(), 2);
    let retry_body = String::from_utf8(requests[1].body.clone().unwrap()).unwrap();
    assert!(
        retry_body.contains(r#""age":1575"#),
        "retry age must include initial 375 ms + 1000 ms backoff + 200 ms overrun, got: {retry_body}"
    );
}
