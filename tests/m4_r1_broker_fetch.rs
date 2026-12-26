//! M4-R1: JavaScript `fetch()` in the confined Renderer, mediated by the
//! Broker. Every request in this file reaches a real loopback HTTP or TLS
//! socket; nothing is mocked below the Broker's own fetch pipeline.
//!
//! Two layers are covered:
//! - Broker-level tests admit `IpcFetchRequest`s into a `RendererFetchHost`
//!   exactly as the pool does and run them through `Browser`'s committed
//!   session, asserting both what script would see and what reached the wire.
//! - End-to-end tests run pages in the production sandboxed `renderer_worker`
//!   and observe `fetch()` promise settlement through painted pixels.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use browser_engine::broker::{BrokerResourceMediator, TabRendererPool, TabSecurityContext};
use browser_engine::broker_fetch::{RendererFetchHost, RendererFetchOutcome, RendererFetchResult};
use browser_engine::ipc::{
    IpcError, IpcFetchCredentials, IpcFetchMode, IpcFetchRedirect, IpcFetchRequest,
    IpcFetchResponseType,
};
use browser_engine::net::{DefaultLoader, HttpConfig, Url};
use browser_engine::script::interp::JsValue;
use browser_engine::Browser;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

const CA: &[u8] = include_bytes!("tls/ca.der");
const LEAF: &[u8] = include_bytes!("tls/leaf.der");
const KEY: &[u8] = include_bytes!("tls/leaf_key.der");

// ── Loopback server ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Recorded {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }
}

type Handler = Arc<dyn Fn(&Recorded) -> Vec<u8> + Send + Sync>;

struct Server {
    port: u16,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Server {
    fn requests_to(&self, path: &str) -> Vec<Recorded> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.path() == path)
            .cloned()
            .collect()
    }
}

fn read_request<S: Read>(stream: &mut S) -> Option<Recorded> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.split(' ');
    let method = start.next()?.to_string();
    let target = start.next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let length = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = raw[head_end + 4..].to_vec();
    while body.len() < length {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    Some(Recorded {
        method,
        target,
        headers,
        body,
    })
}

fn spawn_server(tls: bool, handler: Handler) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let tls_config = tls.then(|| {
        Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(LEAF.to_vec())],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(KEY.to_vec())),
                )
                .expect("synthetic TLS server cert"),
        )
    });
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(tcp) = stream else { continue };
            let handler = handler.clone();
            let recorded = recorded.clone();
            let tls_config = tls_config.clone();
            thread::spawn(move || serve(tcp, tls_config, handler, recorded));
        }
    });
    Server { port, requests }
}

fn serve(
    tcp: TcpStream,
    tls_config: Option<Arc<ServerConfig>>,
    handler: Handler,
    recorded: Arc<Mutex<Vec<Recorded>>>,
) {
    tcp.set_read_timeout(Some(Duration::from_secs(10))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(10))).ok();
    match tls_config {
        Some(config) => {
            let Ok(connection) = ServerConnection::new(config) else {
                return;
            };
            let mut stream = StreamOwned::new(connection, tcp);
            if let Some(request) = read_request(&mut stream) {
                recorded.lock().unwrap().push(request.clone());
                let _ = stream.write_all(&handler(&request));
                stream.conn.send_close_notify();
                let _ = stream.flush();
            }
        }
        None => {
            let mut stream = tcp;
            if let Some(request) = read_request(&mut stream) {
                recorded.lock().unwrap().push(request.clone());
                let _ = stream.write_all(&handler(&request));
                let _ = stream.flush();
            }
        }
    }
}

fn response(status: u16, headers: &[(&str, &str)], body: &str) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} X\r\n");
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

fn loader() -> DefaultLoader {
    let mut config = HttpConfig::default();
    config.extra_tls_roots.push(CA.to_vec());
    config.timeout = Duration::from_secs(10);
    DefaultLoader::new().with_http_config(config)
}

fn open(url: &str) -> Browser {
    Browser::open_sandboxed(Box::new(loader()), &Url::parse(url).unwrap())
        .expect("sandboxed Browser should commit the loopback page")
}

// ── Broker-level helpers ────────────────────────────────────────────────────

fn request(fetch_id: u64, method: &str, url: &str) -> IpcFetchRequest {
    IpcFetchRequest {
        tab_id: 1,
        document_epoch: 1,
        fetch_id,
        method: method.into(),
        url: url.into(),
        headers: Vec::new(),
        body: None,
        mode: IpcFetchMode::Cors,
        credentials: IpcFetchCredentials::SameOrigin,
        redirect: IpcFetchRedirect::Follow,
        referrer: "about:client".into(),
        referrer_policy: String::new(),
        integrity: String::new(),
    }
}

fn host_for(browser: &Browser) -> RendererFetchHost {
    let mut host = RendererFetchHost::new();
    host.begin_document(1, browser.renderer_generation());
    host
}

/// Admit requests, run them through the Broker session and return the
/// answers in delivery order.
fn run(browser: &mut Browser, requests: Vec<IpcFetchRequest>) -> Vec<RendererFetchResult> {
    let mut host = host_for(browser);
    for request in requests {
        host.admit(Box::new(request), browser.renderer_generation())
            .expect("well-formed request is admitted");
    }
    browser.settle_renderer_fetches(&mut host, 200);
    assert!(!host.has_unanswered(), "every request must be answered");
    let mut results = Vec::new();
    while let Some(result) = host.take_ready() {
        results.push(result);
    }
    results
}

fn run_one(browser: &mut Browser, request: IpcFetchRequest) -> RendererFetchOutcome {
    let mut results = run(browser, vec![request]);
    assert_eq!(results.len(), 1);
    results.remove(0).outcome
}

fn expect_response(
    outcome: &RendererFetchOutcome,
) -> (u16, IpcFetchResponseType, String, Vec<(String, String)>) {
    match outcome {
        RendererFetchOutcome::Response {
            status,
            response_type,
            body,
            headers,
            ..
        } => (
            *status,
            *response_type,
            String::from_utf8_lossy(body.as_deref().unwrap_or_default()).to_string(),
            headers.clone(),
        ),
        RendererFetchOutcome::Error(message) => {
            panic!("expected a response, got rejection {message}")
        }
    }
}

fn expect_error(outcome: &RendererFetchOutcome) -> String {
    match outcome {
        RendererFetchOutcome::Error(message) => message.clone(),
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case(name))
}

fn page_handler(
    page_headers: &'static [(&'static str, &'static str)],
) -> impl Fn(&Recorded) -> Option<Vec<u8>> {
    move |request: &Recorded| {
        (request.path() == "/page").then(|| response(200, page_headers, "<p>page</p>"))
    }
}

// ── Broker-level: same-origin GET/POST ──────────────────────────────────────

#[test]
fn broker_runs_same_origin_get_and_post_through_the_committed_session() {
    let page = page_handler(&[("Content-Type", "text/html")]);
    let server = spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            if let Some(page) = page(request) {
                return page;
            }
            match request.path() {
                "/data" => response(
                    200,
                    &[("Content-Type", "application/json"), ("X-Probe", "yes")],
                    "{\"ok\":true}",
                ),
                "/echo" => response(
                    201,
                    &[("Content-Type", "text/plain")],
                    &String::from_utf8_lossy(&request.body),
                ),
                _ => response(404, &[], "missing"),
            }
        }),
    );
    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open(&format!("{base}/page"));

    let mut post = request(2, "POST", &format!("{base}/echo"));
    post.body = Some(b"hello broker".to_vec());
    post.headers = vec![
        ("Content-Type".into(), "text/plain".into()),
        // Renderer-forged credentials and policy headers never reach the wire.
        ("Cookie".into(), "forged=1".into()),
        ("Origin".into(), "https://attacker.invalid".into()),
        ("Sec-Fetch-Site".into(), "same-origin".into()),
    ];
    let results = run(
        &mut browser,
        vec![request(1, "GET", &format!("{base}/data")), post],
    );
    assert_eq!(results.len(), 2);

    let get = results.iter().find(|r| r.fetch_id == 1).unwrap();
    let (status, kind, body, headers) = expect_response(&get.outcome);
    assert_eq!(status, 200);
    assert_eq!(kind, IpcFetchResponseType::Basic);
    assert_eq!(body, "{\"ok\":true}");
    assert!(has_header(&headers, "x-probe"));

    let post = results.iter().find(|r| r.fetch_id == 2).unwrap();
    let (status, _, body, _) = expect_response(&post.outcome);
    assert_eq!(status, 201);
    assert_eq!(body, "hello broker");

    let wire = server.requests_to("/echo");
    assert_eq!(wire.len(), 1);
    assert_eq!(wire[0].method, "POST");
    assert_eq!(wire[0].body, b"hello broker");
    assert_eq!(
        wire[0].header("cookie"),
        None,
        "forged Cookie must be dropped"
    );
    assert_ne!(wire[0].header("origin"), Some("https://attacker.invalid"));
    assert_ne!(wire[0].header("sec-fetch-site"), Some("same-origin-forged"));
}

#[test]
fn broker_rejects_invalid_methods_urls_and_body_on_get_without_network() {
    let page = page_handler(&[("Content-Type", "text/html")]);
    let server = spawn_server(
        false,
        Arc::new(move |r: &Recorded| page(r).unwrap_or_else(|| response(200, &[], "x"))),
    );
    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open(&format!("{base}/page"));

    let mut get_with_body = request(3, "GET", &format!("{base}/x"));
    get_with_body.body = Some(b"nope".to_vec());
    let mut bad_header = request(4, "GET", &format!("{base}/x"));
    bad_header.headers = vec![("X-Bad".into(), "a\r\nInjected: 1".into())];
    let results = run(
        &mut browser,
        vec![
            request(1, "TRACE", &format!("{base}/x")),
            request(2, "GET", "not a url"),
            get_with_body,
            bad_header,
        ],
    );
    assert_eq!(results.len(), 4);
    for result in &results {
        let message = expect_error(&result.outcome);
        assert!(message.starts_with("TypeError"), "{message}");
    }
    assert!(
        server.requests_to("/x").is_empty(),
        "rejected requests must not reach the network"
    );
}

// ── Broker-level: CORS ──────────────────────────────────────────────────────

#[test]
fn broker_enforces_cors_allow_and_deny_against_the_committed_origin() {
    let page = page_handler(&[("Content-Type", "text/html")]);
    let server = spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            if let Some(page) = page(request) {
                return page;
            }
            match request.path() {
                "/allowed" => {
                    let origin = request.header("origin").unwrap_or("").to_string();
                    let mut out = format!(
                        "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: {origin}\r\nX-Hidden: secret\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    )
                    .into_bytes();
                    out.shrink_to_fit();
                    out
                }
                "/denied" => response(200, &[("Content-Type", "text/plain")], "secret"),
                "/preflighted" => {
                    if request.method == "OPTIONS" {
                        let origin = request.header("origin").unwrap_or("").to_string();
                        format!(
                            "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Methods: PUT\r\nAccess-Control-Allow-Headers: x-custom\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .into_bytes()
                    } else {
                        let origin = request.header("origin").unwrap_or("").to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: {origin}\r\nContent-Length: 3\r\nConnection: close\r\n\r\nput"
                        )
                        .into_bytes()
                    }
                }
                _ => response(404, &[], ""),
            }
        }),
    );
    // Committed at 127.0.0.1; "localhost" on the same port is cross-origin.
    let mut browser = open(&format!("http://127.0.0.1:{}/page", server.port));
    let cross = format!("http://localhost:{}", server.port);

    let allowed = run_one(&mut browser, request(1, "GET", &format!("{cross}/allowed")));
    let (status, kind, body, headers) = expect_response(&allowed);
    assert_eq!(
        (status, kind, body.as_str()),
        (200, IpcFetchResponseType::Cors, "ok")
    );
    assert!(
        !has_header(&headers, "x-hidden"),
        "non-safelisted headers are CORS-filtered in the Broker"
    );
    let wire = server.requests_to("/allowed");
    assert_eq!(
        wire[0].header("origin"),
        Some(format!("http://127.0.0.1:{}", server.port).as_str())
    );

    let denied = run_one(&mut browser, request(2, "GET", &format!("{cross}/denied")));
    let message = expect_error(&denied);
    assert!(
        message.contains("CORS") || message.contains("same-origin"),
        "{message}"
    );

    let mut put = request(3, "PUT", &format!("{cross}/preflighted"));
    put.headers = vec![("X-Custom".into(), "1".into())];
    put.body = Some(b"x".to_vec());
    let preflighted = run_one(&mut browser, put);
    let (status, kind, body, _) = expect_response(&preflighted);
    assert_eq!(
        (status, kind, body.as_str()),
        (200, IpcFetchResponseType::Cors, "put")
    );
    let wire = server.requests_to("/preflighted");
    assert_eq!(
        wire[0].method, "OPTIONS",
        "Broker performs the CORS preflight"
    );
    assert_eq!(wire[1].method, "PUT");

    // same-origin mode never leaves for a cross-origin target.
    let mut same_origin_only = request(4, "GET", &format!("{cross}/allowed"));
    same_origin_only.mode = IpcFetchMode::SameOrigin;
    let before = server.requests_to("/allowed").len();
    let message = expect_error(&run_one(&mut browser, same_origin_only));
    assert!(message.contains("same-origin"), "{message}");
    assert_eq!(server.requests_to("/allowed").len(), before);
}

// ── Broker-level: credentials and cookies ───────────────────────────────────

#[test]
fn broker_applies_cookie_credentials_and_never_exposes_set_cookie() {
    let page = page_handler(&[
        ("Content-Type", "text/html"),
        ("Set-Cookie", "sid=abc; Path=/"),
    ]);
    let server = spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            if let Some(page) = page(request) {
                return page;
            }
            match request.path() {
                "/whoami" => response(
                    200,
                    &[
                        ("Content-Type", "text/plain"),
                        ("Set-Cookie", "next=1; Path=/"),
                    ],
                    request.header("cookie").unwrap_or("none"),
                ),
                "/credentialed" => {
                    let origin = request.header("origin").unwrap_or("").to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nAccess-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Credentials: true\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                    )
                    .into_bytes()
                }
                _ => response(404, &[], ""),
            }
        }),
    );
    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open(&format!("{base}/page"));

    let (_, _, body, headers) = expect_response(&run_one(
        &mut browser,
        request(1, "GET", &format!("{base}/whoami")),
    ));
    assert_eq!(
        body, "sid=abc",
        "same-origin credentials send the Broker-owned cookie"
    );
    assert!(
        !has_header(&headers, "set-cookie"),
        "Set-Cookie never crosses to the Renderer"
    );
    assert!(
        browser
            .cookie_jar()
            .borrow()
            .get_http_cookie_header_for_context(
                &Url::parse(&format!("{base}/")).unwrap(),
                0,
                browser_engine::cookie_same_site::SameSiteRequestContext::new(
                    true,
                    false,
                    browser_engine::net::Method::Get
                ),
            )
            .unwrap_or_default()
            .contains("next=1"),
        "Set-Cookie is absorbed by the Broker jar"
    );

    let mut omit = request(2, "GET", &format!("{base}/whoami"));
    omit.credentials = IpcFetchCredentials::Omit;
    let (_, _, body, _) = expect_response(&run_one(&mut browser, omit));
    assert_eq!(body, "none", "credentials: omit sends no cookie");

    // Cross-origin credentialed CORS: cookies for localhost are not sent with
    // the default mode and require ACAC when included.
    let cross = format!("http://localhost:{}", server.port);
    let mut include = request(3, "GET", &format!("{cross}/credentialed"));
    include.credentials = IpcFetchCredentials::Include;
    let (status, kind, _, _) = expect_response(&run_one(&mut browser, include));
    assert_eq!((status, kind), (200, IpcFetchResponseType::Cors));
}

// ── Broker-level: redirects ─────────────────────────────────────────────────

#[test]
fn broker_applies_redirect_modes_and_cors_redirect_checks() {
    let page = page_handler(&[("Content-Type", "text/html")]);
    let port_cell = Arc::new(Mutex::new(0u16));
    let port_for_handler = port_cell.clone();
    let server = spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            if let Some(page) = page(request) {
                return page;
            }
            let port = *port_for_handler.lock().unwrap();
            match request.path() {
                "/hop" => response(302, &[("Location", "/final")], ""),
                "/final" => response(200, &[("Content-Type", "text/plain")], "landed"),
                "/cross-hop" => {
                    let location = format!("http://localhost:{port}/no-acao");
                    response(302, &[("Location", location.as_str())], "")
                }
                "/no-acao" => response(200, &[], "secret"),
                _ => response(404, &[], ""),
            }
        }),
    );
    *port_cell.lock().unwrap() = server.port;
    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open(&format!("{base}/page"));

    let followed = run_one(&mut browser, request(1, "GET", &format!("{base}/hop")));
    match &followed {
        RendererFetchOutcome::Response {
            url,
            redirected,
            body,
            ..
        } => {
            assert!(url.ends_with("/final"), "{url}");
            assert!(*redirected);
            assert_eq!(body.as_deref(), Some(b"landed".as_slice()));
        }
        other => panic!("{other:?}"),
    }

    let mut error_mode = request(2, "GET", &format!("{base}/hop"));
    error_mode.redirect = IpcFetchRedirect::Error;
    expect_error(&run_one(&mut browser, error_mode));

    let mut manual = request(3, "GET", &format!("{base}/hop"));
    manual.redirect = IpcFetchRedirect::Manual;
    match run_one(&mut browser, manual) {
        RendererFetchOutcome::Response {
            response_type,
            status,
            url,
            headers,
            body,
            ..
        } => {
            assert_eq!(response_type, IpcFetchResponseType::OpaqueRedirect);
            assert_eq!(status, 0);
            assert!(url.is_empty() && headers.is_empty() && body.is_none());
        }
        other => panic!("{other:?}"),
    }

    // A same-origin request redirected cross-origin is CORS-checked with a
    // tainted origin; without ACAO the Broker rejects it.
    let message = expect_error(&run_one(
        &mut browser,
        request(4, "GET", &format!("{base}/cross-hop")),
    ));
    assert!(
        message.contains("CORS") || message.contains("blocked"),
        "{message}"
    );
}

// ── Broker-level: COEP / CORP / credentialless / SRI ────────────────────────

#[test]
fn broker_enforces_corp_under_committed_require_corp_coep() {
    let page = page_handler(&[
        ("Content-Type", "text/html"),
        ("Cross-Origin-Embedder-Policy", "require-corp"),
    ]);
    let server = spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            if let Some(page) = page(request) {
                return page;
            }
            match request.path() {
                "/no-corp" => response(200, &[], "opaque"),
                "/corp" => response(
                    200,
                    &[("Cross-Origin-Resource-Policy", "cross-origin")],
                    "opaque",
                ),
                _ => response(404, &[], ""),
            }
        }),
    );
    let mut browser = open(&format!("http://127.0.0.1:{}/page", server.port));
    assert_eq!(
        browser.document_policy_container().embedder_policy.policy,
        browser_engine::cross_origin_resource_policy::CrossOriginEmbedderPolicy::RequireCorp
    );
    let cross = format!("http://localhost:{}", server.port);

    let mut blocked = request(1, "GET", &format!("{cross}/no-corp"));
    blocked.mode = IpcFetchMode::NoCors;
    let message = expect_error(&run_one(&mut browser, blocked));
    assert!(message.contains("CORP/COEP"), "{message}");

    let mut allowed = request(2, "GET", &format!("{cross}/corp"));
    allowed.mode = IpcFetchMode::NoCors;
    match run_one(&mut browser, allowed) {
        RendererFetchOutcome::Response {
            response_type,
            status,
            body,
            headers,
            url,
            ..
        } => {
            assert_eq!(response_type, IpcFetchResponseType::Opaque);
            assert_eq!(status, 0);
            assert!(
                body.is_none() && headers.is_empty() && url.is_empty(),
                "opaque bytes never reach the Renderer"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn broker_strips_credentials_for_cross_origin_no_cors_under_coep_credentialless() {
    // A second port on the same host is cross-origin but same-site, so the
    // page's Lax session cookie would normally accompany a credentialed
    // no-cors request to it.
    let target = spawn_server(false, Arc::new(|_: &Recorded| response(200, &[], "p")));
    let pages = spawn_server(
        false,
        Arc::new(|request: &Recorded| match request.path() {
            "/credentialless" => response(
                200,
                &[
                    ("Content-Type", "text/html"),
                    ("Cross-Origin-Embedder-Policy", "credentialless"),
                    ("Set-Cookie", "sid=abc; Path=/"),
                ],
                "<p>coep</p>",
            ),
            _ => response(
                200,
                &[
                    ("Content-Type", "text/html"),
                    ("Set-Cookie", "sid=abc; Path=/"),
                ],
                "<p>plain</p>",
            ),
        }),
    );
    let pixel_url = format!("http://127.0.0.1:{}/pixel", target.port);
    let no_cors_include = |fetch_id| {
        let mut request = request(fetch_id, "GET", &pixel_url);
        request.mode = IpcFetchMode::NoCors;
        request.credentials = IpcFetchCredentials::Include;
        request
    };

    // Control: without COEP the credentialed no-cors request carries the cookie.
    let mut plain = open(&format!("http://127.0.0.1:{}/plain", pages.port));
    let outcome = run_one(&mut plain, no_cors_include(1));
    assert!(
        matches!(
            outcome,
            RendererFetchOutcome::Response {
                response_type: IpcFetchResponseType::Opaque,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(
        target.requests_to("/pixel")[0].header("cookie"),
        Some("sid=abc")
    );

    // Enforced credentialless: the Broker omits cross-origin no-cors cookies.
    let mut coep = open(&format!("http://127.0.0.1:{}/credentialless", pages.port));
    let outcome = run_one(&mut coep, no_cors_include(1));
    assert!(
        matches!(
            outcome,
            RendererFetchOutcome::Response {
                response_type: IpcFetchResponseType::Opaque,
                ..
            }
        ),
        "{outcome:?}"
    );
    let wire = target.requests_to("/pixel");
    assert_eq!(wire.len(), 2);
    assert_eq!(
        wire[1].header("cookie"),
        None,
        "credentialless omits cross-origin no-cors cookies"
    );
}

#[test]
fn broker_verifies_subresource_integrity_before_releasing_bytes() {
    let page = page_handler(&[("Content-Type", "text/html")]);
    let server = spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            page(request)
                .unwrap_or_else(|| response(200, &[("Content-Type", "text/plain")], "hello"))
        }),
    );
    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open(&format!("{base}/page"));
    // sha256("hello")
    let good = "sha256-LPJNul+wow4m6DsqxbninhsWHlwfp0JecwQzYpOLmCQ=";
    let mut matching = request(1, "GET", &format!("{base}/sri"));
    matching.integrity = good.into();
    let (status, _, body, _) = expect_response(&run_one(&mut browser, matching));
    assert_eq!((status, body.as_str()), (200, "hello"));

    let mut mismatching = request(2, "GET", &format!("{base}/sri"));
    mismatching.integrity = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into();
    let message = expect_error(&run_one(&mut browser, mismatching));
    assert!(message.contains("Integrity"), "{message}");

    // SRI on a cross-origin no-cors request is refused before any network I/O.
    let mut oracle = request(
        3,
        "GET",
        &format!("http://localhost:{}/oracle", server.port),
    );
    oracle.mode = IpcFetchMode::NoCors;
    oracle.integrity = good.into();
    expect_error(&run_one(&mut browser, oracle));
    assert!(server.requests_to("/oracle").is_empty());
}

// ── Broker-level: HSTS ──────────────────────────────────────────────────────

#[test]
fn broker_upgrades_http_fetches_to_https_for_known_hsts_hosts() {
    let tls = spawn_server(
        true,
        Arc::new(|request: &Recorded| match request.path() {
            "/page" => response(
                200,
                &[
                    ("Content-Type", "text/html"),
                    ("Strict-Transport-Security", "max-age=600"),
                ],
                "<p>secure</p>",
            ),
            _ => response(200, &[("Content-Type", "text/plain")], "over-tls"),
        }),
    );
    let mut browser = open(&format!("https://localhost:{}/page", tls.port));
    // The authored URL is http://; HSTS learned from the committed response
    // must upgrade it in the Broker before mixed-content checks or dispatch.
    let (status, _, body, _) = expect_response(&run_one(
        &mut browser,
        request(1, "GET", &format!("http://localhost:{}/api", tls.port)),
    ));
    assert_eq!((status, body.as_str()), (200, "over-tls"));
    assert_eq!(tls.requests_to("/api").len(), 1);
}

// ── Broker-level: C3 admission and protocol hygiene ─────────────────────────

#[test]
fn broker_c3_capacity_rejection_becomes_a_renderer_fetch_rejection() {
    let page = page_handler(&[("Content-Type", "text/html")]);
    let server = spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            if let Some(page) = page(request) {
                return page;
            }
            thread::sleep(Duration::from_millis(400));
            response(200, &[], "slow")
        }),
    );
    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open(&format!("{base}/page"));
    // Fill the committed document's page FetchRegistry budget.
    let mut occupants = Vec::new();
    for index in 0..browser_engine::net::fetch::MAX_IN_FLIGHT_FETCHES {
        occupants.push(
            browser
                .document_mut()
                .runtime
                .start_fetch(vec![JsValue::Str(format!("{base}/occupant{index}"))]),
        );
    }
    let mut host = host_for(&browser);
    host.admit(
        Box::new(request(1, "GET", &format!("{base}/renderer"))),
        browser.renderer_generation(),
    )
    .unwrap();
    browser.pump_renderer_fetches(&mut host);
    let result = host.take_ready().expect("capacity rejection is immediate");
    let message = expect_error(&result.outcome);
    assert!(message.contains("too many requests"), "{message}");
    assert!(server.requests_to("/renderer").is_empty());
    drop(occupants);
}

#[test]
fn renderer_fetch_host_fails_closed_on_protocol_violations() {
    let mut host = RendererFetchHost::new();
    host.begin_document(3, 7);

    // Wrong document epoch.
    let mut stale = request(1, "GET", "http://127.0.0.1:1/x");
    stale.document_epoch = 2;
    assert!(matches!(
        host.admit(Box::new(stale), 7),
        Err(IpcError::UnauthorizedMessage(_))
    ));

    // Ids must be strictly increasing within a document.
    let mut first = request(5, "GET", "http://127.0.0.1:1/x");
    first.document_epoch = 3;
    host.admit(Box::new(first.clone()), 7).unwrap();
    assert!(
        host.admit(Box::new(first.clone()), 7).is_err(),
        "duplicate id"
    );
    first.fetch_id = 4;
    assert!(
        host.admit(Box::new(first.clone()), 7).is_err(),
        "reused lower id"
    );

    // The outstanding bound mirrors the Renderer's own bound.
    for id in 6..(5 + browser_engine::net::fetch::MAX_IN_FLIGHT_FETCHES as u64) {
        first.fetch_id = id;
        host.admit(Box::new(first.clone()), 7).unwrap();
    }
    assert_eq!(
        host.outstanding(),
        browser_engine::net::fetch::MAX_IN_FLIGHT_FETCHES
    );
    first.fetch_id = 1000;
    assert!(
        host.admit(Box::new(first.clone()), 7).is_err(),
        "flood beyond the C3 bound"
    );

    // Aborts for another epoch are violations; unknown ids are ignored.
    assert!(host.abort(2, 5).is_err());
    host.abort(3, 999).unwrap();
    host.abort(3, 5).unwrap();
    assert_eq!(
        host.outstanding(),
        browser_engine::net::fetch::MAX_IN_FLIGHT_FETCHES - 1
    );

    // A request bound to a superseded Broker document is rejected, not run.
    let mut generation = RendererFetchHost::new();
    generation.begin_document(1, 1);
    generation
        .admit(Box::new(request(1, "GET", "http://127.0.0.1:1/x")), 2)
        .unwrap();
    assert_eq!(generation.admitted_count(), 0);
    let rejected = generation.take_ready().unwrap();
    assert!(expect_error(&rejected.outcome).contains("committed document changed"));

    // A new Renderer document drops everything, including ready answers.
    host.reject(6, "TypeError: x".into());
    host.begin_document(4, 7);
    assert_eq!(host.outstanding(), 0);
    assert!(host.take_ready().is_none());
}

#[test]
fn broker_never_runs_old_document_requests_after_navigation() {
    let page = page_handler(&[("Content-Type", "text/html")]);
    let server = spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            if request.path() == "/next" {
                return response(200, &[("Content-Type", "text/html")], "<p>next</p>");
            }
            page(request).unwrap_or_else(|| response(200, &[], "x"))
        }),
    );
    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open(&format!("{base}/page"));
    let mut host = host_for(&browser);
    host.admit(
        Box::new(request(1, "GET", &format!("{base}/old-doc"))),
        browser.renderer_generation(),
    )
    .unwrap();
    browser
        .navigate(&Url::parse(&format!("{base}/next")).unwrap())
        .expect("navigation commits");
    browser.pump_renderer_fetches(&mut host);
    let result = host.take_ready().unwrap();
    assert!(expect_error(&result.outcome).contains("committed document changed"));
    assert!(
        server.requests_to("/old-doc").is_empty(),
        "no request runs under the new document"
    );
}

// ── Review fixes: redirect secrets and no-cors redirect modes ───────────────

/// A credentialed no-CORS fetch whose cross-origin target redirects to
/// another origin with a secret in the Location query.
fn secret_redirect_server() -> Server {
    let page = page_handler(&[("Content-Type", "text/html")]);
    spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            if let Some(page) = page(request) {
                return page;
            }
            match request.path() {
                "/sso" => response(
                    302,
                    &[("Location", "http://idp.invalid/cb?code=SECRET123#frag")],
                    "",
                ),
                "/sso-deep" => response(302, &[("Location", "/step?token=HOPSECRET")], ""),
                "/step" => response(
                    302,
                    &[("Location", "https://idp.invalid/cb?code=SECRET456")],
                    "",
                ),
                _ => response(404, &[], ""),
            }
        }),
    )
}

fn assert_no_redirect_secret(message: &str) {
    for leaked in ["SECRET", "idp.invalid", "/cb", "code=", "token=", "/step"] {
        assert!(
            !message.contains(leaked),
            "rejection leaked {leaked:?} from a cross-origin redirect: {message}"
        );
    }
}

#[test]
fn broker_rejections_never_carry_a_cross_origin_redirect_location() {
    let server = secret_redirect_server();
    let cross = format!("http://localhost:{}", server.port);
    let mut browser = open(&format!("http://127.0.0.1:{}/page", server.port));
    let mut id = 0;
    for path in ["/sso", "/sso-deep"] {
        for mode in [IpcFetchMode::NoCors, IpcFetchMode::Cors] {
            for redirect in [IpcFetchRedirect::Follow, IpcFetchRedirect::Error] {
                if mode == IpcFetchMode::NoCors && redirect != IpcFetchRedirect::Follow {
                    continue;
                }
                id += 1;
                let mut fetch = request(id, "GET", &format!("{cross}{path}"));
                fetch.mode = mode;
                fetch.redirect = redirect;
                fetch.credentials = IpcFetchCredentials::Include;
                let message = expect_error(&run_one(&mut browser, fetch));
                assert_no_redirect_secret(&message);
            }
        }
    }
    // The original repro: no-cors, credentialed, cross-origin Location.
    let mut repro = request(id + 1, "GET", &format!("{cross}/sso"));
    repro.mode = IpcFetchMode::NoCors;
    repro.credentials = IpcFetchCredentials::Include;
    let message = expect_error(&run_one(&mut browser, repro));
    assert!(
        message.starts_with("TypeError: Failed to fetch"),
        "{message}"
    );
    assert_no_redirect_secret(&message);
}

#[test]
fn in_process_fetch_rejection_never_carries_a_cross_origin_redirect_location() {
    let port_cell = Arc::new(Mutex::new(0u16));
    let port_for_handler = port_cell.clone();
    let server = spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            let port = *port_for_handler.lock().unwrap();
            if request.path() == "/page" {
                let html = format!(
                    "<p id='o'>pending</p><script>\
                     fetch('http://localhost:{port}/sso', {{mode: 'no-cors', credentials: 'include'}})\
                     .then(function () {{ document.getElementById('o').textContent = 'resolved'; }},\
                     function (e) {{ document.getElementById('o').textContent = 'ERR:' + e; }});\
                     </script>"
                );
                return response(200, &[("Content-Type", "text/html")], &html);
            }
            response(
                302,
                &[("Location", "http://idp.invalid/cb?code=SECRET123")],
                "",
            )
        }),
    );
    *port_cell.lock().unwrap() = server.port;
    let mut browser = Browser::open(
        Box::new(loader()),
        &Url::parse(&format!("http://127.0.0.1:{}/page", server.port)).unwrap(),
    )
    .expect("in-process page commits");
    browser.settle_network(200);
    let html = browser_engine::script::dom_api::outer_html(&browser.document().dom);
    let start = html.find("ERR:").expect("the in-process fetch rejects");
    let shown = &html[start
        ..html[start..]
            .find('<')
            .map_or(html.len(), |end| start + end)];
    assert!(shown.contains("TypeError: Failed to fetch"), "{shown}");
    assert_no_redirect_secret(shown);
}

/// Cross-origin endpoints: one redirects, one does not. Without the
/// no-CORS redirect-mode rule, `manual`/`error` tell them apart.
fn redirect_oracle_server(page_headers: &'static [(&'static str, &'static str)]) -> Server {
    let page = page_handler(page_headers);
    spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            if let Some(page) = page(request) {
                return page;
            }
            match request.path() {
                "/redir" => response(302, &[("Location", "/landing")], ""),
                _ => response(200, &[], "plain"),
            }
        }),
    )
}

#[test]
fn broker_rejects_no_cors_manual_and_error_redirect_modes_before_network() {
    let server = redirect_oracle_server(&[("Content-Type", "text/html")]);
    let cross = format!("http://localhost:{}", server.port);
    let mut browser = open(&format!("http://127.0.0.1:{}/page", server.port));
    let mut id = 0;
    for redirect in [IpcFetchRedirect::Manual, IpcFetchRedirect::Error] {
        let mut messages = Vec::new();
        for path in ["/redir", "/plain"] {
            id += 1;
            let mut fetch = request(id, "GET", &format!("{cross}{path}"));
            fetch.mode = IpcFetchMode::NoCors;
            fetch.credentials = IpcFetchCredentials::Include;
            fetch.redirect = redirect;
            let message = expect_error(&run_one(&mut browser, fetch));
            assert!(
                message.contains("no-cors requests require redirect mode \"follow\""),
                "{redirect:?} {path}: {message}"
            );
            messages.push(message);
        }
        assert_eq!(
            messages[0], messages[1],
            "{redirect:?}: a redirecting and a non-redirecting URL must look the same"
        );
    }
    assert!(
        server.requests_to("/redir").is_empty(),
        "no request reaches the network"
    );
    assert!(
        server.requests_to("/plain").is_empty(),
        "no request reaches the network"
    );

    // follow is still allowed and stays opaque.
    let mut follow = request(id + 1, "GET", &format!("{cross}/plain"));
    follow.mode = IpcFetchMode::NoCors;
    let (status, response_type, body, headers) = expect_response(&run_one(&mut browser, follow));
    assert_eq!(response_type, IpcFetchResponseType::Opaque);
    assert_eq!(status, 0);
    assert!(body.is_empty() && headers.is_empty());
}

#[test]
fn no_cors_manual_redirect_cannot_skip_corp_under_require_corp() {
    let server = redirect_oracle_server(&[
        ("Content-Type", "text/html"),
        ("Cross-Origin-Embedder-Policy", "require-corp"),
    ]);
    let cross = format!("http://localhost:{}", server.port);
    let mut browser = open(&format!("http://127.0.0.1:{}/page", server.port));
    let mut id = 0;
    for redirect in [IpcFetchRedirect::Manual, IpcFetchRedirect::Error] {
        id += 1;
        let mut fetch = request(id, "GET", &format!("{cross}/redir"));
        fetch.mode = IpcFetchMode::NoCors;
        fetch.redirect = redirect;
        let outcome = run_one(&mut browser, fetch);
        let message = expect_error(&outcome);
        assert!(
            message.contains("no-cors requests require redirect mode \"follow\""),
            "{redirect:?}: a no-CORP redirect must not settle as opaqueredirect: {message}"
        );
    }
    assert!(server.requests_to("/redir").is_empty());
    // With follow, the CORP/COEP gate still blocks the no-CORP response.
    let mut follow = request(id + 1, "GET", &format!("{cross}/plain"));
    follow.mode = IpcFetchMode::NoCors;
    let message = expect_error(&run_one(&mut browser, follow));
    assert!(message.contains("CORP/COEP"), "{message}");
}

#[test]
fn in_process_no_cors_rejects_manual_and_error_redirect_modes() {
    let port_cell = Arc::new(Mutex::new(0u16));
    let port_for_handler = port_cell.clone();
    let server = spawn_server(
        false,
        Arc::new(move |request: &Recorded| {
            let port = *port_for_handler.lock().unwrap();
            if request.path() == "/page" {
                let html = format!(
                    "<p id='m'>pending</p><p id='e'>pending</p><script>\
                     function probe(id, mode) {{\
                       fetch('http://localhost:{port}/redir', {{mode: 'no-cors', credentials: 'include', redirect: mode}})\
                       .then(function (r) {{ document.getElementById(id).textContent = 'resolved:' + r.type; }},\
                       function (e) {{ document.getElementById(id).textContent = 'rejected:' + e; }});\
                     }}\
                     probe('m', 'manual'); probe('e', 'error');\
                     </script>"
                );
                return response(200, &[("Content-Type", "text/html")], &html);
            }
            response(302, &[("Location", "/landing")], "")
        }),
    );
    *port_cell.lock().unwrap() = server.port;
    let mut browser = Browser::open(
        Box::new(loader()),
        &Url::parse(&format!("http://127.0.0.1:{}/page", server.port)).unwrap(),
    )
    .expect("in-process page commits");
    browser.settle_network(200);
    let html = browser_engine::script::dom_api::outer_html(&browser.document().dom);
    assert_eq!(
        html.matches("rejected:TypeError: Failed to fetch: network error: no-cors requests require redirect mode \"follow\"")
            .count(),
        2,
        "{html}"
    );
    assert!(!html.contains(">resolved:"), "{html}");
    assert!(server.requests_to("/redir").is_empty());
}

// ── End-to-end through the sandboxed renderer_worker ────────────────────────

const PAGE_STYLE: &str = "<style>body{margin:0;background:#ffffff}#s{width:64px;height:64px;background:rgb(255,255,255)}#s.ok{background:rgb(0,200,0)}#s.bad{background:rgb(200,0,0)}#s.busy{background:rgb(0,0,200)}</style>";

fn worker_bin() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_renderer_worker"))
}

fn context(browser: &Browser, tab_id: u64) -> (TabSecurityContext, BrokerResourceMediator) {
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
    )
    .with_document_generation(browser.renderer_generation());
    let mediator = BrokerResourceMediator::new(browser.loader_arc())
        .with_reporting(browser.reporting_coordinator_handle());
    (ctx, mediator)
}

fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> (u8, u8, u8) {
    let index = ((y * width + x) * 4) as usize;
    (rgba[index], rgba[index + 1], rgba[index + 2])
}

const W: u32 = 160;
const H: u32 = 120;

/// Render the committed page in the confined Worker, then keep running the
/// Broker side and delivering answers until the probe square shows `want`.
fn drive_until(
    pool: &mut TabRendererPool,
    browser: &mut Browser,
    tab_id: u64,
    want: (u8, u8, u8),
    deadline: Duration,
) -> (u8, u8, u8) {
    let (ctx, mediator) = context(browser, tab_id);
    let html = browser.renderer_source_html().unwrap().to_string();
    let initial = pool
        .render_tab(tab_id, &ctx, Some(&mediator), &html, "", W, H, true)
        .expect("confined Worker renders the page");
    let mut last = pixel(&initial.rgba_pixels, W, 10, 10);
    let start = Instant::now();
    while last != want && start.elapsed() < deadline {
        if let Some(host) = pool.renderer_fetch_host_mut(tab_id) {
            browser.settle_renderer_fetches(host, 4);
        }
        while pool.has_renderer_fetch_results(tab_id) {
            let rendered = pool
                .deliver_renderer_fetch_result(tab_id, &ctx, Some(&mediator), W, H, true)
                .expect("fetch answer is delivered")
                .expect("a waiting answer renders a frame");
            last = pixel(&rendered.rgba_pixels, W, 10, 10);
        }
        thread::sleep(Duration::from_millis(5));
    }
    last
}

fn e2e_server(tls: bool) -> Server {
    spawn_server(
        tls,
        Arc::new(|request: &Recorded| {
            match request.path() {
            "/json-page" => response(
                200,
                &[("Content-Type", "text/html")],
                &format!(
                    "<html><head>{PAGE_STYLE}</head><body><div id='s'></div><script>
                    var s = document.getElementById('s');
                    fetch('/api/data', {{ method: 'POST', body: 'ping', headers: {{ 'X-Probe': 'renderer' }} }})
                      .then(function (r) {{
                        if (r.status !== 200 || r.headers.get('x-answer') !== '42' || r.type !== 'basic') {{ throw new Error('bad'); }}
                        return r.json();
                      }})
                      .then(function (j) {{ s.className = (j.echo === 'ping') ? 'ok' : 'bad'; }})
                      .catch(function () {{ s.className = 'bad'; }});
                    </script></body></html>"
                ),
            ),
            "/api/data" => response(
                200,
                &[("Content-Type", "application/json"), ("X-Answer", "42")],
                &format!("{{\"echo\":\"{}\"}}", String::from_utf8_lossy(&request.body)),
            ),
            "/cors-deny-page" => response(
                200,
                &[("Content-Type", "text/html")],
                &format!(
                    "<html><head>{PAGE_STYLE}</head><body><div id='s'></div><script>
                    var s = document.getElementById('s');
                    fetch(location.href.replace('127.0.0.1', 'localhost').replace('/cors-deny-page', '/api/data'))
                      .then(function () {{ s.className = 'bad'; }}, function (e) {{ s.className = 'ok'; }});
                    </script></body></html>"
                ),
            ),
            "/capacity-page" => response(
                200,
                &[("Content-Type", "text/html")],
                &format!(
                    "<html><head>{PAGE_STYLE}</head><body><div id='s'></div><script>
                    var s = document.getElementById('s');
                    for (var i = 0; i < 6; i++) {{ fetch('/slow?i=' + i); }}
                    fetch('/slow?i=6').then(function () {{ s.className = 'bad'; }}, function (e) {{
                      s.className = (String(e).indexOf('too many requests') >= 0) ? 'ok' : 'bad';
                    }});
                    </script></body></html>"
                ),
            ),
            "/abort-page" => response(
                200,
                &[("Content-Type", "text/html")],
                &format!(
                    "<html><head>{PAGE_STYLE}</head><body><div id='s'></div><script>
                    var s = document.getElementById('s');
                    var c = new AbortController();
                    fetch('/slow?abort=1', {{ signal: c.signal }}).then(function () {{ s.className = 'bad'; }}, function (e) {{
                      s.className = (String(e).indexOf('AbortError') >= 0) ? 'ok' : 'bad';
                    }});
                    c.abort();
                    </script></body></html>"
                ),
            ),
            "/stale-page" => response(
                200,
                &[("Content-Type", "text/html")],
                &format!(
                    "<html><head>{PAGE_STYLE}</head><body><div id='s' class='busy'></div><script>
                    var s = document.getElementById('s');
                    fetch('/slow?stale=1').then(function () {{ s.className = 'bad'; }}, function () {{ s.className = 'bad'; }});
                    </script></body></html>"
                ),
            ),
            "/slow" => {
                thread::sleep(Duration::from_millis(300));
                response(200, &[("Content-Type", "text/plain")], "slow")
            }
            _ => response(404, &[], ""),
        }
        }),
    )
}

const GREEN: (u8, u8, u8) = (0, 200, 0);

#[test]
fn e2e_confined_renderer_fetch_settles_json_over_loopback_http() {
    let server = e2e_server(false);
    let mut browser = open(&format!("http://127.0.0.1:{}/json-page", server.port));
    let mut pool = TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(10));
    let color = drive_until(&mut pool, &mut browser, 41, GREEN, Duration::from_secs(20));
    assert_eq!(
        color, GREEN,
        "fetch().then(json) must settle in the confined Worker"
    );
    assert!(pool.confinement(41).is_some_and(|report| report.confined));
    let wire = server.requests_to("/api/data");
    assert_eq!(wire.len(), 1);
    assert_eq!(wire[0].method, "POST");
    assert_eq!(wire[0].body, b"ping");
    assert_eq!(wire[0].header("x-probe"), Some("renderer"));
}

#[test]
fn e2e_confined_renderer_fetch_settles_over_loopback_tls() {
    let server = e2e_server(true);
    let mut browser = open(&format!("https://localhost:{}/json-page", server.port));
    let mut pool = TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(10));
    let color = drive_until(&mut pool, &mut browser, 42, GREEN, Duration::from_secs(20));
    assert_eq!(
        color, GREEN,
        "fetch() over verified TLS must settle in the confined Worker"
    );
    assert_eq!(server.requests_to("/api/data").len(), 1);
}

#[test]
fn e2e_cors_denial_rejects_the_renderer_promise() {
    let server = e2e_server(false);
    let mut browser = open(&format!("http://127.0.0.1:{}/cors-deny-page", server.port));
    let mut pool = TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(10));
    let color = drive_until(&mut pool, &mut browser, 43, GREEN, Duration::from_secs(20));
    assert_eq!(
        color, GREEN,
        "a CORS-denied response must reject fetch() in the Worker"
    );
}

#[test]
fn e2e_capacity_rejection_and_abort_reach_script() {
    let server = e2e_server(false);
    let mut browser = open(&format!("http://127.0.0.1:{}/capacity-page", server.port));
    let mut pool = TabRendererPool::new(worker_bin(), 2).with_timeout(Duration::from_secs(10));
    let color = drive_until(&mut pool, &mut browser, 44, GREEN, Duration::from_secs(20));
    assert_eq!(
        color, GREEN,
        "the seventh concurrent fetch() must reject with TooManyRequests"
    );

    let mut aborting = open(&format!("http://127.0.0.1:{}/abort-page", server.port));
    let color = drive_until(&mut pool, &mut aborting, 45, GREEN, Duration::from_secs(20));
    assert_eq!(
        color, GREEN,
        "AbortController.abort() must reject fetch() with AbortError"
    );
    let host = pool.renderer_fetch_host(45).unwrap();
    assert_eq!(
        host.outstanding(),
        0,
        "the Broker dropped the aborted request"
    );
}

#[test]
fn e2e_new_document_never_receives_a_stale_fetch_answer() {
    let server = e2e_server(false);
    let mut browser = open(&format!("http://127.0.0.1:{}/stale-page", server.port));
    let mut pool = TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(10));
    let (ctx, mediator) = context(&browser, 46);
    let html = browser.renderer_source_html().unwrap().to_string();
    pool.render_tab(46, &ctx, Some(&mediator), &html, "", W, H, true)
        .unwrap();
    // Start the slow request in the Broker session.
    {
        let host = pool.renderer_fetch_host_mut(46).unwrap();
        browser.pump_renderer_fetches(host);
        assert_eq!(host.live_count(), 1);
    }
    // The same tab renders a new document before the answer arrives.
    let replaced = pool
        .render_tab(46, &ctx, Some(&mediator), &html, "", W, H, true)
        .unwrap();
    assert_eq!(pixel(&replaced.rgba_pixels, W, 10, 10), (0, 0, 200));
    let host = pool.renderer_fetch_host_mut(46).unwrap();
    assert_eq!(host.document_epoch(), 2);
    // The new document issued its own request; let both settle.
    thread::sleep(Duration::from_millis(400));
    browser.settle_renderer_fetches(host, 50);
    let ready: Vec<_> = std::iter::from_fn(|| host.take_ready()).collect();
    assert!(
        ready.iter().all(|result| result.document_epoch == 2),
        "only the new document's answers remain"
    );
    assert!(ready.iter().all(|result| result.fetch_id == 1));
}

// ── Adversarial Worker (CAT-11 style) ───────────────────────────────────────

fn probe_bin() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_BIN_EXE_m3_adversarial_probe"))
}

fn probe_context(tab_id: u64) -> TabSecurityContext {
    let clock = std::rc::Rc::new(browser_engine::eventloop::RealClock::new());
    TabSecurityContext::from_document_url(
        tab_id,
        Url::parse("https://fetch-probe.example/").unwrap(),
        None,
        std::rc::Rc::new(std::cell::RefCell::new(
            browser_engine::cookie::CookieJar::with_clock(clock),
        )),
        std::rc::Rc::new(std::cell::RefCell::new(
            browser_engine::hsts::HstsCache::new(),
        )),
    )
}

fn assert_probe_rejected(probe: &str) {
    let context = probe_context(131);
    let mut pool = TabRendererPool::new(probe_bin(), 1);
    let error = pool
        .render_tab(context.tab_id, &context, None, probe, "", 64, 64, true)
        .expect_err("a forged fetch message must fail the Worker closed");
    println!("CAT-11 {probe} rejected => {error}");
    assert!(matches!(
        pool.state(context.tab_id),
        Some(browser_engine::broker::RendererLifecycleState::Crashed { .. })
    ));
    assert!(pool.worker_pid(context.tab_id).is_none());
}

#[test]
fn hostile_worker_fetch_messages_for_another_tab_or_epoch_fail_closed() {
    assert_probe_rejected("PROBE_FETCH_WRONG_TAB");
    assert_probe_rejected("PROBE_FETCH_WRONG_EPOCH");
}

#[test]
fn hostile_worker_cannot_reuse_ids_or_exceed_the_fetch_bound() {
    assert_probe_rejected("PROBE_FETCH_DUPLICATE");
    assert_probe_rejected("PROBE_FETCH_FLOOD");
}

#[test]
fn hostile_worker_cannot_turn_a_fetch_answer_into_a_privileged_action() {
    let context = probe_context(132);
    let mut pool = TabRendererPool::new(probe_bin(), 1);
    pool.render_tab(
        context.tab_id,
        &context,
        None,
        "PROBE_FETCH_PRIVILEGED_ON_DELIVERY",
        "",
        64,
        64,
        true,
    )
    .expect("a well-formed fetch request is admitted");
    {
        let host = pool.renderer_fetch_host_mut(context.tab_id).unwrap();
        assert_eq!(host.admitted_count(), 1);
        let admitted = host.take_admitted();
        host.reject(admitted[0].fetch_id, "TypeError: probe".into());
    }
    let error = pool
        .deliver_renderer_fetch_result(context.tab_id, &context, None, 64, 64, true)
        .expect_err("a navigation forged in reply to a fetch answer must be rejected");
    println!("CAT-11 navigation on fetch delivery rejected => {error}");
    assert!(pool.worker_pid(context.tab_id).is_none());
}

#[test]
fn valid_probe_fetch_is_admitted_and_cleared_by_the_next_document() {
    let context = probe_context(133);
    let mut pool = TabRendererPool::new(probe_bin(), 1);
    pool.render_tab(
        context.tab_id,
        &context,
        None,
        "PROBE_FETCH_VALID",
        "",
        64,
        64,
        true,
    )
    .expect("well-formed fetch request is admitted");
    assert_eq!(
        pool.renderer_fetch_host(context.tab_id)
            .unwrap()
            .admitted_count(),
        1
    );
    pool.render_tab(
        context.tab_id,
        &context,
        None,
        "PROBE_FETCH_VALID",
        "",
        64,
        64,
        true,
    )
    .expect("the next document starts a new epoch");
    let host = pool.renderer_fetch_host(context.tab_id).unwrap();
    assert_eq!(host.document_epoch(), 2);
    assert_eq!(
        host.admitted_count(),
        1,
        "only the new document's request remains"
    );
}
