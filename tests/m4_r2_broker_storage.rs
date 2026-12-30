//! M4-R2 integration and end-to-end tests for Broker-mediated `localStorage`
//! and `sessionStorage` through the real OS-confined `renderer_worker`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use browser_engine::broker::{
    BrokerResourceMediator, RendererLifecycleState, TabRendererPool, TabSecurityContext,
};
use browser_engine::broker_storage::{StorageOriginKey, StorageQuotaConfig};
use browser_engine::browser::Browser;
use browser_engine::ipc::{
    decode_renderer_message, read_raw_frame, send_broker_message, BrokerToRenderer, IpcError,
    RendererInputEvent, MSG_STORAGE_REQUEST,
};
use browser_engine::net::{DefaultLoader, HttpConfig, Url};

struct HttpServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_http_server(
    handler: impl Fn(&str) -> (u16, Vec<(&'static str, &'static str)>, String) + Send + Sync + 'static,
) -> HttpServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let handler = Arc::new(handler);
    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, headers, body) = handler(path);
            let mut resp = format!("HTTP/1.1 {status} OK\r\n");
            for (k, v) in headers {
                resp.push_str(&format!("{k}: {v}\r\n"));
            }
            resp.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            ));
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    HttpServer {
        port,
        stop,
        handle: Some(handle),
    }
}

fn loader() -> DefaultLoader {
    let cfg = HttpConfig {
        timeout: Duration::from_secs(10),
        ..HttpConfig::default()
    };
    DefaultLoader::new().with_http_config(cfg)
}

fn open(url: &str) -> Browser {
    Browser::open_sandboxed(Box::new(loader()), &Url::parse(url).unwrap())
        .expect("sandboxed Browser should commit loopback page")
}

fn worker_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_renderer_worker"))
}

fn probe_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_m3_adversarial_probe"))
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
    .with_storage_opaque(browser.storage_opaque())
    .with_document_generation(browser.renderer_generation());
    let mediator = BrokerResourceMediator::new(browser.loader_arc())
        .with_reporting(browser.reporting_coordinator_handle());
    (ctx, mediator)
}

fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> (u8, u8, u8) {
    let i = ((y * width + x) * 4) as usize;
    (rgba[i], rgba[i + 1], rgba[i + 2])
}

fn assert_green(rgba: &[u8], width: u32, label: &str) {
    let (r, g, b) = pixel(rgba, width, 16, 16);
    assert!(
        g > 180 && r < 60 && b < 60,
        "{label}: expected green pass signal, got rgb({r},{g},{b})"
    );
}

fn status_page(script: &str) -> String {
    format!(
        r#"<!doctype html><html><head><style>
            html, body {{ margin: 0; padding: 0; width: 64px; height: 64px; background: #ff0000; }}
            #box {{ width: 64px; height: 64px; background: #ff0000; }}
            .pass {{ background: #00cc00 !important; }}
            .fail {{ background: #0000ff !important; }}
        </style></head><body><div id="box"></div><script>
            var ok = false;
            try {{
                {script}
            }} catch (e) {{
                ok = false;
            }}
            document.getElementById("box").className = ok ? "pass" : "fail";
        </script></body></html>"#
    )
}

fn drive_until_green(pool: &mut TabRendererPool, browser: &mut Browser, tab_id: u64, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(host) = pool.renderer_fetch_host_mut(tab_id) {
            browser.pump_renderer_fetches(host);
        }
        let (ctx, mediator) = context(browser, tab_id);
        if let Some(outcome) = pool
            .deliver_renderer_fetch_result(tab_id, &ctx, Some(&mediator), 64, 64, true)
            .expect("deliver fetch result")
        {
            let (r, g, b) = pixel(&outcome.rgba_pixels, 64, 16, 16);
            if g > 180 && r < 60 && b < 60 {
                return;
            }
            if b > 180 && r < 60 && g < 60 {
                panic!("{label}: page signaled blue failure");
            }
        }
        if Instant::now() >= deadline {
            panic!("{label}: timed out waiting for green pixel");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn e2e_same_origin_local_storage_crud_navigation_and_cross_tab() {
    let server = spawn_http_server(|path| {
        let html = match path {
            "/write" => status_page(
                r#"
                localStorage.clear();
                localStorage.setItem("user", "alice");
                localStorage.theme = "dark";
                localStorage["lang"] = "en";
                ok = localStorage.length === 3
                    && localStorage.getItem("user") === "alice"
                    && localStorage.theme === "dark"
                    && localStorage["lang"] === "en"
                    && localStorage.getItem("missing") === null
                    && localStorage.key(0) === "user"
                    && localStorage.key(1) === "theme"
                    && localStorage.key(2) === "lang"
                    && localStorage.key(3) === null
                    && localStorage.key(-1) === null;
                localStorage.removeItem("theme");
                ok = ok && localStorage.length === 2
                    && localStorage.getItem("theme") === null
                    && localStorage.key(1) === "lang";
                "#,
            ),
            "/read" => status_page(
                r#"
                ok = localStorage.length === 2
                    && localStorage.getItem("user") === "alice"
                    && localStorage.getItem("lang") === "en"
                    && localStorage.getItem("theme") === null;
                localStorage.setItem("from_tab2", "yes");
                "#,
            ),
            "/clear" => status_page(
                r#"
                ok = localStorage.getItem("from_tab2") === "yes" && localStorage.length === 3;
                localStorage.clear();
                ok = ok && localStorage.length === 0 && localStorage.getItem("user") === null;
                "#,
            ),
            _ => status_page("ok = false;"),
        };
        (200, vec![("Content-Type", "text/html")], html)
    });

    let mut pool = TabRendererPool::new(worker_bin(), 2).with_timeout(Duration::from_secs(10));

    let mut tab1 = open(&format!("http://127.0.0.1:{}/write", server.port));
    let (ctx1, med1) = context(&tab1, 1);
    let out1 = pool
        .render_tab(
            1,
            &ctx1,
            Some(&med1),
            tab1.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out1.rgba_pixels, 64, "write");

    let origin = StorageOriginKey::from_security_context(&ctx1).unwrap();
    assert_eq!(pool.storage().local_get(&origin, "user"), Some("alice"));
    assert_eq!(pool.storage().local_get(&origin, "lang"), Some("en"));
    assert_eq!(pool.storage().local_get(&origin, "theme"), None);

    // Same-origin navigation inside tab 1 reads persisted localStorage, then tab 2 sees it too.
    tab1.navigate(&Url::parse(&format!("http://127.0.0.1:{}/read", server.port)).unwrap())
        .unwrap();
    let (ctx1b, med1b) = context(&tab1, 1);
    let out1b = pool
        .render_tab(
            1,
            &ctx1b,
            Some(&med1b),
            tab1.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out1b.rgba_pixels, 64, "same-origin nav read");

    let tab2 = open(&format!("http://127.0.0.1:{}/clear", server.port));
    let (ctx2, med2) = context(&tab2, 2);
    let out2 = pool
        .render_tab(
            2,
            &ctx2,
            Some(&med2),
            tab2.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out2.rgba_pixels, 64, "cross-tab same-origin clear");
    assert_eq!(pool.storage().local_bucket_count(), 0);
}

#[test]
fn e2e_cross_origin_isolation_by_port_and_host() {
    let server_a = spawn_http_server(|path| {
        let html = match path {
            "/set" => status_page(
                r#"
                localStorage.setItem("secret", "origin-a-only");
                ok = localStorage.getItem("secret") === "origin-a-only";
                "#,
            ),
            "/check-empty" => status_page(
                r#"
                ok = localStorage.length === 0 && localStorage.getItem("secret") === null;
                "#,
            ),
            _ => status_page("ok = false;"),
        };
        (200, vec![("Content-Type", "text/html")], html)
    });
    let server_b = spawn_http_server(|_| {
        (
            200,
            vec![("Content-Type", "text/html")],
            status_page(
                r#"
                ok = localStorage.length === 0 && localStorage.getItem("secret") === null;
                localStorage.setItem("secret", "origin-b-only");
                ok = ok && localStorage.getItem("secret") === "origin-b-only";
                "#,
            ),
        )
    });

    let mut pool = TabRendererPool::new(worker_bin(), 2).with_timeout(Duration::from_secs(10));

    let browser_a = open(&format!("http://127.0.0.1:{}/set", server_a.port));
    let (ctx_a, med_a) = context(&browser_a, 1);
    let out_a = pool
        .render_tab(
            1,
            &ctx_a,
            Some(&med_a),
            browser_a.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out_a.rgba_pixels, 64, "origin A set");

    // Different port on same host must not see origin A.
    let browser_b = open(&format!("http://127.0.0.1:{}/", server_b.port));
    let (ctx_b, med_b) = context(&browser_b, 2);
    let out_b = pool
        .render_tab(
            2,
            &ctx_b,
            Some(&med_b),
            browser_b.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out_b.rgba_pixels, 64, "origin B distinct port");

    // Different host (localhost vs 127.0.0.1) on same port must not see origin A.
    let browser_host = open(&format!("http://localhost:{}/check-empty", server_a.port));
    let (ctx_h, med_h) = context(&browser_host, 2);
    let out_h = pool
        .render_tab(
            2,
            &ctx_h,
            Some(&med_h),
            browser_host.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out_h.rgba_pixels, 64, "origin localhost distinct host");

    let key_a = StorageOriginKey::from_security_context(&ctx_a).unwrap();
    let key_b = StorageOriginKey::from_security_context(&ctx_b).unwrap();
    assert_eq!(
        pool.storage().local_get(&key_a, "secret"),
        Some("origin-a-only")
    );
    assert_eq!(
        pool.storage().local_get(&key_b, "secret"),
        Some("origin-b-only")
    );
}

#[test]
fn e2e_session_storage_is_per_tab_and_cleared_on_close() {
    let server = spawn_http_server(|path| {
        let html = match path {
            "/tab1-write" => status_page(
                r#"
                sessionStorage.setItem("tok", "tab1");
                localStorage.setItem("persist", "alive");
                ok = sessionStorage.getItem("tok") === "tab1";
                "#,
            ),
            "/tab1-nav" => status_page(
                r#"
                ok = sessionStorage.getItem("tok") === "tab1"
                    && localStorage.getItem("persist") === "alive";
                "#,
            ),
            "/tab2" => status_page(
                r#"
                ok = sessionStorage.getItem("tok") === null
                    && sessionStorage.length === 0
                    && localStorage.getItem("persist") === "alive";
                sessionStorage.setItem("tok", "tab2");
                ok = ok && sessionStorage.getItem("tok") === "tab2";
                "#,
            ),
            "/tab1-reopen" => status_page(
                r#"
                ok = sessionStorage.getItem("tok") === null
                    && localStorage.getItem("persist") === "alive";
                "#,
            ),
            _ => status_page("ok = false;"),
        };
        (200, vec![("Content-Type", "text/html")], html)
    });

    let mut pool = TabRendererPool::new(worker_bin(), 2).with_timeout(Duration::from_secs(10));

    let mut tab1 = open(&format!("http://127.0.0.1:{}/tab1-write", server.port));
    let (ctx1, med1) = context(&tab1, 1);
    let out1 = pool
        .render_tab(
            1,
            &ctx1,
            Some(&med1),
            tab1.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out1.rgba_pixels, 64, "tab1 write");

    // Same-origin navigation in tab 1 retains sessionStorage.
    tab1.navigate(&Url::parse(&format!("http://127.0.0.1:{}/tab1-nav", server.port)).unwrap())
        .unwrap();
    let (ctx1n, med1n) = context(&tab1, 1);
    let out1n = pool
        .render_tab(
            1,
            &ctx1n,
            Some(&med1n),
            tab1.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out1n.rgba_pixels, 64, "tab1 nav retains session");

    // Tab 2 on same origin gets an isolated sessionStorage bucket.
    let tab2 = open(&format!("http://127.0.0.1:{}/tab2", server.port));
    let (ctx2, med2) = context(&tab2, 2);
    let out2 = pool
        .render_tab(
            2,
            &ctx2,
            Some(&med2),
            tab2.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out2.rgba_pixels, 64, "tab2 isolated session");

    let origin = StorageOriginKey::from_security_context(&ctx1).unwrap();
    assert_eq!(pool.storage().session_get(1, &origin, "tok"), Some("tab1"));
    assert_eq!(pool.storage().session_get(2, &origin, "tok"), Some("tab2"));

    // Closing tab 1 clears only tab 1's sessionStorage; tab 2 and localStorage survive.
    pool.close_tab(1);
    assert_eq!(pool.storage().session_get(1, &origin, "tok"), None);
    assert_eq!(pool.storage().session_get(2, &origin, "tok"), Some("tab2"));
    assert_eq!(pool.storage().local_get(&origin, "persist"), Some("alive"));

    // Reopening tab 1 on the same origin starts with empty sessionStorage.
    let tab1_new = open(&format!("http://127.0.0.1:{}/tab1-reopen", server.port));
    let (ctx1r, med1r) = context(&tab1_new, 1);
    let out1r = pool
        .render_tab(
            1,
            &ctx1r,
            Some(&med1r),
            tab1_new.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out1r.rgba_pixels, 64, "tab1 reopened empty session");
}

#[test]
fn e2e_opaque_and_credentialless_origins_reject_with_security_error() {
    let server = spawn_http_server(|path| match path {
        "/credentialless" => (
            200,
            vec![
                ("Content-Type", "text/html"),
                ("Cross-Origin-Embedder-Policy", "credentialless"),
            ],
            "<html></html>".into(),
        ),
        _ => (
            200,
            vec![("Content-Type", "text/html")],
            "<html></html>".into(),
        ),
    });

    let opaque_html = status_page(
        r#"
        var localErr = "";
        var sessionErr = "";
        try {
            localStorage.setItem("k", "v");
        } catch (e) {
            localErr = "" + e;
        }
        try {
            sessionStorage.setItem("k", "v");
        } catch (e) {
            sessionErr = "" + e;
        }
        ok = localErr === "SecurityError: Storage is disabled for this origin"
            && sessionErr === "SecurityError: Storage is disabled for this origin";
        "#,
    );

    let mut pool = TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(10));

    let base_browser = open(&format!("http://127.0.0.1:{}/", server.port));
    let cred_browser = open(&format!("http://127.0.0.1:{}/credentialless", server.port));

    let (base_ctx, med) = context(&base_browser, 1);
    let (cred_ctx, _) = context(&cred_browser, 1);

    let base_url_str = base_browser.url().to_string();
    let opaque_contexts = [
        ("data:", "data:text/html,hi", false),
        ("about:blank", "about:blank", false),
        ("file:", "file:///tmp/sandboxed.html", false),
        ("storage_opaque", base_url_str.as_str(), true),
    ];

    for (label, url_str, flag) in opaque_contexts {
        let mut ctx = TabSecurityContext::from_document_url(
            1,
            Url::parse(url_str).unwrap(),
            None,
            base_browser.cookie_jar(),
            base_browser.hsts_cache(),
        )
        .with_storage_opaque(flag);
        ctx.document_generation = base_ctx.document_generation;
        let out = pool
            .render_tab(1, &ctx, Some(&med), &opaque_html, "", 64, 64, true)
            .unwrap();
        assert_green(&out.rgba_pixels, 64, label);
    }

    let cred_out = pool
        .render_tab(1, &cred_ctx, Some(&med), &opaque_html, "", 64, 64, true)
        .unwrap();
    assert_green(&cred_out.rgba_pixels, 64, "COEP credentialless");

    assert_eq!(pool.storage().local_bucket_count(), 0);
    assert_eq!(pool.storage().session_bucket_count(), 0);
}

#[test]
fn e2e_quota_enforced_by_broker_for_custom_and_default_5mib() {
    let server = spawn_http_server(|path| {
        let html = match path {
            "/custom-quota" => status_page(
                r#"
                localStorage.setItem("k1", "12345");
                var err = "";
                try {
                    localStorage.setItem("k1", "12345678901234567890");
                } catch (e) {
                    err = "" + e;
                }
                var keyErr = "";
                try {
                    localStorage.setItem("k2", "a");
                    localStorage.setItem("k3", "b");
                } catch (e) {
                    keyErr = "" + e;
                }
                ok = err === "QuotaExceededError: Storage quota exceeded"
                    && keyErr === "QuotaExceededError: Storage quota exceeded"
                    && localStorage.getItem("k1") === "12345"
                    && localStorage.getItem("k2") === "a"
                    && localStorage.getItem("k3") === null;
                "#,
            ),
            "/default-5mib" => status_page(
                r#"
                var chunk = "a";
                for (var i = 0; i < 18; i = i + 1) {
                    chunk = chunk + chunk;
                }
                // 262,144 ASCII chars = 512 KiB UTF-16 bytes per entry;
                // 9 writes = 4.5 MiB + keys (fits <= 5 MiB), 10th write overflows 5 MiB.
                var written = 0;
                var err = "";
                for (var j = 1; j <= 10; j = j + 1) {
                    try {
                        localStorage.setItem("big" + j, chunk);
                        written = written + 1;
                    } catch (e) {
                        err = "" + e;
                    }
                }
                ok = written === 9
                    && err === "QuotaExceededError: Storage quota exceeded"
                    && localStorage.getItem("big10") === null;
                "#,
            ),
            _ => status_page("ok = false;"),
        };
        (200, vec![("Content-Type", "text/html")], html)
    });

    // Custom tight quota test.
    let mut custom_pool = TabRendererPool::new(worker_bin(), 1)
        .with_timeout(Duration::from_secs(10))
        .with_storage_quota(StorageQuotaConfig {
            max_bucket_bytes: 32,
            max_key_bytes: 16,
            max_value_bytes: 24,
            max_keys_per_bucket: 2,
            max_local_buckets: 8,
            ..StorageQuotaConfig::default()
        });
    let browser_c = open(&format!("http://127.0.0.1:{}/custom-quota", server.port));
    let (ctx_c, med_c) = context(&browser_c, 1);
    let out_c = custom_pool
        .render_tab(
            1,
            &ctx_c,
            Some(&med_c),
            browser_c.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out_c.rgba_pixels, 64, "custom quota");

    // Default 5 MiB quota test (Worker stays healthy after QuotaExceededError).
    let mut default_pool =
        TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(20));
    let browser_d = open(&format!("http://127.0.0.1:{}/default-5mib", server.port));
    let (ctx_d, med_d) = context(&browser_d, 1);
    let out_d = default_pool
        .render_tab(
            1,
            &ctx_d,
            Some(&med_d),
            browser_d.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out_d.rgba_pixels, 64, "default 5 MiB quota");
    assert_eq!(default_pool.state(1), Some(&RendererLifecycleState::Ready));
}

#[test]
fn e2e_stale_document_generation_and_event_contexts() {
    let server = spawn_http_server(|path| {
        match path {
        "/data" => (
            200,
            vec![("Content-Type", "text/plain")],
            "payload-ok".into(),
        ),
        "/click-and-fetch" => (
            200,
            vec![("Content-Type", "text/html")],
            r#"<!doctype html><html><head><style>
                html, body { margin: 0; padding: 0; width: 64px; height: 64px; }
                #btn { display: block; width: 64px; height: 64px; background: #ff0000; }
                .pass { background: #00cc00 !important; }
                .fail { background: #0000ff !important; }
            </style></head><body><div id="btn"></div><script>
                var btn = document.getElementById("btn");
                btn.addEventListener("click", function () {
                    localStorage.setItem("clicked", "yes");
                });
                fetch("/data").then(function (resp) {
                    return resp.text();
                }).then(function (text) {
                    var ok = text === "payload-ok" && localStorage.getItem("clicked") === "yes";
                    localStorage.setItem("fetched", text);
                    btn.className = ok ? "pass" : "fail";
                });
            </script></body></html>"#
                .into(),
        ),
        "/stale-check" => (
            200,
            vec![("Content-Type", "text/html")],
            r#"<!doctype html><html><head><style>
                html, body { margin: 0; padding: 0; width: 64px; height: 64px; }
                #btn { display: block; width: 64px; height: 64px; background: #ff0000; }
                .pass { background: #00cc00 !important; }
                .fail { background: #0000ff !important; }
            </style></head><body><div id="btn"></div><script>
                document.getElementById("btn").addEventListener("click", function () {
                    try {
                        localStorage.setItem("stale", "bad");
                        document.getElementById("btn").className = "fail";
                    } catch (e) {
                        var msg = "" + e;
                        document.getElementById("btn").className =
                            msg === "SecurityError: Storage is disabled for this origin" ? "pass" : "fail";
                    }
                });
            </script></body></html>"#
                .into(),
        ),
        _ => (404, vec![("Content-Type", "text/plain")], "not found".into()),
    }
    });

    let mut pool = TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(10));

    // Click handler writes localStorage, then fetch().then(...) reads it and updates storage.
    let mut browser = open(&format!("http://127.0.0.1:{}/click-and-fetch", server.port));
    let (ctx, med) = context(&browser, 1);
    pool.render_tab(
        1,
        &ctx,
        Some(&med),
        browser.renderer_source_html().unwrap(),
        "",
        64,
        64,
        true,
    )
    .unwrap();
    pool.dispatch_input_event(
        1,
        &ctx,
        Some(&med),
        RendererInputEvent::ClickAt {
            x: 16,
            y: 16,
            shift: false,
        },
        64,
        64,
        true,
    )
    .unwrap();
    drive_until_green(&mut pool, &mut browser, 1, "click + fetch storage");
    let origin = StorageOriginKey::from_security_context(&ctx).unwrap();
    assert_eq!(pool.storage().local_get(&origin, "clicked"), Some("yes"));
    assert_eq!(
        pool.storage().local_get(&origin, "fetched"),
        Some("payload-ok")
    );

    // Stale document_generation on dispatch_input fails closed with SecurityError.
    let stale_browser = open(&format!("http://127.0.0.1:{}/stale-check", server.port));
    let (render_ctx, stale_med) = context(&stale_browser, 1);
    pool.render_tab(
        1,
        &render_ctx,
        Some(&stale_med),
        stale_browser.renderer_source_html().unwrap(),
        "",
        64,
        64,
        true,
    )
    .unwrap();
    let other_url = Url::parse("http://other-origin.example/").unwrap();
    let stale_ctx = TabSecurityContext::from_document_url(
        1,
        other_url,
        None,
        stale_browser.cookie_jar(),
        stale_browser.hsts_cache(),
    )
    .with_document_generation(render_ctx.document_generation + 99);
    let out = pool
        .dispatch_input_event(
            1,
            &stale_ctx,
            Some(&stale_med),
            RendererInputEvent::ClickAt {
                x: 16,
                y: 16,
                shift: false,
            },
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out.rgba_pixels, 64, "stale generation rejected");
    let other_key = StorageOriginKey::from_security_context(&stale_ctx).unwrap();
    assert_eq!(pool.storage().local_get(&other_key, "stale"), None);
}

#[test]
fn hostile_worker_storage_probes_fail_closed() {
    let server = spawn_http_server(|_| {
        (
            200,
            vec![("Content-Type", "text/html")],
            "<html></html>".into(),
        )
    });
    let browser = open(&format!("http://127.0.0.1:{}/", server.port));
    let (ctx, med) = context(&browser, 1);

    for probe in [
        "PROBE_STORAGE_WRONG_TAB",
        "PROBE_STORAGE_WRONG_EPOCH",
        "PROBE_STORAGE_DUPLICATE_ID",
        "PROBE_STORAGE_ZERO_ID",
        "PROBE_STORAGE_OVERSIZED_KEY",
        "PROBE_STORAGE_OVERSIZED_VALUE",
        "PROBE_STORAGE_FLOOD",
    ] {
        let mut pool = TabRendererPool::new(probe_bin(), 1).with_timeout(Duration::from_secs(10));
        let err = pool
            .render_tab(1, &ctx, Some(&med), probe, "", 64, 64, true)
            .expect_err(&format!("probe {probe} must fail closed"));
        assert!(
            matches!(pool.state(1), Some(RendererLifecycleState::Crashed { .. })),
            "probe {probe} should mark tab crashed (got {:?}, err={err})",
            pool.state(1)
        );
        assert_eq!(
            pool.storage().local_bucket_count(),
            0,
            "probe {probe} must not mutate storage"
        );
    }

    // Stale epoch on second RenderDocument.
    let mut pool = TabRendererPool::new(probe_bin(), 1).with_timeout(Duration::from_secs(10));
    pool.render_tab(1, &ctx, Some(&med), "<html></html>", "", 64, 64, true)
        .expect("epoch 1 should succeed");
    let err = pool
        .render_tab(
            1,
            &ctx,
            Some(&med),
            "PROBE_STORAGE_STALE_EPOCH",
            "",
            64,
            64,
            true,
        )
        .expect_err("stale epoch must fail closed");
    assert!(
        matches!(pool.state(1), Some(RendererLifecycleState::Crashed { .. })),
        "stale epoch should crash worker (err={err})"
    );
    assert_eq!(pool.storage().local_bucket_count(), 0);

    // Out-of-turn StorageRequest emitted during Ping handshake (before RenderDocument).
    let mut child = Command::new(probe_bin())
        .args(["--unconfined", "--probe-storage-on-ping"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn ping probe");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    send_broker_message(&mut stdin, &BrokerToRenderer::Ping { nonce: 42 }).unwrap();
    let frame = read_raw_frame(&mut stdout).expect("read ping reply frame");
    let decoded = decode_renderer_message(&frame).expect("decode storage frame");
    assert_eq!(frame.msg_type, MSG_STORAGE_REQUEST);
    let mut store = browser_engine::broker_storage::BrokerStorageStore::new();
    let mut host = browser_engine::broker_storage::RendererStorageHost::new();
    let browser_storage_err = match decoded {
        browser_engine::ipc::RendererToBroker::StorageRequest(req) => {
            host.validate_and_handle(1, &ctx, &mut store, &req)
        }
        other => panic!("expected StorageRequest, got {other:?}"),
    };
    assert!(matches!(
        browser_storage_err,
        Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))
    ));
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn hostile_worker_stdin_backpressure_terminates_within_timeout() {
    let server = spawn_http_server(|_| {
        (
            200,
            vec![("Content-Type", "text/html")],
            "<html></html>".into(),
        )
    });
    let browser = open(&format!("http://127.0.0.1:{}/", server.port));
    let (ctx, med) = context(&browser, 1);

    let mut pool = TabRendererPool::new(probe_bin(), 1).with_timeout(Duration::from_secs(10));
    pool.ensure_ready(1).expect("probe worker should start");
    pool.set_timeout(Duration::from_secs(1));

    let started = Instant::now();
    let err = pool
        .render_tab(
            1,
            &ctx,
            Some(&med),
            "PROBE_STORAGE_BACKPRESSURE",
            "",
            64,
            64,
            true,
        )
        .expect_err("backpressure probe must time out and terminate worker");
    let elapsed = started.elapsed();
    assert!(
        matches!(pool.state(1), Some(RendererLifecycleState::TimedOut)),
        "backpressure probe must transition tab to TimedOut (got {:?}, err={err})",
        pool.state(1)
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "Broker must terminate wedged write promptly without deadlocking (elapsed={elapsed:?}, err={err})"
    );
}

#[test]
fn hostile_worker_drip_fed_storage_requests_cut_off_at_shared_turn_deadline() {
    let server = spawn_http_server(|_| {
        (
            200,
            vec![("Content-Type", "text/html")],
            "<html></html>".into(),
        )
    });
    let browser = open(&format!("http://127.0.0.1:{}/", server.port));
    let (ctx, med) = context(&browser, 1);

    let mut pool = TabRendererPool::new(probe_bin(), 1).with_timeout(Duration::from_secs(10));
    pool.ensure_ready(1).expect("probe worker should start");
    pool.set_timeout(Duration::from_millis(600));

    let started = Instant::now();
    let err = pool
        .render_tab(
            1,
            &ctx,
            Some(&med),
            "PROBE_STORAGE_DRIP_FEED",
            "",
            64,
            64,
            true,
        )
        .expect_err("drip-fed requests must hit shared turn deadline");
    let elapsed = started.elapsed();
    assert!(
        matches!(pool.state(1), Some(RendererLifecycleState::TimedOut)),
        "drip-feed probe must transition tab to TimedOut (got {:?}, err={err})",
        pool.state(1)
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "shared turn deadline must stop drip-fed requests (elapsed={elapsed:?}, err={err})"
    );
}

#[test]
fn e2e_csp_sandbox_header_controls_storage_opacity() {
    let server = spawn_http_server(|path| {
        let opaque_check = status_page(
            r#"
            var lErr = "";
            var sErr = "";
            try { var x = localStorage; } catch (e) { lErr = "" + e; }
            try { var y = sessionStorage; } catch (e) { sErr = "" + e; }
            ok = lErr === "SecurityError: Storage is disabled for this origin"
                && sErr === "SecurityError: Storage is disabled for this origin";
            "#,
        );
        let allowed_check = status_page(
            r#"
            localStorage.setItem("csp_l", "ok");
            sessionStorage.setItem("csp_s", "ok");
            ok = localStorage.getItem("csp_l") === "ok"
                && sessionStorage.getItem("csp_s") === "ok";
            "#,
        );
        match path {
            "/sandbox" => (
                200,
                vec![
                    ("Content-Type", "text/html"),
                    ("Content-Security-Policy", "sandbox"),
                ],
                opaque_check,
            ),
            "/sandbox-scripts" => (
                200,
                vec![
                    ("Content-Type", "text/html"),
                    ("Content-Security-Policy", "sandbox allow-scripts"),
                ],
                opaque_check,
            ),
            "/sandbox-same-origin" => (
                200,
                vec![
                    ("Content-Type", "text/html"),
                    ("Content-Security-Policy", "sandbox allow-same-origin"),
                ],
                allowed_check,
            ),
            _ => (
                404,
                vec![("Content-Type", "text/html")],
                status_page("ok = false;"),
            ),
        }
    });

    let mut pool = TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(10));

    for path in ["/sandbox", "/sandbox-scripts"] {
        let browser = open(&format!("http://127.0.0.1:{}{path}", server.port));
        assert!(
            browser.storage_opaque(),
            "{path} must set browser.storage_opaque() = true"
        );
        let (ctx, med) = context(&browser, 1);
        assert!(ctx.storage_opaque, "{path} ctx must set storage_opaque");
        let out = pool
            .render_tab(
                1,
                &ctx,
                Some(&med),
                browser.renderer_source_html().unwrap(),
                "",
                64,
                64,
                true,
            )
            .unwrap();
        assert_green(&out.rgba_pixels, 64, path);
    }
    assert_eq!(pool.storage().local_bucket_count(), 0);
    assert_eq!(pool.storage().session_bucket_count(), 0);

    let allowed_browser = open(&format!(
        "http://127.0.0.1:{}/sandbox-same-origin",
        server.port
    ));
    assert!(!allowed_browser.storage_opaque());
    let (allowed_ctx, allowed_med) = context(&allowed_browser, 1);
    let out = pool
        .render_tab(
            1,
            &allowed_ctx,
            Some(&allowed_med),
            allowed_browser.renderer_source_html().unwrap(),
            "",
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(&out.rgba_pixels, 64, "/sandbox-same-origin");
    let origin = StorageOriginKey::from_security_context(&allowed_ctx).unwrap();
    assert_eq!(pool.storage().local_get(&origin, "csp_l"), Some("ok"));
    assert_eq!(pool.storage().session_get(1, &origin, "csp_s"), Some("ok"));
}

#[test]
fn e2e_stale_generation_clears_worker_access_cache_for_bare_and_oversized_calls() {
    let server = spawn_http_server(|_| {
        let html = r##"<!doctype html><html><head><style>
            html, body { margin: 0; padding: 0; width: 64px; height: 64px; background: #ff0000; }
            #box { width: 64px; height: 64px; background: #ff0000; }
        </style></head><body><div id="box"></div><script>
            localStorage.setItem("init", "1");
            var big = "a";
            for (var i = 0; i < 21; i = i + 1) {
                big = big + big;
            }
            document.getElementById("box").addEventListener("click", function() {
                var bareErr = "";
                var bigErr = "";
                try { var s = localStorage; } catch (e) { bareErr = "" + e; }
                try { localStorage.setItem("k", big); } catch (e) { bigErr = "" + e; }
                if (bareErr === "SecurityError: Storage is disabled for this origin"
                    && bigErr === "SecurityError: Storage is disabled for this origin") {
                    document.getElementById("box").style.background = "#00ff00";
                }
            });
        </script></body></html>"##
            .to_string();
        (200, vec![("Content-Type", "text/html")], html)
    });

    let browser = open(&format!("http://127.0.0.1:{}/", server.port));
    let (render_ctx, med) = context(&browser, 1);
    let mut pool = TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(10));
    pool.render_tab(
        1,
        &render_ctx,
        Some(&med),
        browser.renderer_source_html().unwrap(),
        "",
        64,
        64,
        true,
    )
    .unwrap();

    // Advance document_generation on the next turn without re-rendering.
    let stale_ctx = TabSecurityContext::from_document_url(
        1,
        Url::parse("http://other-origin.example/").unwrap(),
        None,
        browser.cookie_jar(),
        browser.hsts_cache(),
    )
    .with_document_generation(render_ctx.document_generation + 1);
    let out = pool
        .dispatch_input_event(
            1,
            &stale_ctx,
            Some(&med),
            RendererInputEvent::ClickAt {
                x: 16,
                y: 16,
                shift: false,
            },
            64,
            64,
            true,
        )
        .unwrap();
    assert_green(
        &out.rgba_pixels,
        64,
        "stale generation must clear cache for bare getter and oversized pre-check",
    );
    let other_key = StorageOriginKey::from_security_context(&stale_ctx).unwrap();
    assert_eq!(pool.storage().local_get(&other_key, "k"), None);
}
