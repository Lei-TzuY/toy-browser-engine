//! M4-R2.2 regression tests for Issue #323:
//! 1. Strict `Content-Length` framing & truncation (exact 8,134-byte repro,
//!    malformed/overflowing/conflicting headers, `Transfer-Encoding: chunked` precedence).
//! 2. Streaming response body cap (`fetch()` 2 MiB cap enforced while reading,
//!    including redirects, while non-fetch `http::get` preserves >2 MiB limit),
//!    plus a wire-byte limit so chunk extensions cannot stream past the body cap.
//! 3. F3: Aborting 1 of 6 in-flight fetches releases the slot cleanly so a 7th
//!    fetch succeeds while late completions for aborted slots are dropped (C3 invariant).
//! 4. Legacy redirect loader error message redacts redirect target URL/query.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use browser_engine::broker::{BrokerResourceMediator, TabRendererPool, TabSecurityContext};
use browser_engine::broker_fetch::{RendererFetchHost, RendererFetchOutcome};
use browser_engine::ipc::{
    IpcFetchCredentials, IpcFetchMode, IpcFetchRedirect, IpcFetchRequest, IpcFetchResponseType,
    RendererInputEvent, MAX_IPC_FETCH_RESPONSE_BODY_BYTES,
};
use browser_engine::net::http::{get, send, send_once};
use browser_engine::net::{DefaultLoader, FetchError, FetchRequest, HttpConfig, Origin, Url};
use browser_engine::Browser;

type Handler = Arc<dyn Fn(&str, &mut TcpStream) + Send + Sync>;

struct LoopbackServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl LoopbackServer {
    fn spawn(handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("set nonblocking");
        let port = listener.local_addr().expect("local addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();

        let handle = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let handler = handler.clone();
                        conns.push(thread::spawn(move || {
                            if let Some(path) = read_request_path(&mut stream) {
                                handler(&path, &mut stream);
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            for conn in conns {
                let _ = conn.join();
            }
        });

        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_request_path(stream: &mut TcpStream) -> Option<String> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(split) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..split]);
            let line = head.lines().next()?;
            return line.split_whitespace().nth(1).map(str::to_string);
        }
        if data.len() > 64 * 1024 {
            return None;
        }
    }
}

/// Write bytes best-effort: clients that enforce streaming size caps or strict
/// `Content-Length` close the socket early by design.
fn write_best_effort(stream: &mut TcpStream, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let take = bytes.len().min(16 * 1024);
        match stream.write(&bytes[..take]) {
            Ok(0) | Err(_) => return,
            Ok(n) => bytes = &bytes[n..],
        }
    }
    let _ = stream.flush();
}

fn send_http(stream: &mut TcpStream, status: &str, headers: &[(&str, &str)], body: &[u8]) {
    let mut out = format!("HTTP/1.1 {status}\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    write_best_effort(stream, out.as_bytes());
    write_best_effort(stream, body);
}

fn open_sandboxed(url: &str) -> Browser {
    let config = HttpConfig {
        timeout: Duration::from_secs(10),
        ..HttpConfig::default()
    };
    let loader = DefaultLoader::new().with_http_config(config);
    Browser::open_sandboxed(Box::new(loader), &Url::parse(url).expect("valid URL"))
        .expect("sandboxed browser commits loopback page")
}

fn ipc_request(fetch_id: u64, url: &str) -> IpcFetchRequest {
    IpcFetchRequest {
        tab_id: 1,
        document_epoch: 1,
        fetch_id,
        method: "GET".into(),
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

fn run_one(browser: &mut Browser, req: IpcFetchRequest) -> RendererFetchOutcome {
    let mut host = host_for(browser);
    host.admit(Box::new(req), browser.renderer_generation())
        .expect("request admitted");
    browser.settle_renderer_fetches(&mut host, 200);
    assert!(!host.has_unanswered(), "request must settle");
    let res = host.take_ready().expect("result ready");
    res.outcome
}

fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> (u8, u8, u8) {
    let i = ((y * width + x) * 4) as usize;
    (rgba[i], rgba[i + 1], rgba[i + 2])
}

#[derive(Clone)]
struct Gate {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl Gate {
    fn new() -> Self {
        Self {
            inner: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }

    fn wait(&self, timeout: Duration) {
        let (lock, cvar) = &*self.inner;
        let guard = lock.lock().unwrap();
        let _ = cvar.wait_timeout_while(guard, timeout, |open| !*open);
    }

    fn open(&self) {
        let (lock, cvar) = &*self.inner;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }
}

// ── 1. Content-Length truncation & framing rules ────────────────────────────

#[test]
fn loopback_content_length_10_with_8134_trailing_bytes_returns_exact_10_bytes() {
    let server = LoopbackServer::spawn(Arc::new(|_, stream| {
        let mut raw =
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789"
                .to_vec();
        raw.extend(std::iter::repeat_n(b'X', 8_134));
        write_best_effort(stream, &raw);
    }));
    let url = Url::parse(&format!("http://127.0.0.1:{}/cl", server.port)).unwrap();
    let cfg = HttpConfig {
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    };

    let sent = send(&FetchRequest::get(url.clone()), &cfg).expect("send succeeds");
    assert_eq!(sent.body, b"0123456789");

    let once = send_once(&FetchRequest::get(url), &cfg).expect("send_once succeeds");
    assert_eq!(once.body, b"0123456789");
}

#[test]
fn loopback_malformed_conflicting_content_length_and_te_precedence() {
    let server = LoopbackServer::spawn(Arc::new(|path, stream| {
        let raw = match path {
            "/neg" => "HTTP/1.1 200 OK\r\nContent-Length: -1\r\nConnection: close\r\n\r\nabc",
            "/overflow" => {
                "HTTP/1.1 200 OK\r\nContent-Length: 999999999999999999999999999\r\nConnection: close\r\n\r\n"
            }
            "/conflict" => {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
            }
            "/te-wins" => {
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"
            }
            _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        };
        write_best_effort(stream, raw.as_bytes());
    }));
    let cfg = HttpConfig {
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    };

    for bad in ["/neg", "/overflow", "/conflict"] {
        let url = Url::parse(&format!("http://127.0.0.1:{}{bad}", server.port)).unwrap();
        let err = send(&FetchRequest::get(url), &cfg).expect_err("bad CL must fail closed");
        assert!(
            matches!(err, FetchError::MalformedResponse(_)),
            "{bad}: got {err:?}"
        );
    }

    let te_url = Url::parse(&format!("http://127.0.0.1:{}/te-wins", server.port)).unwrap();
    let resp = send(&FetchRequest::get(te_url), &cfg).expect("TE: chunked overrides valid CL");
    assert_eq!(resp.body, b"hello world");
}

// ── 2. F4: Streaming 2 MiB fetch() cap & non-fetch limit preservation ───────

#[test]
fn broker_fetch_streaming_2mib_cap_enforced_for_honest_lying_chunked_eof_and_redirect() {
    let over = 3 * 1024 * 1024;
    let payload_3m = Arc::new(vec![b'M'; over]);
    let server = LoopbackServer::spawn(Arc::new(move |path, stream| match path {
        "/page" => send_http(
            stream,
            "200 OK",
            &[("Content-Type", "text/html")],
            b"<p>ok</p>",
        ),
        "/honest-3m" => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {over}\r\nConnection: close\r\n\r\n"
            );
            write_best_effort(stream, head.as_bytes());
            write_best_effort(stream, &payload_3m);
        }
        "/lying-cl10" => {
            write_best_effort(
                stream,
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789",
            );
            write_best_effort(stream, &payload_3m);
        }
        "/chunked-3m" => {
            write_best_effort(
                stream,
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            for chunk in payload_3m.chunks(16 * 1024) {
                let hdr = format!("{:x}\r\n", chunk.len());
                write_best_effort(stream, hdr.as_bytes());
                write_best_effort(stream, chunk);
                write_best_effort(stream, b"\r\n");
            }
            write_best_effort(stream, b"0\r\n\r\n");
        }
        "/eof-3m" => {
            write_best_effort(
                stream,
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n",
            );
            write_best_effort(stream, &payload_3m);
        }
        "/redir-3m" => send_http(stream, "302 Found", &[("Location", "/honest-3m")], b""),
        _ => send_http(stream, "404 Not Found", &[], b""),
    }));

    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open_sandboxed(&format!("{base}/page"));

    for (id, path) in [
        (1, "/honest-3m"),
        (2, "/chunked-3m"),
        (3, "/eof-3m"),
        (4, "/redir-3m"),
    ] {
        let outcome = run_one(&mut browser, ipc_request(id, &format!("{base}{path}")));
        match outcome {
            RendererFetchOutcome::Error(msg) => {
                assert!(
                    msg.contains("size limit"),
                    "{path}: expected streaming size limit error, got: {msg}"
                );
            }
            other => panic!("{path}: expected size-limit rejection, got {other:?}"),
        }
    }

    // Lying Content-Length: 10 with 3 MiB trailing payload delivers exactly 10 bytes.
    let lying = run_one(&mut browser, ipc_request(5, &format!("{base}/lying-cl10")));
    match lying {
        RendererFetchOutcome::Response {
            status,
            response_type,
            body,
            ..
        } => {
            assert_eq!(status, 200);
            assert_eq!(response_type, IpcFetchResponseType::Basic);
            assert_eq!(body.as_deref(), Some(&b"0123456789"[..]));
        }
        other => panic!("expected 10-byte response, got {other:?}"),
    }
}

#[test]
fn broker_fetch_rejects_chunk_extension_flood_before_it_finishes() {
    let offered = 64 * 1024 * 1024;
    let sent = Arc::new(AtomicUsize::new(0));
    let sent_by_server = sent.clone();
    let server = LoopbackServer::spawn(Arc::new(move |path, stream| {
        if path == "/page" {
            send_http(
                stream,
                "200 OK",
                &[("Content-Type", "text/html")],
                b"<p>ok</p>",
            );
            return;
        }
        write_best_effort(
            stream,
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        );
        // One body byte per ~64 KiB chunk: about 1 KiB of body in 64 MiB.
        let chunk = format!("1;{}\r\nX\r\n", "e".repeat(65_000));
        while sent_by_server.load(Ordering::SeqCst) < offered {
            if stream.write_all(chunk.as_bytes()).is_err() {
                return;
            }
            sent_by_server.fetch_add(chunk.len(), Ordering::SeqCst);
        }
        write_best_effort(stream, b"0\r\n\r\n");
    }));

    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open_sandboxed(&format!("{base}/page"));
    let outcome = run_one(&mut browser, ipc_request(1, &format!("{base}/flood")));
    drop(server); // Joins the handler, so `sent` is final.
    let sent = sent.load(Ordering::SeqCst);
    match outcome {
        RendererFetchOutcome::Error(msg) => assert!(msg.contains("size limit"), "got: {msg}"),
        other => panic!("expected size-limit rejection, got {other:?} after {sent} bytes sent"),
    }
    // The client stops at 4.25 MiB; the rest is allowance for socket buffers.
    assert!(sent < offered / 2, "server sent {sent} of {offered} bytes");
}

#[test]
fn non_fetch_http_get_preserves_body_limit_above_2mib() {
    let size = MAX_IPC_FETCH_RESPONSE_BODY_BYTES + 1024;
    let body = Arc::new(vec![b'N'; size]);
    let server = LoopbackServer::spawn(Arc::new(move |_, stream| {
        send_http(stream, "200 OK", &[("Content-Type", "text/plain")], &body);
    }));
    let url = Url::parse(&format!("http://127.0.0.1:{}/doc", server.port)).unwrap();
    let cfg = HttpConfig {
        timeout: Duration::from_secs(10),
        ..HttpConfig::default()
    };
    let resource = get(&url, &cfg).expect("non-fetch http::get keeps >2 MiB limit");
    assert_eq!(resource.bytes.len(), size);
}

// ── 3. F3: Release aborted fetch slot cleanly at capacity (C3 preserved) ────

#[test]
fn broker_fetch_abort_one_of_six_admits_seventh_and_ignores_late_completion() {
    let gate = Gate::new();
    let server_gate = gate.clone();
    let server = LoopbackServer::spawn(Arc::new(move |path, stream| {
        if path == "/page" {
            send_http(
                stream,
                "200 OK",
                &[("Content-Type", "text/html")],
                b"<p>ok</p>",
            );
        } else if path == "/slot7" {
            send_http(
                stream,
                "200 OK",
                &[("Content-Type", "text/plain")],
                b"slot7-ok",
            );
        } else if let Some(idx) = path.strip_prefix("/slow?i=") {
            server_gate.wait(Duration::from_secs(5));
            let body = format!("slow-{idx}");
            send_http(
                stream,
                "200 OK",
                &[("Content-Type", "text/plain")],
                body.as_bytes(),
            );
        } else {
            send_http(stream, "404 Not Found", &[], b"");
        }
    }));

    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open_sandboxed(&format!("{base}/page"));
    let gen = browser.renderer_generation();
    let mut host = host_for(&browser);

    // Fill all 6 concurrent fetch slots.
    for id in 1..=6u64 {
        host.admit(
            Box::new(ipc_request(id, &format!("{base}/slow?i={id}"))),
            gen,
        )
        .expect("admit 1..=6");
    }
    browser.pump_renderer_fetches(&mut host);
    assert_eq!(host.live_count(), 6);
    assert_eq!(browser.document().in_flight_requests(), 6);

    // Abort slot 1 and immediately admit slot 7 at capacity.
    host.abort(1, 1).expect("abort slot 1");
    host.admit(Box::new(ipc_request(7, &format!("{base}/slot7"))), gen)
        .expect("admit slot 7 after aborting slot 1");

    // Slot 7 must settle with 200 while slots 2..=6 are still blocked.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut slot7 = None;
    while Instant::now() < deadline {
        browser.pump_renderer_fetches(&mut host);
        while let Some(result) = host.take_ready() {
            assert_ne!(
                result.fetch_id, 1,
                "aborted slot 1 must never produce a ready result"
            );
            if result.fetch_id == 7 {
                slot7 = Some(result.outcome);
            }
        }
        if slot7.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    match slot7.expect("slot 7 must complete while slow 2..=6 remain blocked") {
        RendererFetchOutcome::Response { status, body, .. } => {
            assert_eq!(status, 200);
            assert_eq!(body.as_deref(), Some(&b"slot7-ok"[..]));
        }
        other => panic!("slot 7 failed (possible F3 regression): {other:?}"),
    }

    // Release slow gate so aborted slot 1 finishes late alongside slots 2..=6.
    gate.open();
    browser.settle_renderer_fetches(&mut host, 200);
    let mut seen = Vec::new();
    while let Some(result) = host.take_ready() {
        seen.push((result.fetch_id, result.outcome));
    }
    assert!(
        !seen.iter().any(|(id, _)| *id == 1),
        "late completion for aborted slot 1 must be dropped"
    );
    assert_eq!(seen.len(), 5, "exactly slots 2..=6 remain: {seen:?}");
    for id in 2..=6u64 {
        let (_, outcome) = seen
            .iter()
            .find(|(got, _)| *got == id)
            .expect("each live slot 2..=6 must settle");
        let expected = format!("slow-{id}");
        match outcome {
            RendererFetchOutcome::Response { status, body, .. } => {
                assert_eq!(*status, 200);
                assert_eq!(body.as_deref(), Some(expected.as_bytes()));
            }
            other => panic!("slot {id} unexpected outcome: {other:?}"),
        }
    }
    assert_eq!(host.outstanding(), 0);
    assert_eq!(browser.document().in_flight_requests(), 0);
}

#[test]
fn broker_fetch_abort_all_six_clears_shadow_registry_even_without_new_request() {
    let gate = Gate::new();
    let server_gate = gate.clone();
    let server = LoopbackServer::spawn(Arc::new(move |path, stream| {
        if path == "/page" {
            send_http(
                stream,
                "200 OK",
                &[("Content-Type", "text/html")],
                b"<p>ok</p>",
            );
        } else if path.starts_with("/slow?") {
            server_gate.wait(Duration::from_secs(5));
            send_http(stream, "200 OK", &[("Content-Type", "text/plain")], b"late");
        } else if path.starts_with("/fresh?") {
            send_http(
                stream,
                "200 OK",
                &[("Content-Type", "text/plain")],
                b"fresh-ok",
            );
        } else {
            send_http(stream, "404 Not Found", &[], b"");
        }
    }));

    let base = format!("http://127.0.0.1:{}", server.port);
    let mut browser = open_sandboxed(&format!("{base}/page"));
    let gen = browser.renderer_generation();
    let mut host = host_for(&browser);

    for id in 1..=6u64 {
        host.admit(
            Box::new(ipc_request(id, &format!("{base}/slow?i={id}"))),
            gen,
        )
        .unwrap();
    }
    browser.pump_renderer_fetches(&mut host);
    assert_eq!(browser.document().in_flight_requests(), 6);

    for id in 1..=6u64 {
        host.abort(1, id).unwrap();
    }
    assert_eq!(host.admitted_count(), 0);
    assert_eq!(host.live_count(), 0);

    // Pump with 0 admitted and 0 live must still retire all 6 shadow slots.
    browser.pump_renderer_fetches(&mut host);
    assert_eq!(browser.document().in_flight_requests(), 0);

    for id in 7..=12u64 {
        host.admit(
            Box::new(ipc_request(id, &format!("{base}/fresh?i={id}"))),
            gen,
        )
        .unwrap();
    }
    browser.settle_renderer_fetches(&mut host, 200);
    let mut fresh_ok = 0;
    while let Some(result) = host.take_ready() {
        assert!((7..=12).contains(&result.fetch_id));
        match result.outcome {
            RendererFetchOutcome::Response { status, body, .. } => {
                assert_eq!(status, 200);
                assert_eq!(body.as_deref(), Some(&b"fresh-ok"[..]));
                fresh_ok += 1;
            }
            other => panic!("fresh request {} failed: {other:?}", result.fetch_id),
        }
    }
    assert_eq!(fresh_ok, 6);
    gate.open();
}

#[test]
fn e2e_confined_renderer_abort_one_of_six_and_start_seventh() {
    let gate = Gate::new();
    let server_gate = gate.clone();
    let page_html = concat!(
        "<html><head><style>",
        "body{margin:0;background:#ffffff}",
        "#s{display:block;width:120px;height:120px;background:rgb(0,0,200)}",
        "#s.ok{background:rgb(0,200,0)}",
        "#s.bad{background:rgb(200,0,0)}",
        "</style></head><body><div id='s'></div><script>",
        "var s = document.getElementById('s');",
        "var c = new AbortController();",
        "fetch('/slow?i=1', { signal: c.signal }).catch(function () {});",
        "for (var i = 2; i <= 6; i++) { fetch('/slow?i=' + i); }",
        "s.addEventListener('click', function () {",
        "  c.abort();",
        "  fetch('/slot7').then(function (r) {",
        "    return r.text().then(function (t) {",
        "      s.className = (r.status === 200 && t === 'slot7-ok') ? 'ok' : 'bad';",
        "    });",
        "  }, function () { s.className = 'bad'; });",
        "});",
        "</script></body></html>"
    );
    let server = LoopbackServer::spawn(Arc::new(move |path, stream| {
        if path == "/page" {
            send_http(
                stream,
                "200 OK",
                &[("Content-Type", "text/html")],
                page_html.as_bytes(),
            );
        } else if path == "/slot7" {
            send_http(
                stream,
                "200 OK",
                &[("Content-Type", "text/plain")],
                b"slot7-ok",
            );
        } else if path.starts_with("/slow?") {
            server_gate.wait(Duration::from_secs(5));
            send_http(stream, "200 OK", &[("Content-Type", "text/plain")], b"slow");
        } else {
            send_http(stream, "404 Not Found", &[], b"");
        }
    }));

    let mut browser = open_sandboxed(&format!("http://127.0.0.1:{}/page", server.port));
    let tab_id = 323;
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
    let worker_bin = std::path::PathBuf::from(env!("CARGO_BIN_EXE_renderer_worker"));
    let mut pool = TabRendererPool::new(worker_bin, 1).with_timeout(Duration::from_secs(10));

    let html = browser.renderer_source_html().unwrap().to_string();
    pool.render_tab(tab_id, &ctx, Some(&mediator), &html, "", 160, 120, true)
        .expect("initial render");
    {
        let host = pool.renderer_fetch_host_mut(tab_id).unwrap();
        browser.pump_renderer_fetches(host);
        assert_eq!(host.live_count(), 6);
        assert_eq!(browser.document().in_flight_requests(), 6);
    }

    // Click triggers c.abort() + immediate 7th fetch('/slot7').
    let clicked = pool
        .dispatch_input_event(
            tab_id,
            &ctx,
            Some(&mediator),
            RendererInputEvent::ClickAt {
                x: 20,
                y: 20,
                shift: false,
            },
            160,
            120,
            true,
        )
        .expect("click turn succeeds");
    let mut last = pixel(&clicked.rgba_pixels, 160, 20, 20);

    let green = (0, 200, 0);
    let deadline = Instant::now() + Duration::from_secs(15);
    while last != green && Instant::now() < deadline {
        if let Some(host) = pool.renderer_fetch_host_mut(tab_id) {
            browser.settle_renderer_fetches(host, 4);
        }
        while pool.has_renderer_fetch_results(tab_id) {
            let rendered = pool
                .deliver_renderer_fetch_result(tab_id, &ctx, Some(&mediator), 160, 120, true)
                .expect("deliver fetch result")
                .expect("rendered frame");
            last = pixel(&rendered.rgba_pixels, 160, 20, 20);
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(last, green, "7th fetch after abort must succeed in Worker");

    // Release slow requests and confirm no crash / stale ownership issues.
    gate.open();
    if let Some(host) = pool.renderer_fetch_host_mut(tab_id) {
        browser.settle_renderer_fetches(host, 100);
    }
    while pool.has_renderer_fetch_results(tab_id) {
        pool.deliver_renderer_fetch_result(tab_id, &ctx, Some(&mediator), 160, 120, true)
            .expect("late slow delivery must not crash worker");
    }
    assert!(pool.worker_pid(tab_id).is_some());
}

// ── 4. Legacy redirect error redaction (src/net/http.rs:98) ─────────────────

#[test]
fn legacy_http_redirect_error_redacts_target_url_and_query() {
    let server = LoopbackServer::spawn(Arc::new(|_, stream| {
        send_http(
            stream,
            "302 Found",
            &[(
                "Location",
                "http://secret-idp.invalid:8443/oauth/cb?code=TOPSECRET999#frag",
            )],
            b"",
        );
    }));
    let start = Url::parse(&format!("http://127.0.0.1:{}/start", server.port)).unwrap();
    let mut req = FetchRequest::get(start.clone());
    req.initiator = Some(Origin::of(&start));
    let cfg = HttpConfig {
        timeout: Duration::from_secs(5),
        ..HttpConfig::default()
    };
    let err = send(&req, &cfg).expect_err("cross-origin redirect must be blocked");
    let msg = match err {
        FetchError::Blocked(m) => m,
        other => panic!("expected FetchError::Blocked, got {other:?}"),
    };
    for leaked in [
        "secret-idp.invalid",
        "/oauth/cb",
        "TOPSECRET999",
        "code=",
        "#frag",
    ] {
        assert!(
            !msg.contains(leaked),
            "legacy redirect error leaked {leaked:?}: {msg}"
        );
    }
}
