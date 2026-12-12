use std::rc::Rc;

use browser_engine::browser::Browser;
use browser_engine::eventloop::ManualClock;
use browser_engine::net::{FetchResponse, ManualNetwork, MemoryLoader, Url};

fn url(input: &str) -> Url {
    Url::parse(input).expect("valid URL")
}

fn secure_policy_response() -> FetchResponse {
    let mut response = FetchResponse::synthetic(
        url("https://example.test/learn"),
        200,
        Some("text/plain"),
        b"learned".to_vec(),
    );
    response
        .headers
        .append_raw("strict-transport-security", "max-age=3600");
    response
        .headers
        .append_raw("set-cookie", "auth=secure; Path=/; Secure");
    response
}

#[test]
fn browser_fetch_uses_hsts_before_secure_cookie_selection() {
    let page = "https://example.test/index.html";
    let mut loader = MemoryLoader::new();
    loader.insert(
        page,
        r#"
            <script>
                fetch("/learn")
                  .then(function () { return fetch("http://example.test/after"); })
                  .then(function () { console.log("done"); });
            </script>
        "#,
    );

    let transport = Rc::new(ManualNetwork::new());
    transport.respond("https://example.test/learn", secure_policy_response());
    transport.respond_text("https://example.test/after", "after");

    let mut browser = Browser::open_with_network(
        Box::new(loader),
        transport.clone(),
        &url(page),
        Rc::new(ManualClock::new()),
    )
    .expect("page loads");

    // First turn dispatches the HTTPS /learn fetch. No Secure cookie exists yet.
    let first = browser.tick();
    assert_eq!(first.requests_sent, 1);
    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url.to_string(), "https://example.test/learn");
    assert!(sent[0].headers.get("cookie").is_none());

    // Deliver the HTTPS response: CookieNetwork stores the Secure cookie and
    // HstsNetwork learns the STS policy from that completion.
    assert_eq!(transport.complete_all(), 1);
    let completion = browser.tick();
    assert_eq!(completion.network_completions, 1);

    // The promise reaction calls fetch("http://example.test/after"), which
    // upgrades via HSTS to https://example.test/after (same-origin, same-site)
    // before mixed-content rejection and before Secure cookie selection.
    for _ in 0..3 {
        if transport.requests().len() >= 2 {
            break;
        }
        browser.tick();
    }

    let sent = transport.requests();
    assert_eq!(sent.len(), 2, "the chained fetch should reach transport");
    assert_eq!(
        sent[1].url.to_string(),
        "https://example.test/after",
        "Browser must route Fetch through HSTS before mixed-content and transport"
    );
    assert_eq!(
        sent[1].headers.get("cookie").as_deref(),
        Some("auth=secure"),
        "Secure-cookie selection must observe the HSTS-upgraded HTTPS URL"
    );
}

#[test]
fn http_page_hsts_upgraded_fetch_does_not_leak_same_origin_secure_cookies() {
    let page = "http://example.test/index.html";
    let mut loader = MemoryLoader::new();
    loader.insert(
        page,
        r#"
            <script>
                fetch("/learn")
                  .then(function () { return fetch("/after"); })
                  .then(function () { console.log("done"); });
            </script>
        "#,
    );

    let transport = Rc::new(ManualNetwork::new());
    transport.respond("http://example.test/learn", secure_policy_response());
    let mut after_resp = FetchResponse::synthetic(
        url("https://example.test/after"),
        200,
        Some("text/plain"),
        b"after".to_vec(),
    );
    after_resp
        .headers
        .append_raw("access-control-allow-origin", "http://example.test");
    transport.respond("https://example.test/after", after_resp);

    let mut browser = Browser::open_with_network(
        Box::new(loader),
        transport.clone(),
        &url(page),
        Rc::new(ManualClock::new()),
    )
    .expect("page loads");

    browser.tick();
    assert_eq!(transport.complete_all(), 1);
    browser.tick();
    for _ in 0..3 {
        if transport.requests().len() >= 2 {
            break;
        }
        browser.tick();
    }

    let sent = transport.requests();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[1].url.to_string(), "https://example.test/after");
    assert!(
        sent[1].headers.get("cookie").is_none(),
        "HSTS-upgraded fetch from http:// origin must NOT attach Secure cookies under default credentials=same-origin"
    );
}

#[test]
fn browser_session_network_keeps_existing_credentials_omit_policy() {
    let page = "http://example.test/index.html";
    let mut loader = MemoryLoader::new();
    loader.insert(
        page,
        r#"<script>fetch("/api", { credentials: "omit" });</script>"#,
    );

    let transport = Rc::new(ManualNetwork::new());
    let mut browser = Browser::open_with_network(
        Box::new(loader),
        transport.clone(),
        &url(page),
        Rc::new(ManualClock::new()),
    )
    .expect("page loads");

    assert!(browser.cookie_jar().borrow_mut().store_set_cookie(
        "session=old; Path=/",
        &url("http://example.test/"),
        0,
    ));

    browser.tick();
    let sent = transport.requests();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].headers.get("cookie").is_none(),
        "SessionNetwork must preserve CookieNetwork's per-FetchId omit registry"
    );
}
