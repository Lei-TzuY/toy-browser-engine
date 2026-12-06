use std::time::Duration;

use browser_engine::broker::{
    u32_pixels_to_rgba, BrokerResourceMediator, TabRendererPool, TabSecurityContext,
};
use browser_engine::document::PointerState;
use browser_engine::net::{DefaultLoader, MemoryLoader, Url};
use browser_engine::Browser;

fn page_loader() -> DefaultLoader {
    let mut memory = MemoryLoader::new();
    memory.insert(
        "demo:///index.html",
        concat!(
            "<html><head><title>Broker-to-Renderer</title>",
            "<link rel='stylesheet' href='css/site.css'>",
            "</head><body><p id='status'>before</p>",
            "<script src='js/app.js'></script>",
            "<img src='images/pixel.ppm'>",
            "</body></html>"
        ),
    );
    memory.insert(
        "demo:///css/site.css",
        "body{margin:0;background:#123456;color:#ffffff}p{font-size:24px}",
    );
    memory.insert(
        "demo:///js/app.js",
        "document.getElementById('status').textContent = 'renderer script executed';",
    );
    memory.insert(
        "demo:///images/pixel.ppm",
        b"P6\n1 1\n255\n\xff\x00\x00".to_vec(),
    );
    DefaultLoader::new().with_memory(memory)
}

#[test]
fn confined_renderer_owns_full_document_and_matches_reference_pixels() {
    let url = Url::parse("demo:///index.html").unwrap();

    // Reference path: existing trusted in-process Browser implementation.
    let reference = Browser::open(Box::new(page_loader()), &url).unwrap();
    let reference_pixels = reference
        .document()
        .render(800, 600, 0.0, &PointerState::default())
        .to_u32_buffer();
    let reference_rgba = u32_pixels_to_rgba(&reference_pixels);

    // Confined path: the Broker fetches only the top-level bytes and retains
    // an empty shadow Document. The actual page must be parsed and executed
    // by the OS-confined renderer_worker.
    let sandboxed = Browser::open_sandboxed(Box::new(page_loader()), &url).unwrap();
    let source = sandboxed
        .renderer_source_html()
        .expect("source HTML retained");
    assert!(
        source.contains("js/app.js"),
        "original external script must be forwarded"
    );
    let broker_shadow = browser_engine::script::dom_api::outer_html(&sandboxed.document().dom);
    assert!(
        !broker_shadow.contains("<script"),
        "page script nodes must not be parsed into the Broker Document"
    );

    let context = TabSecurityContext::from_document_url(
        1,
        sandboxed.url().clone(),
        Some(sandboxed.site()),
        sandboxed.cookie_jar(),
        sandboxed.hsts_cache(),
    );
    let mediator = BrokerResourceMediator::new(sandboxed.loader_arc());
    let worker = std::path::PathBuf::from(env!("CARGO_BIN_EXE_renderer_worker"));
    let mut pool = TabRendererPool::new(worker, 1).with_timeout(Duration::from_secs(10));
    let outcome = pool
        .render_tab(1, &context, Some(&mediator), source, "", 800, 600, true)
        .expect("confined Renderer should load and paint the full page");

    assert!(
        pool.confinement(1).is_some_and(|report| report.confined),
        "the worker must complete its OS confinement handshake"
    );
    assert_eq!(
        outcome.rgba_pixels, reference_rgba,
        "confined HTML/DOM/JS/CSS/image pipeline must match the trusted reference pixels"
    );
}

#[test]
fn sandboxed_renderer_window_combination_fails_closed() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_browser_engine"))
        .args(["--sandboxed-renderer", "--window", "--quiet"])
        .output()
        .expect("browser_engine binary should start");

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("headless rendering only"),
        "unexpected fail-closed diagnostic: {stderr}"
    );
}
