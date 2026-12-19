//! Asynchronous non-blocking navigation & error preservation tests (M3).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use browser_engine::async_nav::AsyncNavOutcome;
use browser_engine::browser::Browser;
use browser_engine::net::{LoadError, MemoryLoader, Url};

#[test]
fn async_navigation_does_not_block_ui_loop_during_slow_server() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            thread::sleep(Duration::from_millis(380));
            let body = "<!doctype html><title>Loaded Slow</title><p>ok</p>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let mut initial = MemoryLoader::new();
    initial.insert("demo:///home.html", "<title>Home</title><p>start</p>");
    let mut browser = Browser::open(
        Box::new(browser_engine::net::DefaultLoader::new().with_memory(initial)),
        &Url::parse("demo:///home.html").unwrap(),
    )
    .unwrap();

    let slow_url = Url::parse(&format!("http://127.0.0.1:{port}/slow")).unwrap();
    let t0 = Instant::now();
    let mut state = browser
        .begin_async_navigate(&slow_url, 1)
        .unwrap()
        .expect("network nav must be pending");
    let dispatch_ms = t0.elapsed();
    assert!(
        dispatch_ms < Duration::from_millis(80),
        "begin_async_navigate must return without blocking UI: {dispatch_ms:?}"
    );

    // Simulate 60 Hz GUI frames ticking & polling while server sleeps 380ms.
    let mut frames = 0usize;
    let mut committed = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        frames += 1;
        match browser.poll_async_navigate(&mut state) {
            AsyncNavOutcome::Pending => {
                // Previous document remains intact & safe during in-flight load.
                assert_eq!(browser.url().to_string(), "demo:///home.html");
                browser.tick();
                thread::sleep(Duration::from_millis(16));
            }
            AsyncNavOutcome::Committed(u) => {
                committed = Some(u);
                break;
            }
            AsyncNavOutcome::Failed { url, error } => {
                panic!("unexpected failure at {url}: {error}");
            }
        }
    }

    assert!(
        frames >= 10,
        "UI loop should remain unblocked across >= 10 frames while slow server sleeps (got {frames})"
    );
    assert_eq!(committed.unwrap().to_string(), slow_url.to_string());
    assert_eq!(browser.document().title().as_deref(), Some("Loaded Slow"));
    let _ = server.join();
}

#[test]
fn stale_async_navigation_is_superseded_cleanly() {
    // Slow listener that stalls before responding
    let slow_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let slow_port = slow_listener.local_addr().unwrap().port();
    let _slow_srv = thread::spawn(move || {
        if let Ok((mut stream, _)) = slow_listener.accept() {
            thread::sleep(Duration::from_millis(350));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 18\r\nConnection: close\r\n\r\n<title>Stale</title>");
        }
    });

    // Fast listener
    let fast_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fast_port = fast_listener.local_addr().unwrap().port();
    let _fast_srv = thread::spawn(move || {
        if let Ok((mut stream, _)) = fast_listener.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 21\r\nConnection: close\r\n\r\n<title>Winner</title>");
        }
    });

    let mut mem = MemoryLoader::new();
    mem.insert("demo:///init.html", "<title>Init</title>");
    let mut browser = Browser::open(
        Box::new(browser_engine::net::DefaultLoader::new().with_memory(mem)),
        &Url::parse("demo:///init.html").unwrap(),
    )
    .unwrap();

    let slow_state = browser
        .begin_async_navigate(
            &Url::parse(&format!("http://127.0.0.1:{slow_port}/")).unwrap(),
            1,
        )
        .unwrap()
        .unwrap();
    // Supersede by dropping slow_state and starting fast navigation
    drop(slow_state);
    let mut fast_state = browser
        .begin_async_navigate(
            &Url::parse(&format!("http://127.0.0.1:{fast_port}/")).unwrap(),
            2,
        )
        .unwrap()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut committed = false;
    while Instant::now() < deadline {
        if let AsyncNavOutcome::Committed(_) = browser.poll_async_navigate(&mut fast_state) {
            committed = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(committed);
    assert_eq!(browser.document().title().as_deref(), Some("Winner"));
}

#[test]
fn async_navigation_preserves_http_404_and_unavailable_endpoint_errors() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port_404 = listener.local_addr().unwrap().port();
    let srv = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
            );
        }
    });

    // Bind without accept/listen dropped? Keep bound socket that never listens (U23 model)
    // Note on Windows TcpListener::bind actually puts socket into listen state unless raw socket used;
    // picking an unbound closed port or dropping listener models refused connection cleanly.
    let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = closed_listener.local_addr().unwrap().port();
    drop(closed_listener);

    let mut mem = MemoryLoader::new();
    mem.insert("demo:///keep.html", "<title>KeepMe</title>");
    let mut browser = Browser::open(
        Box::new(browser_engine::net::DefaultLoader::new().with_memory(mem)),
        &Url::parse("demo:///keep.html").unwrap(),
    )
    .unwrap();

    // U22 HTTP 404 async
    let url_404 = Url::parse(&format!("http://127.0.0.1:{port_404}/missing")).unwrap();
    let mut s1 = browser.begin_async_navigate(&url_404, 1).unwrap().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut err_404 = None;
    while Instant::now() < deadline {
        if let AsyncNavOutcome::Failed { error, .. } = browser.poll_async_navigate(&mut s1) {
            err_404 = Some(error);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(
        err_404,
        Some(LoadError::HttpStatus { status: 404, .. })
    ));
    assert_eq!(browser.document().title().as_deref(), Some("KeepMe"));

    // U23 refused connection async
    let url_closed = Url::parse(&format!("http://127.0.0.1:{closed_port}/down")).unwrap();
    let mut s2 = browser
        .begin_async_navigate(&url_closed, 2)
        .unwrap()
        .unwrap();
    let deadline2 = Instant::now() + Duration::from_secs(5);
    let mut err_closed = None;
    while Instant::now() < deadline2 {
        if let AsyncNavOutcome::Failed { error, .. } = browser.poll_async_navigate(&mut s2) {
            err_closed = Some(error);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(err_closed, Some(LoadError::Io { .. })));
    assert_eq!(browser.document().title().as_deref(), Some("KeepMe"));
    let _ = srv.join();
}
