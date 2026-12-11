use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use browser_engine::broker::{BrokerResourceMediator, TabSecurityContext};
use browser_engine::ipc::{BrokerToRenderer, RendererToBroker};
use browser_engine::net::{
    FetchError, FetchRequest, FetchResponse, LoadError, Resource, ResourceLoader, Url,
};
use browser_engine::Browser;

const PAGE: &str = "https://page.test/index.html";
const CROSS_SITE_SCRIPT: &str = "https://cdn.test/app.js";
const SAME_ORIGIN_SCRIPT: &str = "https://page.test/app.js";

fn url(value: &str) -> Url {
    Url::parse(value).expect("valid test URL")
}

#[derive(Clone, Default)]
struct PolicyLoader {
    responses: Arc<Mutex<HashMap<String, FetchResponse>>>,
    requests: Arc<Mutex<Vec<FetchRequest>>>,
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

    fn requests(&self) -> Vec<FetchRequest> {
        self.requests.lock().expect("request log lock").clone()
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
        self.requests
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

fn sandboxed_browser(headers: &[(&str, &str)], resource_url: &str) -> (Browser, PolicyLoader) {
    let loader = PolicyLoader::default();
    loader.insert(response(
        PAGE,
        "text/html",
        b"<html><head><title>Policy test</title></head><body></body></html>",
        headers,
    ));
    loader.insert(response(
        resource_url,
        "application/javascript",
        b"void 0;",
        &[],
    ));
    let browser = Browser::open_sandboxed(Box::new(loader.clone()), &url(PAGE))
        .expect("sandboxed Browser commits the top-level response");
    (browser, loader)
}

fn mediate(
    browser: &Browser,
    request_id: u64,
    target: &str,
    destination: &str,
) -> BrokerToRenderer {
    mediate_with_integrity(browser, request_id, target, destination, None)
}

fn mediate_with_integrity(
    browser: &Browser,
    request_id: u64,
    target: &str,
    destination: &str,
    integrity: Option<&str>,
) -> BrokerToRenderer {
    mediate_with_mode_and_integrity(
        browser,
        request_id,
        target,
        destination,
        "no-cors",
        integrity,
    )
}

fn mediate_with_mode_and_integrity(
    browser: &Browser,
    request_id: u64,
    target: &str,
    destination: &str,
    mode: &str,
    integrity: Option<&str>,
) -> BrokerToRenderer {
    let tab_id = 17;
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
    let mediator = BrokerResourceMediator::new(browser.loader_arc());
    let request = RendererToBroker::RequestSubresource {
        tab_id,
        request_id,
        url: target.to_string(),
        destination: destination.to_string(),
        mode: mode.into(),
        integrity: integrity.map(str::to_string),
        extra_headers: Vec::new(),
    };
    mediator.handle_subresource_request(tab_id, &context, &request)
}

#[test]
fn committed_coep_require_corp_blocks_cross_site_no_cors_subresource() {
    let (browser, _) = sandboxed_browser(
        &[("Cross-Origin-Embedder-Policy", "require-corp")],
        CROSS_SITE_SCRIPT,
    );

    let result = mediate(&browser, 1, CROSS_SITE_SCRIPT, "script");
    assert!(
        matches!(result, BrokerToRenderer::SubresourceDenied { ref reason, .. }
            if reason.contains("CORP/COEP")),
        "enforced COEP must be applied to the committed Broker context: {result:?}"
    );
}

#[test]
fn committed_coep_report_only_never_blocks_cross_site_no_cors_subresource() {
    let (browser, _) = sandboxed_browser(
        &[("Cross-Origin-Embedder-Policy-Report-Only", "require-corp")],
        CROSS_SITE_SCRIPT,
    );

    let result = mediate(&browser, 2, CROSS_SITE_SCRIPT, "script");
    assert!(
        matches!(result, BrokerToRenderer::SubresourceResponse { .. }),
        "report-only COEP must not block delivery: {result:?}"
    );
}

#[test]
fn committed_credentialless_coep_omits_cross_origin_cookies_and_set_cookie() {
    let (browser, loader) = sandboxed_browser(
        &[("Cross-Origin-Embedder-Policy", "credentialless")],
        CROSS_SITE_SCRIPT,
    );
    loader.insert(response(
        CROSS_SITE_SCRIPT,
        "application/javascript",
        b"void 0;",
        &[(
            "set-cookie",
            "response-secret=1; Path=/; Secure; SameSite=None",
        )],
    ));
    assert!(browser.cookie_jar().borrow_mut().store_set_cookie(
        "request-secret=1; Path=/; Secure; SameSite=None",
        &url("https://cdn.test/"),
        0,
    ));

    let result = mediate(&browser, 9, CROSS_SITE_SCRIPT, "script");
    assert!(
        matches!(result, BrokerToRenderer::SubresourceResponse { .. }),
        "credentialless COEP should allow an uncredentialed cross-origin no-CORS response: {result:?}"
    );

    let requests = loader.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].headers.get("cookie").is_none(),
        "COEP credentialless must suppress cross-origin Cookie headers"
    );
    let visible = browser
        .cookie_jar()
        .borrow()
        .get_document_cookie(&url("https://cdn.test/"), 0);
    assert!(
        !visible.contains("response-secret=1"),
        "Set-Cookie from a credentialless request must not enter the Browser cookie jar: {visible}"
    );
}

#[test]
fn report_only_credentialless_does_not_change_cross_origin_credentials() {
    let (browser, loader) = sandboxed_browser(
        &[("Cross-Origin-Embedder-Policy-Report-Only", "credentialless")],
        CROSS_SITE_SCRIPT,
    );
    loader.insert(response(
        CROSS_SITE_SCRIPT,
        "application/javascript",
        b"void 0;",
        &[(
            "set-cookie",
            "report-only-response=1; Path=/; Secure; SameSite=None",
        )],
    ));
    assert!(browser.cookie_jar().borrow_mut().store_set_cookie(
        "report-only-request=1; Path=/; Secure; SameSite=None",
        &url("https://cdn.test/"),
        0,
    ));

    let result = mediate(&browser, 10, CROSS_SITE_SCRIPT, "script");
    assert!(
        matches!(result, BrokerToRenderer::SubresourceResponse { .. }),
        "report-only COEP must not block the response: {result:?}"
    );

    let requests = loader.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].headers.get("cookie").as_deref(),
        Some("report-only-request=1"),
        "report-only credentialless must not alter the enforced credentials mode"
    );
    let visible = browser
        .cookie_jar()
        .borrow()
        .get_document_cookie(&url("https://cdn.test/"), 0);
    assert!(
        visible.contains("report-only-response=1"),
        "report-only credentialless must not suppress Set-Cookie processing: {visible}"
    );
}

#[test]
fn committed_integrity_policy_blocks_script_without_integrity_metadata() {
    let (browser, _) = sandboxed_browser(
        &[("integrity-policy", "blocked-destinations=(script)")],
        SAME_ORIGIN_SCRIPT,
    );

    let result = mediate(&browser, 3, SAME_ORIGIN_SCRIPT, "script");
    assert!(
        matches!(result, BrokerToRenderer::SubresourceDenied { ref reason, .. }
            if reason.contains("Integrity-Policy")),
        "enforced Integrity-Policy must reach the Broker: {result:?}"
    );
}

#[test]
fn integrity_policy_only_blocks_the_configured_destination() {
    let (browser, _) = sandboxed_browser(
        &[("integrity-policy", "blocked-destinations=(script)")],
        SAME_ORIGIN_SCRIPT,
    );

    let result = mediate(&browser, 11, SAME_ORIGIN_SCRIPT, "style");
    assert!(
        matches!(result, BrokerToRenderer::SubresourceResponse { .. }),
        "a script-only Integrity-Policy must not block a style destination: {result:?}"
    );
}

#[test]
fn committed_integrity_policy_report_only_never_blocks_script() {
    let (browser, _) = sandboxed_browser(
        &[(
            "integrity-policy-report-only",
            "blocked-destinations=(script)",
        )],
        SAME_ORIGIN_SCRIPT,
    );

    let result = mediate(&browser, 4, SAME_ORIGIN_SCRIPT, "script");
    assert!(
        matches!(result, BrokerToRenderer::SubresourceResponse { .. }),
        "report-only Integrity-Policy must not block delivery: {result:?}"
    );
}

#[test]
fn no_cors_same_origin_sri_metadata_does_not_bypass_enforced_integrity_policy() {
    let (browser, loader) = sandboxed_browser(
        &[("integrity-policy", "blocked-destinations=(script)")],
        SAME_ORIGIN_SCRIPT,
    );

    let result = mediate_with_mode_and_integrity(
        &browser,
        8,
        SAME_ORIGIN_SCRIPT,
        "script",
        "same-origin",
        Some("sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ="),
    );
    assert!(
        matches!(result, BrokerToRenderer::SubresourceDenied { ref reason, .. }
            if reason.contains("PolicyBlocked")),
        "no-cors mode must remain blocked even with valid SRI metadata: {result:?}"
    );
    assert!(
        loader.requests().is_empty(),
        "Integrity-Policy must block the request before the resource is fetched"
    );
}

#[test]
fn same_origin_mode_valid_sri_metadata_satisfies_enforced_integrity_policy() {
    let (browser, loader) = sandboxed_browser(
        &[("integrity-policy", "blocked-destinations=(script)")],
        SAME_ORIGIN_SCRIPT,
    );

    let result = mediate_with_mode_and_integrity(
        &browser,
        12,
        SAME_ORIGIN_SCRIPT,
        "script",
        "same-origin",
        Some("sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ="),
    );
    assert!(
        matches!(result, BrokerToRenderer::SubresourceResponse { .. }),
        "valid SRI metadata in same-origin mode must satisfy Integrity-Policy: {result:?}"
    );
    assert_eq!(loader.requests().len(), 1);
}

#[test]
fn valid_sri_metadata_does_not_exempt_no_cors_requests_from_integrity_policy() {
    let loader = PolicyLoader::default();
    loader.insert(response(
        PAGE,
        "text/html",
        b"<html><body>policy</body></html>",
        &[("integrity-policy", "blocked-destinations=(script)")],
    ));
    loader.insert(response(
        SAME_ORIGIN_SCRIPT,
        "application/javascript",
        b"hello",
        &[],
    ));
    let browser =
        Browser::open_sandboxed(Box::new(loader), &url(PAGE)).expect("sandboxed document loads");

    let result = mediate_with_mode_and_integrity(
        &browser,
        9,
        SAME_ORIGIN_SCRIPT,
        "script",
        "no-cors",
        Some("sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ="),
    );
    assert!(
        matches!(result, BrokerToRenderer::SubresourceDenied { ref reason, .. }
            if reason.contains("PolicyBlocked")),
        "Integrity-Policy must reject no-cors requests even when valid SRI metadata is present: {result:?}"
    );
}

#[test]
fn redirect_response_policy_is_not_inherited_by_the_final_document() {
    let loader = PolicyLoader::default();
    loader.insert(response(
        PAGE,
        "text/html",
        b"<html><body>start</body></html>",
        &[],
    ));

    let mut redirect = FetchResponse::synthetic(
        url("https://page.test/redirect"),
        302,
        Some("text/plain"),
        Vec::new(),
    );
    redirect
        .headers
        .insert_raw("location", "https://page.test/final");
    redirect
        .headers
        .insert_raw("cross-origin-embedder-policy", "require-corp");
    loader.insert(redirect);

    loader.insert(response(
        "https://page.test/final",
        "text/html",
        b"<html><body>final</body></html>",
        &[("Cross-Origin-Embedder-Policy-Report-Only", "require-corp")],
    ));
    loader.insert(response(
        CROSS_SITE_SCRIPT,
        "application/javascript",
        b"void 0;",
        &[],
    ));

    let mut browser =
        Browser::open_sandboxed(Box::new(loader), &url(PAGE)).expect("initial document loads");
    browser
        .navigate(&url("https://page.test/redirect"))
        .expect("redirect navigation commits");

    assert_eq!(browser.url(), &url("https://page.test/final"));
    let result = mediate(&browser, 5, CROSS_SITE_SCRIPT, "script");
    assert!(
        matches!(result, BrokerToRenderer::SubresourceResponse { .. }),
        "only the final committed response's report-only policy applies: {result:?}"
    );
}

#[test]
fn navigation_replaces_old_document_policy_instead_of_leaking_it_forward() {
    let loader = PolicyLoader::default();
    loader.insert(response(
        PAGE,
        "text/html",
        b"<html><body>strict</body></html>",
        &[("Cross-Origin-Embedder-Policy", "require-corp")],
    ));
    loader.insert(response(
        "https://page.test/next",
        "text/html",
        b"<html><body>next</body></html>",
        &[],
    ));
    loader.insert(response(
        CROSS_SITE_SCRIPT,
        "application/javascript",
        b"void 0;",
        &[],
    ));

    let mut browser =
        Browser::open_sandboxed(Box::new(loader), &url(PAGE)).expect("initial document loads");
    let denied = mediate(&browser, 6, CROSS_SITE_SCRIPT, "script");
    assert!(matches!(denied, BrokerToRenderer::SubresourceDenied { .. }));

    browser
        .navigate(&url("https://page.test/next"))
        .expect("next document commits");
    let allowed = mediate(&browser, 7, CROSS_SITE_SCRIPT, "script");
    assert!(
        matches!(allowed, BrokerToRenderer::SubresourceResponse { .. }),
        "a new document without COEP must not inherit the previous document's policy: {allowed:?}"
    );
}
