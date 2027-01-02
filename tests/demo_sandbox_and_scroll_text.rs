use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use browser_engine::broker::{
    u32_pixels_to_rgba, BrokerResourceMediator, TabInputOutcome, TabRendererPool,
    TabSecurityContext,
};
use browser_engine::document::{Document, PointerState};
use browser_engine::ipc::{BrokerToRenderer, RendererInputEvent, RendererToBroker};
use browser_engine::layout::{LayoutBox, Rect};
use browser_engine::net::{DefaultLoader, MemoryLoader, Url};
use browser_engine::paint::{paint_with_scroll, Canvas};
use browser_engine::script::dom_api;
use browser_engine::Browser;

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempFileGuard(PathBuf);

impl TempFileGuard {
    fn unique(prefix: &str, ext: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("tbe_{prefix}_{pid}_{id}.{ext}"));
        let _ = fs::remove_file(&path);
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

const DEMO_FILES: &[(&str, &[u8])] = &[
    (
        "demo:///index.html",
        include_bytes!("../examples/site/index.html"),
    ),
    (
        "demo:///pages/about.html",
        include_bytes!("../examples/site/pages/about.html"),
    ),
    (
        "demo:///form.html",
        include_bytes!("../examples/site/form.html"),
    ),
    (
        "demo:///async.html",
        include_bytes!("../examples/site/async.html"),
    ),
    (
        "demo:///promise.html",
        include_bytes!("../examples/site/promise.html"),
    ),
    (
        "demo:///js/promise.js",
        include_bytes!("../examples/site/js/promise.js"),
    ),
    (
        "demo:///fetch.html",
        include_bytes!("../examples/site/fetch.html"),
    ),
    (
        "demo:///js/fetch.js",
        include_bytes!("../examples/site/js/fetch.js"),
    ),
    (
        "demo:///css/fetch.css",
        include_bytes!("../examples/site/css/fetch.css"),
    ),
    (
        "demo:///api/data.json",
        include_bytes!("../examples/site/api/data.json"),
    ),
    (
        "demo:///api/note.txt",
        include_bytes!("../examples/site/api/note.txt"),
    ),
    (
        "demo:///api/echo.json",
        include_bytes!("../examples/site/api/echo.json"),
    ),
    (
        "demo:///css/async.css",
        include_bytes!("../examples/site/css/async.css"),
    ),
    (
        "demo:///js/async.js",
        include_bytes!("../examples/site/js/async.js"),
    ),
    (
        "demo:///results.html",
        include_bytes!("../examples/site/results.html"),
    ),
    (
        "demo:///css/form.css",
        include_bytes!("../examples/site/css/form.css"),
    ),
    (
        "demo:///js/form.js",
        include_bytes!("../examples/site/js/form.js"),
    ),
    (
        "demo:///css/site.css",
        include_bytes!("../examples/site/css/site.css"),
    ),
    (
        "demo:///js/app.js",
        include_bytes!("../examples/site/js/app.js"),
    ),
    (
        "demo:///logo.png",
        include_bytes!("../examples/site/logo.png"),
    ),
    (
        "demo:///photo.jpg",
        include_bytes!("../examples/site/photo.jpg"),
    ),
    (
        "demo:///assets/icon.png",
        include_bytes!("../examples/site/assets/icon.png"),
    ),
];

fn demo_loader() -> DefaultLoader {
    let mut memory = MemoryLoader::new();
    for (url, bytes) in DEMO_FILES {
        memory.insert(url, bytes.to_vec());
    }
    DefaultLoader::new().with_memory(memory)
}

fn worker_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_renderer_worker"))
}

fn browser_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_browser_engine"))
}

fn parse_ppm_p6(bytes: &[u8]) -> (usize, usize, &[u8]) {
    assert!(bytes.starts_with(b"P6\n"), "expected PPM P6 header");
    let after_magic = &bytes[3..];
    let nl1 = after_magic
        .iter()
        .position(|&b| b == b'\n')
        .expect("dimensions newline");
    let dims = std::str::from_utf8(&after_magic[..nl1]).expect("utf8 dims");
    let (w_str, h_str) = dims.split_once(' ').expect("width height");
    let w: usize = w_str.parse().expect("width");
    let h: usize = h_str.parse().expect("height");
    let rest = &after_magic[nl1 + 1..];
    assert!(rest.starts_with(b"255\n"), "expected maxval 255");
    let pixels = &rest[4..];
    assert_eq!(pixels.len(), w * h * 3, "unexpected PPM pixel length");
    (w, h, pixels)
}

fn rgb_at(pixels: &[u8], width: usize, x: usize, y: usize) -> [u8; 3] {
    let idx = (y * width + x) * 3;
    [pixels[idx], pixels[idx + 1], pixels[idx + 2]]
}

fn rgba_to_rgb(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
    for px in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&[px[0], px[1], px[2]]);
    }
    rgb
}

fn canvas_to_rgba(canvas: &Canvas) -> Vec<u8> {
    u32_pixels_to_rgba(&canvas.to_u32_buffer())
}

fn find_box<'a>(lb: &'a LayoutBox<'a>, pred: &impl Fn(&LayoutBox<'a>) -> bool) -> Option<Rect> {
    if pred(lb) {
        return Some(lb.dimensions.content);
    }
    for child in &lb.children {
        if let Some(rect) = find_box(child, pred) {
            return Some(rect);
        }
    }
    None
}

fn find_border_boxes<'a>(
    lb: &'a LayoutBox<'a>,
    pred: &impl Fn(&LayoutBox<'a>) -> bool,
    out: &mut Vec<Rect>,
) {
    if pred(lb) {
        out.push(lb.dimensions.border_box());
    }
    for child in &lb.children {
        find_border_boxes(child, pred, out);
    }
}

fn find_img_content_boxes<'a>(lb: &'a LayoutBox<'a>, out: &mut Vec<(String, Rect)>) {
    if let Some(el) = lb.styled_node().and_then(|s| s.node.as_element()) {
        if el.tag_name == "img" {
            let src = el.get_attr("src").unwrap_or("").to_string();
            out.push((src, lb.dimensions.content));
        }
    }
    for child in &lb.children {
        find_img_content_boxes(child, out);
    }
}

fn rect_has_non_color(
    pixels: &[u8],
    width: usize,
    height: usize,
    rect: Rect,
    bg: [u8; 3],
    tolerance: u8,
) -> usize {
    let x0 = rect.x.max(0.0).floor() as usize;
    let y0 = rect.y.max(0.0).floor() as usize;
    let x1 = (rect.x + rect.width).ceil().min(width as f32).max(0.0) as usize;
    let y1 = (rect.y + rect.height).ceil().min(height as f32).max(0.0) as usize;
    let mut count = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let px = rgb_at(pixels, width, x, y);
            if px[0].abs_diff(bg[0]) > tolerance
                || px[1].abs_diff(bg[1]) > tolerance
                || px[2].abs_diff(bg[2]) > tolerance
            {
                count += 1;
            }
        }
    }
    count
}

fn count_dark_pixels(pixels: &[u8], width: usize, height: usize, rect: Rect) -> usize {
    let x0 = rect.x.max(0.0).floor() as usize;
    let y0 = rect.y.max(0.0).floor() as usize;
    let x1 = (rect.x + rect.width).ceil().min(width as f32).max(0.0) as usize;
    let y1 = (rect.y + rect.height).ceil().min(height as f32).max(0.0) as usize;
    let mut count = 0;
    for y in y0..y1 {
        for x in x0..x1 {
            let px = rgb_at(pixels, width, x, y);
            if px[0] < 140 && px[1] < 140 && px[2] < 140 {
                count += 1;
            }
        }
    }
    count
}

fn assert_pixels_eq(actual: &[u8], expected: &[u8], width: usize, bpp: usize, label: &str) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "{label}: buffer length mismatch (actual={}, expected={})",
        actual.len(),
        expected.len()
    );
    if actual == expected {
        return;
    }
    let mut diff_pixels = 0usize;
    let mut first: Option<(usize, usize, Vec<u8>, Vec<u8>)> = None;
    for (idx, (a, e)) in actual
        .chunks_exact(bpp)
        .zip(expected.chunks_exact(bpp))
        .enumerate()
    {
        if a != e {
            diff_pixels += 1;
            if first.is_none() {
                first = Some((idx % width, idx / width, a.to_vec(), e.to_vec()));
            }
        }
    }
    let (x, y, a_px, e_px) = first.unwrap();
    panic!(
        "{label}: {diff_pixels} pixel(s) differ; first at ({x}, {y}) actual={a_px:?} expected={e_px:?}"
    );
}

fn is_red(px: [u8; 3]) -> bool {
    px[0] > 180 && px[1] < 80 && px[2] < 80
}

fn is_blue(px: [u8; 3]) -> bool {
    px[2] > 180 && px[0] < 80 && px[1] < 80
}

#[test]
fn sandboxed_demo_index_renders_css_images_js_and_missing_fallback() {
    // Ensure Cargo builds renderer_worker alongside browser_engine.
    let worker = worker_bin();
    assert!(worker.is_file(), "renderer_worker binary must exist");

    let inproc_ppm = TempFileGuard::unique("demo_inproc", "ppm");
    let sbx_ppm = TempFileGuard::unique("demo_sbx", "ppm");
    let explicit_ppm = TempFileGuard::unique("demo_sbx_explicit", "ppm");

    let inproc_status = Command::new(browser_bin())
        .args([
            "--size",
            "1280x800",
            "--screenshot",
            inproc_ppm.path().to_str().unwrap(),
            "--quiet",
        ])
        .output()
        .expect("run in-process browser_engine");
    assert!(
        inproc_status.status.success(),
        "in-process CLI failed: {}",
        String::from_utf8_lossy(&inproc_status.stderr)
    );

    let sbx_status = Command::new(browser_bin())
        .args([
            "--sandboxed-renderer",
            "--size",
            "1280x800",
            "--screenshot",
            sbx_ppm.path().to_str().unwrap(),
            "--quiet",
        ])
        .output()
        .expect("run sandboxed default browser_engine");
    assert!(
        sbx_status.status.success(),
        "sandboxed default CLI failed: {}",
        String::from_utf8_lossy(&sbx_status.stderr)
    );

    let explicit_status = Command::new(browser_bin())
        .args([
            "--sandboxed-renderer",
            "demo:///index.html",
            "--size",
            "1280x800",
            "--screenshot",
            explicit_ppm.path().to_str().unwrap(),
            "--quiet",
        ])
        .output()
        .expect("run sandboxed explicit demo:///index.html browser_engine");
    assert!(
        explicit_status.status.success(),
        "sandboxed explicit demo:///index.html CLI failed: {}",
        String::from_utf8_lossy(&explicit_status.stderr)
    );

    let inproc_bytes = fs::read(inproc_ppm.path()).expect("read in-process ppm");
    let sbx_bytes = fs::read(sbx_ppm.path()).expect("read sandboxed ppm");
    let explicit_bytes = fs::read(explicit_ppm.path()).expect("read explicit sandboxed ppm");

    let (w, h, inproc_px) = parse_ppm_p6(&inproc_bytes);
    let (sw, sh, sbx_px) = parse_ppm_p6(&sbx_bytes);
    let (ew, eh, explicit_px) = parse_ppm_p6(&explicit_bytes);
    assert_eq!((w, h), (1280, 800));
    assert_eq!((sw, sh), (1280, 800));
    assert_eq!((ew, eh), (1280, 800));
    assert_pixels_eq(
        sbx_px,
        inproc_px,
        w,
        3,
        "sandboxed default demo:// render must match in-process pixels",
    );
    assert_pixels_eq(
        explicit_px,
        inproc_px,
        w,
        3,
        "sandboxed explicit demo:///index.html render must match in-process pixels",
    );

    // Dark navy masthead gradient from external css/site.css (#1a2a3a -> #2c3e50).
    let masthead = rgb_at(sbx_px, w, 10, 10);
    assert!(
        masthead[0] < 40 && masthead[1] < 60 && masthead[2] < 80,
        "expected dark navy masthead from css/site.css at (10,10), got {masthead:?}"
    );

    // Inspect each <img> box using the real demo layout.
    let url = Url::parse("demo:///index.html").unwrap();
    let reference = Browser::open(Box::new(demo_loader()), &url).unwrap();
    let styled = reference
        .document()
        .style_tree(w as f32, &PointerState::default());
    let layout = reference.document().layout(&styled, w as f32);
    let mut imgs = Vec::new();
    find_img_content_boxes(&layout, &mut imgs);
    assert!(
        imgs.len() >= 5,
        "expected at least 5 <img> elements in demo:///index.html, got {}",
        imgs.len()
    );

    let placeholder_bg = [224, 231, 239];
    for (src, rect) in &imgs {
        let non_placeholder = rect_has_non_color(sbx_px, w, h, *rect, placeholder_bg, 8);
        if src.contains("missing.png") {
            let corner = rgb_at(sbx_px, w, (rect.x + 2.0) as usize, (rect.y + 2.0) as usize);
            assert_eq!(
                corner, placeholder_bg,
                "missing.png should still show placeholder gray background, got {corner:?}"
            );
            let dark_alt = count_dark_pixels(sbx_px, w, h, *rect);
            assert!(
                dark_alt > 10,
                "missing.png should still render alt-text fallback, got {dark_alt} dark pixels"
            );
        } else {
            assert!(
                non_placeholder > 500,
                "non-missing image {src} must render actual pixels in sandboxed mode, got {non_placeholder} non-placeholder pixels in {rect:?}"
            );
        }
    }

    // Verify external js/app.js executed and handles clicks in sandboxed mode.
    let counter_rect = find_box(&layout, &|lb| {
        lb.styled_node()
            .and_then(|s| s.node.as_element())
            .is_some_and(|e| e.get_attr("id") == Some("counter"))
    })
    .expect("#counter button box");
    let cx = (counter_rect.x + counter_rect.width / 2.0).round() as i32;
    let cy = (counter_rect.y + counter_rect.height / 2.0).round() as i32;
    let sample_x = (counter_rect.x + 2.0).round() as usize;
    let sample_y = (counter_rect.y + 2.0).round() as usize;

    let sandboxed = Browser::open_sandboxed(Box::new(demo_loader()), &url).unwrap();
    let source = sandboxed.renderer_source_html().expect("source HTML");
    let ctx = TabSecurityContext::from_document_url(
        1,
        sandboxed.url().clone(),
        Some(sandboxed.site()),
        sandboxed.cookie_jar(),
        sandboxed.hsts_cache(),
    );
    let mediator = BrokerResourceMediator::new(sandboxed.loader_arc());
    let mut pool = TabRendererPool::new(worker, 1).with_timeout(Duration::from_secs(10));
    let before = pool
        .render_tab(1, &ctx, Some(&mediator), source, "", 1280, 800, true)
        .expect("initial sandboxed demo render");
    let before_rgb = rgba_to_rgb(&before.rgba_pixels);
    let before_btn = rgb_at(&before_rgb, 1280, sample_x, sample_y);
    assert_eq!(
        before_btn,
        [52, 152, 219],
        "expected initial #counter background #3498db set by js/app.js, got {before_btn:?}"
    );

    let after = match pool
        .dispatch_input_event_with_action(
            1,
            &ctx,
            Some(&mediator),
            RendererInputEvent::ClickAt {
                x: cx,
                y: cy,
                shift: false,
            },
            1280,
            800,
            true,
        )
        .expect("click #counter in sandboxed renderer")
    {
        TabInputOutcome::Rendered(outcome) => outcome,
        other => panic!("expected Rendered after clicking #counter, got {other:?}"),
    };
    let after_rgb = rgba_to_rgb(&after.rgba_pixels);
    let after_btn = rgb_at(&after_rgb, 1280, sample_x, sample_y);
    assert_eq!(
        after_btn,
        [39, 174, 96],
        "expected clicked #counter background #27ae60 toggled by js/app.js, got {after_btn:?}"
    );
}

#[test]
fn demo_scheme_cannot_escape_to_host_files_or_be_loaded_by_untrusted_origins() {
    let secret = TempFileGuard::unique("demo_escape_secret", "txt");
    let secret_marker = "TOP_SECRET_DEMO_ESCAPE_CANARY_987654321";
    fs::write(secret.path(), secret_marker).expect("write secret canary");
    let secret_file_url = Url::from_file_path(secret.path());

    // 1. A demo:///index.html document must never be allowed to load file:// resources.
    let demo_url = Url::parse("demo:///index.html").unwrap();
    let demo_browser = Browser::open_sandboxed(Box::new(demo_loader()), &demo_url).unwrap();
    let demo_ctx = TabSecurityContext::from_document_url(
        1,
        demo_browser.url().clone(),
        Some(demo_browser.site()),
        demo_browser.cookie_jar(),
        demo_browser.hsts_cache(),
    );
    let demo_mediator = BrokerResourceMediator::new(demo_browser.loader_arc());

    for mode in ["no-cors", "cors", "same-origin"] {
        let req = RendererToBroker::RequestSubresource {
            tab_id: 1,
            request_id: 10,
            url: secret_file_url.to_string(),
            destination: "image".into(),
            mode: mode.into(),
            integrity: None,
            extra_headers: Vec::new(),
        };
        let reply = demo_mediator.handle_subresource_request(1, &demo_ctx, &req);
        assert!(
            matches!(reply, BrokerToRenderer::SubresourceDenied { .. }),
            "demo:// must not load host file:// in mode={mode}: {reply:?}"
        );
    }

    // 2. Path traversal under demo:// must never return host file bytes.
    for traversal in [
        "demo:///../../Cargo.toml",
        "demo:///../Cargo.toml",
        "demo:///../../../../etc/passwd",
        "demo:///..%2fCargo.toml",
    ] {
        let req = RendererToBroker::RequestSubresource {
            tab_id: 1,
            request_id: 11,
            url: traversal.into(),
            destination: "empty".into(),
            mode: "no-cors".into(),
            integrity: None,
            extra_headers: Vec::new(),
        };
        let reply = demo_mediator.handle_subresource_request(1, &demo_ctx, &req);
        match reply {
            BrokerToRenderer::SubresourceDenied { .. } => {}
            BrokerToRenderer::SubresourceResponse { status, body, .. } => {
                assert_eq!(status, 404, "traversal {traversal} must not succeed");
                let text = String::from_utf8_lossy(&body);
                assert!(
                    !text.contains("[package]") && !text.contains("root:"),
                    "traversal {traversal} leaked host bytes"
                );
            }
            other => panic!("unexpected reply for {traversal}: {other:?}"),
        }
    }

    // 3. file://, http://, and https:// documents must be denied demo:// subresources.
    let host_doc_file = TempFileGuard::unique("untrusted_host_doc", "html");
    fs::write(host_doc_file.path(), "<p>local file</p>").expect("write host html");
    let host_file_url = Url::from_file_path(host_doc_file.path());

    for doc_url in [
        host_file_url,
        Url::parse("http://evil.test/index.html").unwrap(),
        Url::parse("https://evil.test/index.html").unwrap(),
    ] {
        let mut mem = MemoryLoader::new();
        for (url, bytes) in DEMO_FILES {
            mem.insert(url, bytes.to_vec());
        }
        if doc_url.scheme() != "file" {
            mem.insert(doc_url.to_string(), "<p>untrusted</p>");
        }
        let browser =
            Browser::open_sandboxed(Box::new(DefaultLoader::new().with_memory(mem)), &doc_url)
                .expect("open untrusted doc");
        let ctx = TabSecurityContext::from_document_url(
            2,
            browser.url().clone(),
            Some(browser.site()),
            browser.cookie_jar(),
            browser.hsts_cache(),
        );
        let mediator = BrokerResourceMediator::new(browser.loader_arc());
        for target in [
            "demo:///index.html",
            "demo:///css/site.css",
            "demo:///js/app.js",
            "demo:///logo.png",
        ] {
            let req = RendererToBroker::RequestSubresource {
                tab_id: 2,
                request_id: 20,
                url: target.into(),
                destination: "empty".into(),
                mode: "no-cors".into(),
                integrity: None,
                extra_headers: Vec::new(),
            };
            let reply = mediator.handle_subresource_request(2, &ctx, &req);
            assert!(
                matches!(reply, BrokerToRenderer::SubresourceDenied { .. }),
                "{doc_url} must be denied access to {target}: {reply:?}"
            );
        }
    }

    // 4. CLI invocation with traversal demo:// URL must fail and write no host bytes.
    let out = TempFileGuard::unique("demo_traversal_out", "ppm");
    let output = Command::new(browser_bin())
        .args([
            "--sandboxed-renderer",
            "demo:///../../Cargo.toml",
            "--screenshot",
            out.path().to_str().unwrap(),
            "--quiet",
        ])
        .output()
        .expect("run traversal CLI");
    assert!(
        !output.status.success(),
        "demo:///../../Cargo.toml must fail to load"
    );
    assert!(
        !out.path().exists(),
        "traversal CLI run must not write screenshot output"
    );
}

#[test]
fn scrolled_viewport_moves_text_in_lockstep_and_clips_cleanly() {
    // 1. Multi-section synthetic page covering normal text, underline,
    //    strikethrough, text-shadow, list marker, and scrolled-in lower card.
    let html = concat!(
        "<!DOCTYPE html><html><head><style>",
        "body { margin: 0; background: #ffffff; }",
        ".top { height: 150px; background: #ffffff; color: #ff0000; font-size: 28px; ",
        "text-decoration: underline line-through; text-shadow: 2px 2px #ff0000; }",
        ".spacer { height: 250px; }",
        ".lower { height: 160px; width: 600px; padding-left: 160px; ",
        "background: #eef2f6; border: 2px solid #24405c; color: #0000ff; font-size: 28px; }",
        "</style></head><body>",
        "<section class='top'><ul><li>TOP RED TEXT</li></ul></section>",
        "<div class='spacer'></div>",
        "<section class='lower'><p>LOWER BLUE</p></section>",
        "</body></html>"
    );
    let page_url = Url::parse("demo:///scroll.html").unwrap();
    let mut mem = MemoryLoader::new();
    mem.insert("demo:///scroll.html", html);
    let loader = DefaultLoader::new().with_memory(mem);

    let doc = Document::from_html(html, &page_url, &loader);
    let c0 = doc.render(400, 300, 0.0, &PointerState::default());
    let (red_0, blue_0) = count_red_blue(&c0.pixels);
    assert!(
        red_0 > 40,
        "expected red top text pixels at scroll_y=0, got {red_0}"
    );
    assert_eq!(
        blue_0, 0,
        "expected zero blue lower text pixels at scroll_y=0, got {blue_0}"
    );

    let c_scrolled = doc.render(400, 300, 350.0, &PointerState::default());
    let (red_s, blue_s) = count_red_blue(&c_scrolled.pixels);
    assert_eq!(
        red_s, 0,
        "top red text (plus shadow/decorations/marker) must scroll out completely at scroll_y=350, got {red_s} ghost pixels"
    );
    assert!(
        blue_s > 20,
        "lower blue text must paint inside the scrolled-in card at scroll_y=350, got {blue_s} pixels"
    );

    // Horizontal scroll moves text X in lockstep.
    let styled = doc.style_tree(400.0, &PointerState::default());
    let layout = doc.layout(&styled, 400.0);
    let cx_unscrolled = blue_centroid_x(&paint_with_scroll(&layout, 400, 300, 0.0, 350.0));
    let cx_scrolled_x = blue_centroid_x(&paint_with_scroll(&layout, 400, 300, 120.0, 350.0));
    let shift = cx_unscrolled - cx_scrolled_x;
    assert!(
        (shift - 120.0).abs() < 2.0,
        "expected horizontal scroll_x=120 to shift text left by ~120px, got {shift:.2} (from {cx_unscrolled:.2} to {cx_scrolled_x:.2})"
    );

    // Sandboxed renderer matches in-process pixel-for-pixel before and after scroll.
    let sandboxed = Browser::open_sandboxed(Box::new(loader), &page_url).unwrap();
    let source = sandboxed.renderer_source_html().expect("source html");
    let ctx = TabSecurityContext::from_document_url(
        1,
        sandboxed.url().clone(),
        Some(sandboxed.site()),
        sandboxed.cookie_jar(),
        sandboxed.hsts_cache(),
    );
    let mediator = BrokerResourceMediator::new(sandboxed.loader_arc());
    let mut pool = TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(10));
    let sbx0 = pool
        .render_tab(1, &ctx, Some(&mediator), source, "", 400, 300, true)
        .expect("sandboxed scroll initial render");
    assert_pixels_eq(
        &sbx0.rgba_pixels,
        &canvas_to_rgba(&c0),
        400,
        4,
        "sandboxed initial scroll frame must match in-process",
    );
    let sbx_scrolled = pool
        .dispatch_input_event(
            1,
            &ctx,
            Some(&mediator),
            RendererInputEvent::Scroll { delta_y: 350 },
            400,
            300,
            true,
        )
        .expect("sandboxed scroll event");
    assert_pixels_eq(
        &sbx_scrolled.rgba_pixels,
        &canvas_to_rgba(&c_scrolled),
        400,
        4,
        "sandboxed scrolled frame must match in-process",
    );
    let sbx_scrolled_rgb = rgba_to_rgb(&sbx_scrolled.rgba_pixels);
    let (sbx_red, sbx_blue) = count_red_blue(&sbx_scrolled_rgb);
    assert_eq!(
        sbx_red, 0,
        "sandboxed top red text must not ghost when scrolled"
    );
    assert!(
        sbx_blue > 20,
        "sandboxed lower blue text must appear when scrolled"
    );

    // 2. Real demo:///index.html scrolled down (1280x800, scroll_y=500).
    let demo_url = Url::parse("demo:///index.html").unwrap();
    let demo_ref = Browser::open(Box::new(demo_loader()), &demo_url).unwrap();
    let demo_scrolled = demo_ref.render(1280, 800, 500.0, &PointerState::default());

    let demo_sbx = Browser::open_sandboxed(Box::new(demo_loader()), &demo_url).unwrap();
    let demo_src = demo_sbx.renderer_source_html().expect("demo source");
    let demo_ctx = TabSecurityContext::from_document_url(
        2,
        demo_sbx.url().clone(),
        Some(demo_sbx.site()),
        demo_sbx.cookie_jar(),
        demo_sbx.hsts_cache(),
    );
    let demo_med = BrokerResourceMediator::new(demo_sbx.loader_arc());
    let mut demo_pool = TabRendererPool::new(worker_bin(), 1).with_timeout(Duration::from_secs(10));
    let _ = demo_pool
        .render_tab(2, &demo_ctx, Some(&demo_med), demo_src, "", 1280, 800, true)
        .expect("sandboxed demo initial render");
    let demo_sbx_scrolled = demo_pool
        .dispatch_input_event(
            2,
            &demo_ctx,
            Some(&demo_med),
            RendererInputEvent::Scroll { delta_y: 500 },
            1280,
            800,
            true,
        )
        .expect("sandboxed demo scroll render");
    assert_pixels_eq(
        &demo_sbx_scrolled.rgba_pixels,
        &canvas_to_rgba(&demo_scrolled),
        1280,
        4,
        "sandboxed scrolled demo:///index.html must match in-process",
    );

    let demo_styled = demo_ref
        .document()
        .style_tree(1280.0, &PointerState::default());
    let demo_layout = demo_ref.document().layout(&demo_styled, 1280.0);
    let mut cell_boxes = Vec::new();
    find_border_boxes(
        &demo_layout,
        &|lb| {
            lb.styled_node()
                .and_then(|s| s.node.as_element())
                .is_some_and(|e| {
                    e.tag_name == "td"
                        || e.get_attr("class")
                            .is_some_and(|c| c.split_whitespace().any(|tok| tok == "cell"))
                })
        },
        &mut cell_boxes,
    );
    assert!(
        !cell_boxes.is_empty(),
        "expected .grid .cell and td boxes in demo:///index.html"
    );
    let mut checked_cells = 0;
    for rect in cell_boxes {
        let scrolled_rect = Rect {
            x: rect.x,
            y: rect.y - 500.0,
            width: rect.width,
            height: rect.height,
        };
        if rect.y > 700.0
            && scrolled_rect.y >= 0.0
            && scrolled_rect.y + scrolled_rect.height <= 800.0
        {
            let dark = count_dark_pixels(&demo_scrolled.pixels, 1280, 800, scrolled_rect);
            assert!(
                dark > 10,
                "scrolled-in cell/td at {scrolled_rect:?} (unscrolled {rect:?}) must contain text pixels, got {dark}"
            );
            checked_cells += 1;
        }
    }
    assert!(
        checked_cells >= 2,
        "expected at least 2 scrolled-in cell/td boxes from below unscrolled fold, checked {checked_cells}"
    );

    // 3. Scrolled hit-testing and caret placement use document coordinates (y + scroll_y).
    let input_html = concat!(
        "<!DOCTYPE html><html><head><style>",
        "body { margin: 0; }",
        ".spacer { height: 420px; }",
        "input { width: 200px; height: 28px; font-size: 16px; }",
        "</style></head><body>",
        "<div class='spacer'></div>",
        "<input id='below' value='hello world'>",
        "</body></html>"
    );
    let input_url = Url::parse("demo:///input.html").unwrap();
    let mut input_mem = MemoryLoader::new();
    input_mem.insert("demo:///input.html", input_html);
    let mut input_doc = Document::from_html(
        input_html,
        &input_url,
        &DefaultLoader::new().with_memory(input_mem),
    );
    let input_styled = input_doc.style_tree(400.0, &PointerState::default());
    let input_layout = input_doc.layout(&input_styled, 400.0);
    let input_rect = find_box(&input_layout, &|lb| {
        lb.styled_node()
            .and_then(|s| s.node.as_element())
            .is_some_and(|e| e.get_attr("id") == Some("below"))
    })
    .expect("#below input box");
    let scroll_y = 350.0;
    let viewport_y = input_rect.y + input_rect.height / 2.0 - scroll_y;
    let doc_y = viewport_y + scroll_y;
    let click_x = input_rect.x + 40.0;
    let hit = input_doc
        .hit_test(click_x, doc_y, 400.0)
        .expect("should hit #below using scrolled document coordinates");
    let node = dom_api::node_at(&input_doc.dom, &hit).unwrap();
    assert_eq!(
        node.as_element().and_then(|e| e.get_attr("id")),
        Some("below")
    );
    input_doc.place_caret_from_point(&hit, click_x, doc_y, 400.0, false);
    let caret = dom_api::node_at(&input_doc.dom, &hit)
        .unwrap()
        .as_element()
        .unwrap()
        .caret();
    assert!(
        (2..=9).contains(&caret),
        "expected caret inside 'hello world' at offset 40px, got {caret}"
    );
}

fn count_red_blue(rgb: &[u8]) -> (usize, usize) {
    let mut red = 0;
    let mut blue = 0;
    for chunk in rgb.chunks_exact(3) {
        let px = [chunk[0], chunk[1], chunk[2]];
        if is_red(px) {
            red += 1;
        } else if is_blue(px) {
            blue += 1;
        }
    }
    (red, blue)
}

fn blue_centroid_x(canvas: &Canvas) -> f32 {
    let mut sum_x = 0.0f64;
    let mut count = 0usize;
    for y in 0..canvas.height {
        for x in 0..canvas.width {
            if is_blue(rgb_at(&canvas.pixels, canvas.width, x, y)) {
                sum_x += x as f64;
                count += 1;
            }
        }
    }
    assert!(count > 0, "expected blue pixels when computing centroid");
    (sum_x / count as f64) as f32
}
