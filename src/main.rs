// ============================================================
//  main.rs  —  Browser Engine Toy CLI
// ============================================================
//
//  A thin shell around the engine: parse arguments, open a `Browser`, then
//  either dump the trees and write a PPM, or drive an interactive window.
//  Everything else — loading, parsing, styling, layout, paint, navigation —
//  lives in the library.

use std::{
    collections::HashMap,
    env, fs, process,
    time::{Duration, Instant},
};

use browser_engine::{
    broker::{
        rgba_to_u32_pixels, BrokerResourceMediator, TabInputOutcome, TabRenderOutcome,
        TabRendererPool, TabSecurityContext,
    },
    browser::Browser,
    css::parser::Color,
    document::PointerState,
    dom::NodeType,
    ipc::RendererInputEvent,
    layout::{BoxType, LayoutBox},
    net::{url_from_argument, DefaultLoader, LoadError, Url},
    paint::Canvas,
};
use minifb::{CursorStyle, Key, ScaleMode, Window, WindowOptions};

mod clipboard;
mod demo;
mod location_input;
mod platform;
mod tab_strip;
mod tabs;
mod toolbar;

use tab_strip::{route_window, TabStrip, WindowPoint, TAB_STRIP_HEIGHT};
use tabs::{Applied, TabCommand, Tabs};
use toolbar::{compose, Command, TOOLBAR_HEIGHT};

const USAGE: &str = "\
Usage: browser_engine [options] [<url-or-file> [<out.ppm>]]

  <url-or-file>   file path, file://, http:// or https:// URL (default: the built-in demo site)
  <out.ppm>       write the rendered page here (default: output.ppm)

Options:
  --window        interactive window with tabs and a toolbar (click the
                  address or Ctrl+L to edit, Enter: go, Esc: cancel/close;
                  Ctrl+T: new tab, Ctrl+W: close tab, Ctrl+Tab /
                  Ctrl+Shift+Tab: next/previous tab, Ctrl+1…9: pick a tab)
  --size WxH      canvas and viewport size (default 800x600); the window
                  adds the tab strip and toolbar above the viewport
  --viewport WxH  alias for --size WxH
  --stats         print engine performance and node count diagnostics
  --inspect       dump detailed DOM node and computed CSS style tree
  --screenshot P  render page and save PPM screenshot to P
  --benchmark     execute pipeline stress test and timing statistics
  --json-stats    output structured machine-readable JSON metrics
  --dump-html     serialize and print the DOM tree as HTML markup
  --dump-css      dump all active CSS stylesheet rules
  --sandboxed-renderer
                  render pages in a confined Worker; --window routes page
                  keyboard, IME, click and scroll events through Renderer IPC.
                  URL-encoded GET/POST form submission is Broker-mediated.
                  Clipboard mediation supports focused input/textarea controls in --window mode.
                  Native OS clipboard is Windows-only; full pointer/drag events remain unsupported.
  --quiet         skip the DOM and layout tree dumps
  --help          show this message";

struct Options {
    target: Option<String>,
    output: Option<String>,
    width: usize,
    height: usize,
    show_window: bool,
    show_stats: bool,
    show_inspect: bool,
    show_benchmark: bool,
    show_json_stats: bool,
    show_dump_html: bool,
    show_dump_css: bool,
    sandboxed_renderer: bool,
    quiet: bool,
}

fn sandboxed_options_error(options: &Options) -> Option<&'static str> {
    (options.sandboxed_renderer
        && (options.show_stats
            || options.show_inspect
            || options.show_benchmark
            || options.show_json_stats
            || options.show_dump_html
            || options.show_dump_css))
        .then_some(
            "--sandboxed-renderer supports the isolated headless and --window paths; Broker-side DOM inspection and statistics remain unavailable",
        )
}

fn main() {
    let options = match parse_options(env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}\n\n{USAGE}");
            process::exit(2);
        }
    };

    if let Some(message) = sandboxed_options_error(&options) {
        eprintln!("{message}");
        process::exit(2);
    }

    let url = match &options.target {
        Some(target) => url_from_argument(target),
        None => Url::parse(demo::ENTRY_URL).expect("valid demo URL"),
    };
    // Mount the built-in read-only demo site only for the default demo run or
    // an explicit `demo://` CLI target; never expose it to `file://` or web targets.
    let demo_site = options.target.is_none() || url.scheme() == "demo";

    let mut browser = match if options.sandboxed_renderer {
        Browser::open_sandboxed(Box::new(loader(demo_site)), &url)
    } else {
        Browser::open(Box::new(loader(demo_site)), &url)
    } {
        Ok(browser) => browser,
        Err(error) => {
            eprintln!("Failed to load {url}: {error}");
            process::exit(1);
        }
    };

    if !options.sandboxed_renderer {
        for diagnostic in &browser.document().diagnostics {
            eprintln!("warning: {diagnostic}");
        }
    }

    if !options.quiet {
        if options.sandboxed_renderer {
            println!("Sandboxed renderer load: {url}");
            println!("Page DOM, scripts, layout and paint run in renderer_worker; the Broker owns navigation and subresource policy.");
        } else {
            print_document(&browser, options.width);
        }
    }

    let mut sandbox_pool = if options.sandboxed_renderer {
        let Some(worker) = TabRendererPool::resolve_default_worker_exe() else {
            eprintln!("--sandboxed-renderer requested, but confined renderer_worker binary was not found beside executable");
            process::exit(1);
        };
        Some(TabRendererPool::new(worker, 16))
    } else {
        None
    };

    let output = options.output.clone().or_else(|| {
        // Only the default demo run writes a file without being asked to.
        options.target.is_none().then(|| "output.ppm".to_string())
    });
    if let Some(path) = output {
        let canvas = if let Some(pool) = sandbox_pool.as_mut() {
            match render_browser_sandboxed(pool, 1, &browser, options.width, options.height) {
                Ok(c) => c,
                Err(err) => {
                    eprintln!("Sandboxed renderer failed: {err}");
                    process::exit(1);
                }
            }
        } else {
            browser.render(options.width, options.height, 0.0, &PointerState::default())
        };
        let ppm = canvas.to_ppm();
        match fs::write(&path, &ppm) {
            Ok(()) => println!(
                "\nPainted → {path} ({}×{}, {} bytes)",
                options.width,
                options.height,
                ppm.len()
            ),
            Err(error) => eprintln!("\nFailed to write {path}: {error}"),
        }
    }

    if options.show_window {
        // Every new tab starts its own session at the page the window opened
        // with, through a loader of its own.
        let home = url.clone();
        let sandboxed = options.sandboxed_renderer;
        let open_tab = move || {
            let tab_loader = Box::new(loader(demo_site));
            if sandboxed {
                Browser::open_sandboxed(tab_loader, &home)
            } else {
                Browser::open(tab_loader, &home)
            }
        };
        // The CLI output that follows describes the tab that was active when
        // the window closed.
        browser = match run_window(
            browser,
            open_tab,
            options.width,
            options.height,
            sandbox_pool.as_mut(),
        ) {
            Ok(browser) => browser,
            Err(error) => {
                eprintln!("\nFailed to open window: {error}");
                process::exit(1);
            }
        };
    }

    if options.show_stats {
        print_stats(&browser, options.width, options.height);
    }

    if options.show_inspect {
        print_inspect(&browser, options.width);
    }

    if options.show_benchmark {
        run_benchmark(
            &browser,
            options.width,
            options.height,
            sandbox_pool.as_mut(),
        );
    }

    if options.show_json_stats {
        print_json_stats(&browser, options.width, options.height);
    }

    if options.show_dump_html {
        print_dump_html(&browser);
    }

    if options.show_dump_css {
        print_dump_css(&browser);
    }

    if !options.quiet {
        println!("\nDone.");
    }
}

/// The loader a session uses. Without a target the engine serves its own
/// demo site out of memory, so the default run still exercises the
/// resource-loading pipeline.
fn loader(demo_site: bool) -> DefaultLoader {
    if demo_site {
        DefaultLoader::new().with_memory(demo::site())
    } else {
        DefaultLoader::new()
    }
}

fn print_dump_css(browser: &Browser) {
    let doc = browser.document();
    println!("/* ================================================== */");
    println!("/*           MERGED CSS STYLESHEET RULES              */");
    println!("/* ================================================== */");
    for rule in &doc.stylesheet.rules {
        let sel_str: Vec<String> = rule.selectors.iter().map(|s| format!("{s:?}")).collect();
        println!("/* {} */", sel_str.join(", "));
        for decl in &rule.declarations {
            println!("  {}: {:?};", decl.name, decl.value);
        }
    }
}

fn print_dump_html(browser: &Browser) {
    let doc = browser.document();
    println!("{}", browser_engine::script::dom_api::outer_html(&doc.dom));
}

fn print_json_stats(browser: &Browser, width: usize, height: usize) {
    let doc = browser.document();
    let dom_count = count_dom_nodes(&doc.dom);
    let styled = doc.style_tree(width as f32, &PointerState::default());
    let layout_root = doc.layout(&styled, width as f32);
    let layout_count = count_layout_boxes(&layout_root);

    println!(
        r#"{{"width":{},"height":{},"dom_nodes":{},"layout_boxes":{},"url":{:?},"status":"ok"}}"#,
        width,
        height,
        dom_count,
        layout_count,
        browser.url()
    );
}

fn run_benchmark(
    browser: &Browser,
    width: usize,
    height: usize,
    sandbox_pool: Option<&mut TabRendererPool>,
) {
    use std::time::Instant;
    println!("\n==================================================");
    if let Some(pool) = sandbox_pool {
        println!("    ENGINE SANDBOXED IPC BENCHMARK STRESS TEST    ");
        println!("==================================================");
        let cold_start = Instant::now();
        // Use a dedicated tab ID so --benchmark always measures genuine cold
        // OS-confined worker spawn + IPC handshake latency.
        const BENCH_TAB_ID: u64 = 9999;
        let rep_json = pool
            .ensure_ready(BENCH_TAB_ID)
            .expect("sandbox worker spawn")
            .to_json_line();
        let cold_ms = cold_start.elapsed();
        let html = browser_engine::script::dom_api::outer_html(&browser.document().dom);
        let hsts = std::rc::Rc::new(std::cell::RefCell::new(
            browser_engine::hsts::HstsCache::with_clock(browser.clock()),
        ));
        let ctx = TabSecurityContext::from_document_url(
            BENCH_TAB_ID,
            browser.url().clone(),
            None,
            browser.cookie_jar(),
            hsts,
        )
        .with_clock(browser.clock())
        .with_committed_policies(
            browser.document_policy_container(),
            browser.integrity_policy_container(),
        )
        .with_storage_opaque(browser.storage_opaque());
        let start = Instant::now();
        let iterations = 50u32;
        for _ in 0..iterations {
            let canvas = {
                let out = pool
                    .render_tab(
                        BENCH_TAB_ID,
                        &ctx,
                        None,
                        &html,
                        "",
                        width as u32,
                        height as u32,
                        true,
                    )
                    .expect("sandboxed render iteration");
                let mut c = Canvas::new(width, height, Color::rgb(255, 255, 255));
                for (dst, src) in c
                    .pixels
                    .chunks_exact_mut(3)
                    .zip(out.rgba_pixels.chunks_exact(4))
                {
                    dst[0] = src[0];
                    dst[1] = src[1];
                    dst[2] = src[2];
                }
                c
            };
            let _ppm = canvas.to_ppm();
        }
        let total = start.elapsed();
        let avg = total / iterations;
        println!("Confinement    : {}", rep_json);
        println!("Cold Spawn     : {:.2?}", cold_ms);
        println!("Iterations     : {}", iterations);
        println!("Total Elapsed  : {:.2?}", total);
        println!("Average Frame  : {:.2?}", avg);
        println!("FPS Estimate   : {:.1}", 1.0 / avg.as_secs_f32());
        println!("==================================================\n");
        return;
    }

    println!("          ENGINE BENCHMARK STRESS TEST            ");
    println!("==================================================");
    let start = Instant::now();
    let iterations = 50;
    for _ in 0..iterations {
        let doc = browser.document();
        let styled = doc.style_tree(width as f32, &PointerState::default());
        let _layout = doc.layout(&styled, width as f32);
        let _ppm = browser
            .render(width, height, 0.0, &PointerState::default())
            .to_ppm();
    }
    let total = start.elapsed();
    let avg = total / iterations;
    println!("Iterations     : {}", iterations);
    println!("Total Elapsed  : {:.2?}", total);
    println!("Average Frame  : {:.2?}", avg);
    println!("FPS Estimate   : {:.1}", 1.0 / avg.as_secs_f32());
    println!("==================================================\n");
}

fn print_inspect(browser: &Browser, width: usize) {
    let doc = browser.document();
    let styled = doc.style_tree(width as f32, &PointerState::default());
    println!("\n==================================================");
    println!("          DOM & COMPUTED CSS INSPECTOR            ");
    println!("==================================================");
    dump_styled_node(&styled, 0);
    println!("==================================================\n");
}

fn dump_styled_node(sn: &browser_engine::style::StyledNode, indent: usize) {
    let pad = "  ".repeat(indent);
    match sn.node.node_type {
        browser_engine::dom::NodeType::Document => {
            println!("{}#document", pad);
        }
        browser_engine::dom::NodeType::Text(ref text) => {
            let t = text.trim();
            if t.is_empty() {
                return;
            }
            println!("{}Text({:?})", pad, t);
        }
        browser_engine::dom::NodeType::Element(ref el) => {
            let id = el
                .get_attr("id")
                .map(|i| format!("#{}", i))
                .unwrap_or_default();
            let classes = el
                .get_attr("class")
                .map(|c| format!(".{}", c.replace(' ', ".")))
                .unwrap_or_default();
            println!("{}<{}{}{}>", pad, el.tag_name, id, classes);
        }
        _ => return,
    };
    for child in &sn.children {
        dump_styled_node(child, indent + 1);
    }
}

fn print_stats(browser: &Browser, width: usize, height: usize) {
    let doc = browser.document();
    let dom_count = count_dom_nodes(&doc.dom);
    let styled = doc.style_tree(width as f32, &PointerState::default());
    let layout_root = doc.layout(&styled, width as f32);
    let layout_count = count_layout_boxes(&layout_root);
    println!("\n==================================================");
    println!("          ENGINE DIAGNOSTICS & METRICS            ");
    println!("==================================================");
    println!("Target URL     : {}", browser.url());
    println!("Viewport Size  : {}x{}", width, height);
    println!("DOM Tree Nodes : {}", dom_count);
    println!("Layout Boxes   : {}", layout_count);
    println!("Diagnostics    : {} warning(s)", doc.diagnostics.len());
    println!("==================================================\n");
}

fn count_dom_nodes(node: &browser_engine::dom::Node) -> usize {
    1 + node.children.iter().map(count_dom_nodes).sum::<usize>()
}

fn count_layout_boxes(lb: &browser_engine::layout::LayoutBox) -> usize {
    1 + lb.children.iter().map(count_layout_boxes).sum::<usize>()
}

// ── Arguments ─────────────────────────────────────────────────────────────────

fn parse_options(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        target: None,
        output: None,
        width: 800,
        height: 600,
        show_window: false,
        show_stats: false,
        show_inspect: false,
        show_benchmark: false,
        show_json_stats: false,
        show_dump_html: false,
        show_dump_css: false,
        sandboxed_renderer: false,
        quiet: false,
    };
    let mut positional: Vec<String> = Vec::new();
    let mut args = args.peekable();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--window" => options.show_window = true,
            "--stats" => options.show_stats = true,
            "--inspect" => options.show_inspect = true,
            "--benchmark" => options.show_benchmark = true,
            "--json-stats" => options.show_json_stats = true,
            "--dump-html" => options.show_dump_html = true,
            "--dump-css" => options.show_dump_css = true,
            "--sandboxed-renderer" => options.sandboxed_renderer = true,
            "--quiet" => options.quiet = true,
            "--help" | "-h" => {
                println!("{USAGE}");
                process::exit(0);
            }
            "--size" | "--viewport" => {
                let value = args.next().ok_or("--size / --viewport needs a WxH value")?;
                (options.width, options.height) = parse_size(&value)?;
            }
            other if other.starts_with("--size=") || other.starts_with("--viewport=") => {
                let val = other
                    .strip_prefix("--size=")
                    .or_else(|| other.strip_prefix("--viewport="))
                    .unwrap_or_default();
                (options.width, options.height) = parse_size(val)?;
            }
            "--screenshot" => {
                let path = args.next().ok_or("--screenshot needs an output filepath")?;
                options.output = Some(path);
            }
            other if other.starts_with("--screenshot=") => {
                options.output = Some(other["--screenshot=".len()..].to_string());
            }
            other if other.starts_with("--") => return Err(format!("unknown option {other}")),
            other => positional.push(other.to_string()),
        }
    }

    match positional.len() {
        0 => {}
        1 => options.target = Some(positional.remove(0)),
        2 => {
            options.output = Some(positional.pop().unwrap());
            options.target = Some(positional.pop().unwrap());
        }
        _ => return Err("too many arguments".into()),
    }
    Ok(options)
}

fn parse_size(spec: &str) -> Result<(usize, usize), String> {
    let (w, h) = spec
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("malformed --size {spec:?} (expected WxH)"))?;
    match (w.trim().parse::<usize>(), h.trim().parse::<usize>()) {
        (Ok(w), Ok(h)) if w > 0 && h > 0 => Ok((w, h)),
        _ => Err(format!("malformed --size {spec:?} (expected WxH)")),
    }
}

// ── Console output ────────────────────────────────────────────────────────────

fn print_document(browser: &Browser, width: usize) {
    println!("╔══════════════════════════════╗");
    println!("║         DOM  TREE            ║");
    println!("╚══════════════════════════════╝");
    println!("{}", browser.status_line());
    browser.document().dom.pretty_print();

    println!("\n╔══════════════════════════════╗");
    println!("║       LAYOUT  TREE           ║");
    println!("╚══════════════════════════════╝");
    let document = browser.document();
    let styled = document.style_tree(width as f32, &PointerState::default());
    let layout = document.layout(&styled, width as f32);
    print_layout(&layout, 0);
}

fn print_layout(lb: &LayoutBox, depth: usize) {
    let indent = "  ".repeat(depth);
    let d = &lb.dimensions;

    let label = match &lb.box_type {
        BoxType::Block(s) => format!("Block({})", node_label(s.node)),
        BoxType::Flex(s) => format!("Flex({})", node_label(s.node)),
        BoxType::Grid(s) => format!("Grid({})", node_label(s.node)),
        BoxType::Table(s) => format!("Table({})", node_label(s.node)),
        BoxType::TableRow(s) => format!("TableRow({})", node_label(s.node)),
        BoxType::TableCell(s) => format!("TableCell({})", node_label(s.node)),
        BoxType::Inline(s) => format!("Inline({})", node_label(s.node)),
        BoxType::InlineBlock(s) => format!("InlineBlock({})", node_label(s.node)),
        BoxType::AnonymousBlock => "AnonymousBlock".into(),
    };

    println!(
        "{}{:<36} x={:<6.1} y={:<6.1} w={:<6.1} h={:.1}",
        indent, label, d.content.x, d.content.y, d.content.width, d.content.height,
    );

    for child in &lb.children {
        print_layout(child, depth + 1);
    }
}

fn node_label(node: &browser_engine::dom::Node) -> String {
    match &node.node_type {
        NodeType::Element(e) => {
            let mut s = format!("<{}", e.tag_name);
            if let Some(id) = e.get_attr("id") {
                s.push_str(&format!(" #{id}"));
            }
            if let Some(class) = e.get_attr("class") {
                s.push_str(&format!(
                    " .{}",
                    class.split_whitespace().next().unwrap_or("")
                ));
            }
            s.push('>');
            s
        }
        NodeType::Text(t) => {
            let trimmed = t.trim();
            if trimmed.chars().count() > 16 {
                let cut: String = trimmed.chars().take(16).collect();
                format!("{cut:?}…")
            } else {
                format!("{trimmed:?}")
            }
        }
        NodeType::Document => "#document".into(),
        NodeType::Comment(_) => "<!-- -->".into(),
        NodeType::Doctype(n) => format!("<!DOCTYPE {n}>"),
    }
}

// ── Interactive window ────────────────────────────────────────────────────────

/// Frames per second the window aims for.
///
/// The event loop is ticked once per frame, which is also how often
/// `requestAnimationFrame` callbacks get to run.
const FRAME_RATE: usize = 60;

/// Execute one frame's chronological keyboard and shortcut actions in exact
/// arrival order. Returns `(keep_window_open, pending_toolbar_command)`.
#[cfg_attr(not(test), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn dispatch_frame_actions(
    actions: Vec<platform::FrameAction>,
    tabs: &mut Tabs,
    strip: &mut TabStrip,
    open_tab: &impl Fn() -> Result<Browser, LoadError>,
    notice: &mut Option<String>,
    clipboard: &mut dyn clipboard::Clipboard,
    ime_composing: &mut bool,
    had_ime_preedit: bool,
    ime_activity: bool,
    press_on_page: &mut bool,
) -> (bool, Option<Command>) {
    dispatch_frame_actions_with_mode(
        actions,
        tabs,
        strip,
        open_tab,
        notice,
        clipboard,
        ime_composing,
        had_ime_preedit,
        ime_activity,
        press_on_page,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn dispatch_frame_actions_with_mode(
    actions: Vec<platform::FrameAction>,
    tabs: &mut Tabs,
    strip: &mut TabStrip,
    open_tab: &impl Fn() -> Result<Browser, LoadError>,
    notice: &mut Option<String>,
    clipboard: &mut dyn clipboard::Clipboard,
    ime_composing: &mut bool,
    had_ime_preedit: bool,
    ime_activity: bool,
    press_on_page: &mut bool,
    async_nav: bool,
) -> (bool, Option<Command>) {
    use platform::{ChromeShortcut, FrameAction, TabShortcut};

    let mut command: Option<Command> = None;
    let mut toolbar_exited = false;
    let run_or_start = |tab: &mut tabs::Tab, cmd: Command| {
        if async_nav {
            tab.start_command_async(cmd);
        } else {
            tab.run_command(cmd);
        }
    };

    for action in actions {
        match action {
            FrameAction::Tab(shortcut) => {
                if let Some(cmd) = command.take() {
                    run_or_start(tabs.active_mut(), cmd);
                }
                let tab_cmd = match shortcut {
                    TabShortcut::New => TabCommand::New,
                    TabShortcut::CloseActive => TabCommand::Close(tabs.active_index()),
                    TabShortcut::Next => TabCommand::Next,
                    TabShortcut::Previous => TabCommand::Previous,
                    TabShortcut::Number(n) => TabCommand::Number(n),
                };
                let active_before = tabs.active_index();
                let len_before = tabs.len();
                if !apply_tab_command(tabs, strip, tab_cmd, open_tab, notice) {
                    return (false, None);
                }
                if tabs.active_index() != active_before || tabs.len() != len_before {
                    *ime_composing = false;
                }
                *press_on_page = false;
                toolbar_exited = false;
            }
            FrameAction::Chrome(shortcut) => {
                if let Some(cmd) = command.take() {
                    run_or_start(tabs.active_mut(), cmd);
                }
                let tab = tabs.active_mut();
                match shortcut {
                    ChromeShortcut::FocusAddress => {
                        tab.focus_address();
                        toolbar_exited = false;
                    }
                    ChromeShortcut::Back if !tab.toolbar.is_editing() => {
                        command = Some(Command::Back);
                    }
                    ChromeShortcut::Forward if !tab.toolbar.is_editing() => {
                        command = Some(Command::Forward);
                    }
                    ChromeShortcut::Reload if !tab.toolbar.is_editing() => {
                        command = Some(Command::Reload);
                    }
                    ChromeShortcut::ScrollDown if !tab.toolbar.is_editing() => {
                        tab.scroll_y += 40.0;
                        tab.queue_renderer_input_event(RendererInputEvent::Scroll { delta_y: 40 });
                    }
                    ChromeShortcut::ScrollUp if !tab.toolbar.is_editing() => {
                        tab.scroll_y = (tab.scroll_y - 40.0).max(0.0);
                        tab.queue_renderer_input_event(RendererInputEvent::Scroll { delta_y: -40 });
                    }
                    _ => {}
                }
            }
            FrameAction::ImePreedit { text, cursor } => {
                if let Some(cmd) = command.take() {
                    run_or_start(tabs.active_mut(), cmd);
                }
                *ime_composing = !text.is_empty();
                tabs.active_mut().set_ime_preedit(&text, cursor);
            }
            FrameAction::Key(event) => {
                if toolbar_exited {
                    continue;
                }
                let was_editing = tabs.active().toolbar.is_editing();
                if !was_editing
                    && event.key == browser_engine::input::Key::Escape
                    && !event.modifiers.ctrl
                    && !event.modifiers.alt
                {
                    if !had_ime_preedit && !*ime_composing && !ime_activity {
                        return (false, None);
                    }
                    continue;
                }
                if !was_editing && event.modifiers.alt {
                    continue;
                }
                if let Some(cmd) = command.take() {
                    run_or_start(tabs.active_mut(), cmd);
                }
                let tab = tabs.active_mut();
                if let Some(cmd) = tab.handle_keys_with_clipboard(vec![event], false, clipboard) {
                    if was_editing {
                        run_or_start(tab, cmd);
                        toolbar_exited = true;
                    } else {
                        command = Some(cmd);
                    }
                } else if was_editing && !tab.toolbar.is_editing() {
                    // Escape cancelled address entry: drop any trailing keys
                    // queued in the same frame so they cannot leak to the page.
                    toolbar_exited = true;
                }
            }
        }
    }
    (true, command)
}

/// Synchronize the page viewport, tab strip and every tab's toolbar with the
/// live client size of the OS window, returning the full framebuffer height.
fn sync_window_size(
    window_size: (usize, usize),
    width: &mut usize,
    height: &mut usize,
    strip: &mut TabStrip,
    tabs: &mut Tabs,
) -> usize {
    let chrome_height = TAB_STRIP_HEIGHT + TOOLBAR_HEIGHT;
    let (win_width, win_height) = window_size;
    if win_width > 0 && win_height > 0 {
        let next_width = win_width.max(1);
        let next_height = win_height.saturating_sub(chrome_height).max(1);
        if next_width != *width || next_height != *height {
            *width = next_width;
            *height = next_height;
            strip.set_width(*width);
            tabs.set_width(*width);
        }
    }
    chrome_height + *height
}

fn sandboxed_tab_context(tab: &tabs::Tab) -> (TabSecurityContext, BrokerResourceMediator) {
    let ctx = TabSecurityContext::from_document_url(
        tab.id,
        tab.browser.url().clone(),
        Some(tab.browser.site()),
        tab.browser.cookie_jar(),
        tab.browser.hsts_cache(),
    )
    .with_clock(tab.browser.clock())
    .with_committed_policies(
        tab.browser.document_policy_container(),
        tab.browser.integrity_policy_container(),
    )
    .with_storage_opaque(tab.browser.storage_opaque())
    .with_document_generation(tab.browser.renderer_generation());
    let mediator = BrokerResourceMediator::new(tab.browser.loader_arc())
        .with_reporting(tab.browser.reporting_coordinator_handle());
    (ctx, mediator)
}

/// Upper bound on `fetch()` answers delivered to one tab per window frame, so
/// a page that keeps its request budget full cannot starve input handling.
const MAX_SANDBOX_FETCH_DELIVERIES_PER_FRAME: usize = 4;

/// Run a tab's queued Renderer `fetch()` requests through its Broker session
/// and deliver the answers that are ready.
fn pump_sandboxed_fetches(
    pool: &mut TabRendererPool,
    tab: &mut tabs::Tab,
    width: usize,
    height: usize,
) -> Result<Option<TabRenderOutcome>, String> {
    if let Some(host) = pool.renderer_fetch_host_mut(tab.id) {
        tab.browser.pump_renderer_fetches(host);
    }
    let mut latest = None;
    for _ in 0..MAX_SANDBOX_FETCH_DELIVERIES_PER_FRAME {
        if !pool.has_renderer_fetch_results(tab.id) {
            break;
        }
        let (ctx, mediator) = sandboxed_tab_context(tab);
        match pool.deliver_renderer_fetch_result(
            tab.id,
            &ctx,
            Some(&mediator),
            width as u32,
            height as u32,
            true,
        )? {
            Some(rendered) => latest = Some(rendered),
            None => break,
        }
    }
    Ok(latest)
}

fn render_sandboxed_tab(
    pool: &mut TabRendererPool,
    tab: &tabs::Tab,
    width: usize,
    height: usize,
) -> Result<TabRenderOutcome, String> {
    let html = tab
        .browser
        .renderer_source_html()
        .ok_or_else(|| "tab is not in renderer-only mode".to_string())?;
    let (ctx, mediator) = sandboxed_tab_context(tab);
    let outcome = pool.render_tab(
        tab.id,
        &ctx,
        Some(&mediator),
        html,
        "",
        width as u32,
        height as u32,
        true,
    )?;
    Ok(outcome)
}

fn update_sandbox_wakeup(
    wakeups: &mut HashMap<u64, Instant>,
    tab_id: u64,
    next_wakeup_ms: Option<u32>,
    now: Instant,
) {
    match next_wakeup_ms {
        Some(delay_ms) => {
            wakeups.insert(tab_id, now + Duration::from_millis(u64::from(delay_ms)));
        }
        None => {
            wakeups.remove(&tab_id);
        }
    }
}

fn sandbox_wakeup_is_due(wakeups: &HashMap<u64, Instant>, tab_id: u64, now: Instant) -> bool {
    wakeups
        .get(&tab_id)
        .is_some_and(|deadline| *deadline <= now)
}

fn dispatch_sandboxed_input(
    pool: &mut TabRendererPool,
    tab: &tabs::Tab,
    event: RendererInputEvent,
    width: usize,
    height: usize,
    clipboard: &mut dyn clipboard::Clipboard,
) -> Result<TabInputOutcome, String> {
    let (ctx, mediator) = sandboxed_tab_context(tab);
    pool.dispatch_input_event_with_action_and_clipboard(
        tab.id,
        &ctx,
        Some(&mediator),
        event,
        width as u32,
        height as u32,
        true,
        clipboard,
    )
}

/// Render the original response inside an OS-confined Renderer. The Broker
/// Document is intentionally empty; page HTML is never parsed in this process.
fn render_browser_sandboxed(
    pool: &mut TabRendererPool,
    tab_id: u64,
    browser: &Browser,
    width: usize,
    height: usize,
) -> Result<Canvas, String> {
    let html = browser
        .renderer_source_html()
        .ok_or_else(|| "Browser was not opened in renderer-only mode".to_string())?;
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
    let outcome = pool.render_tab(
        tab_id,
        &ctx,
        Some(&mediator),
        html,
        "",
        width as u32,
        height as u32,
        true,
    )?;
    let mut canvas = Canvas::new(width, height, Color::rgb(255, 255, 255));
    for (dst, src) in canvas
        .pixels
        .chunks_exact_mut(3)
        .zip(outcome.rgba_pixels.chunks_exact(4))
    {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
    }
    Ok(canvas)
}

/// Drive the window until it is closed, then hand back the session of the
/// tab that was active at the time. `open_tab` starts each new tab.
fn run_window(
    browser: Browser,
    open_tab: impl Fn() -> Result<Browser, LoadError>,
    mut width: usize,
    mut height: usize,
    mut sandbox_pool: Option<&mut TabRendererPool>,
) -> Result<Browser, minifb::Error> {
    // The page keeps the full `--size` viewport; the tab strip and toolbar
    // sit above it.
    let mut window_height = TAB_STRIP_HEIGHT + TOOLBAR_HEIGHT + height;
    let mut window = Window::new(
        &browser.status_line(),
        width,
        window_height,
        WindowOptions {
            resize: true,
            scale_mode: ScaleMode::UpperLeft,
            ..WindowOptions::default()
        },
    )?;
    // Pace the loop so animations run at a steady rate and an idle page does
    // not spin the CPU. minifb sleeps for us inside `update_with_buffer`.
    window.set_target_fps(FRAME_RATE);
    let mut clipboard = clipboard::SystemClipboard::new(&window);
    let input = platform::InputAdapter::attach(&mut window);

    let mut tabs = Tabs::new(browser, width);
    let mut strip = TabStrip::new(width);
    let mut was_mouse_down = false;
    let mut was_middle_down = false;
    // Whether the button went down over the page, so dragging in from the
    // chrome does not paint page elements as :active.
    let mut press_on_page = false;
    let mut last_page_pointer: Option<(u64, i32, i32)> = None;
    let mut ime_composing = false;
    let mut title = String::new();
    let mut text_cursor = false;
    // A window-level message, such as a new tab that failed to load. It
    // leads the title until the next tab action.
    let mut notice: Option<String> = None;
    // Per-tab rendered frames are cached; input IPC refreshes the target tab,
    // and a new Browser document generation causes a fresh RenderDocument.
    let mut sandbox_frames: HashMap<u64, (u64, usize, usize, Vec<u32>)> = HashMap::new();
    // Track Worker processes separately from which document generation is
    // currently loaded; a navigation can invalidate the document while the
    // same Worker process remains alive.
    let mut renderer_tabs: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let mut renderer_workers: std::collections::HashSet<u64> = std::collections::HashSet::new();
    // Only the active sandboxed tab receives scheduled event-loop ticks.
    // No entry means the Worker reported that its document is idle.
    let mut sandbox_wakeups: HashMap<u64, Instant> = HashMap::new();

    while window.is_open() {
        window_height = sync_window_size(
            window.get_size(),
            &mut width,
            &mut height,
            &mut strip,
            &mut tabs,
        );
        let shift = window.is_key_down(Key::LeftShift) || window.is_key_down(Key::RightShift);

        let ime_activity = input.take_ime_activity();
        let had_ime_preedit = ime_composing;

        if let Some((_, wheel_y)) = window.get_scroll_wheel() {
            if wheel_y != 0.0 {
                let delta_y = (-wheel_y * 30.0).round() as i32;
                let tab = tabs.active_mut();
                tab.scroll_y = (tab.scroll_y + delta_y as f32).max(0.0);
                tab.queue_renderer_input_event(RendererInputEvent::Scroll { delta_y });
            }
        }

        // ── Chronological keyboard, tab & chrome actions ──────────────────
        // Every shortcut was resolved at its exact callback-time modifier state,
        // so a plain key pressed and released before Ctrl/Alt goes down in the
        // same frame can never be misread as a shortcut or delivered to the
        // wrong tab.
        let actions = input.drain_actions(&window);
        let (keep_open, mut command) = dispatch_frame_actions_with_mode(
            actions,
            &mut tabs,
            &mut strip,
            &open_tab,
            &mut notice,
            &mut clipboard,
            &mut ime_composing,
            had_ime_preedit,
            ime_activity,
            &mut press_on_page,
            true,
        );
        if !keep_open {
            break;
        }

        let count = tabs.len();
        let tab = tabs.active_mut();

        // ── Pointer → tab strip, toolbar or page ──────────────────────────
        let is_mouse_down = window.get_mouse_down(minifb::MouseButton::Left);
        let is_middle_down = window.get_mouse_down(minifb::MouseButton::Middle);
        let position = window.get_mouse_pos(minifb::MouseMode::Pass);
        let point = position.map(|(x, y)| route_window(&tab.toolbar, x, y, height, tab.scroll_y));
        if tab.browser.is_renderer_only() {
            match point {
                Some(WindowPoint::Page { x, y }) => {
                    let pointer = (tab.id, x.round() as i32, y.round() as i32);
                    if last_page_pointer != Some(pointer) {
                        let buttons = if is_mouse_down && press_on_page { 1 } else { 0 };
                        tab.queue_renderer_input_event(RendererInputEvent::PointerMove {
                            x: pointer.1,
                            y: pointer.2,
                            buttons,
                        });
                        last_page_pointer = Some(pointer);
                    }
                }
                _ => {
                    if last_page_pointer.is_some_and(|(tab_id, _, _)| tab_id == tab.id) {
                        tab.queue_renderer_input_event(RendererInputEvent::PointerLeave);
                        last_page_pointer = None;
                    }
                }
            }
        } else {
            last_page_pointer = None;
        }
        match position {
            Some((x, y)) => {
                strip.pointer_moved(x, y, count);
                tab.toolbar.pointer_moved(x, y - TAB_STRIP_HEIGHT as f32);
            }
            None => {
                strip.pointer_left();
                tab.toolbar.pointer_left();
            }
        }
        if tab.toolbar.over_address() != text_cursor {
            text_cursor = tab.toolbar.over_address();
            window.set_cursor_style(if text_cursor {
                CursorStyle::Ibeam
            } else {
                CursorStyle::Arrow
            });
        }

        let mut tab_click = None;
        if is_mouse_down && !was_mouse_down {
            press_on_page = false;
            match point {
                Some(WindowPoint::TabStrip { x, y }) => tab_click = strip.press(x, y, count),
                Some(WindowPoint::Toolbar { x, y }) => {
                    tab.press_toolbar(x, y, shift);
                }
                Some(WindowPoint::Page { x, y }) => {
                    if tab.toolbar.is_editing() {
                        // A click outside the address field closes it without
                        // also activating the page's link or button.
                        tab.toolbar.cancel();
                    } else {
                        press_on_page = true;
                        if tab.browser.is_renderer_only() {
                            tab.queue_renderer_input_event(RendererInputEvent::PointerDown {
                                x: x.round() as i32,
                                y: y.round() as i32,
                                button: 0,
                                shift,
                            });
                        } else {
                            let outcome =
                                tab.browser.click_at_with_shift(x, y, width as f32, shift);
                            tab.report_page_outcome(outcome);
                        }
                    }
                }
                _ => {}
            }
        } else if is_mouse_down && was_mouse_down && press_on_page {
            if let Some(WindowPoint::Page { x, y }) = point {
                if !tab.browser.is_renderer_only() {
                    tab.browser.drag_selection_to(x, y, width as f32);
                }
            }
        }
        if !is_mouse_down && was_mouse_down {
            if press_on_page && tab.browser.is_renderer_only() {
                let (x, y) = match point {
                    Some(WindowPoint::Page { x, y }) => (x.round() as i32, y.round() as i32),
                    _ => (-1, -1),
                };
                tab.queue_renderer_input_event(RendererInputEvent::PointerUp {
                    x,
                    y,
                    button: 0,
                    shift,
                });
            }
            let (x, y) = position.unwrap_or((-1.0, -1.0));
            tab_click = tab_click.or(strip.release(x, y, count));
            let navigation = tab.navigation();
            let toolbar_y = y - TAB_STRIP_HEIGHT as f32;
            command = command.or(tab.toolbar.release(x, toolbar_y, navigation));
        }
        if is_middle_down && !was_middle_down {
            if let Some(WindowPoint::TabStrip { x, y }) = point {
                strip.press_middle(x, y, count);
            }
        }
        if !is_middle_down && was_middle_down {
            let (x, y) = position.unwrap_or((-1.0, -1.0));
            tab_click = tab_click.or(strip.release_middle(x, y, count));
        }
        was_mouse_down = is_mouse_down;
        was_middle_down = is_middle_down;

        if let Some(command) = command {
            tab.start_command_async(command);
        }
        if let Some(command) = tab_click {
            if !apply_tab_command(&mut tabs, &mut strip, command, &open_tab, &mut notice) {
                break;
            }
            ime_composing = false;
            press_on_page = false;
        }

        // Page events are delivered only to the active tab's persistent
        // confined Worker. The Broker shadow Document is never used as a
        // fallback for sandboxed pages.
        if let Some(pool) = sandbox_pool.as_deref_mut() {
            // Drain every tab's queued input, not only the final active tab:
            // actions are captured chronologically, and a tab switch later in
            // the same frame must not postpone earlier keystrokes indefinitely.
            for tab in tabs.iter_mut() {
                let tab_id = tab.id;
                let events = tab.take_renderer_input_events();
                if events.is_empty() {
                    continue;
                }

                if !renderer_tabs.contains(&tab_id) {
                    renderer_workers.insert(tab_id);
                    match render_sandboxed_tab(pool, tab, width, height) {
                        Ok(rendered) => {
                            update_sandbox_wakeup(
                                &mut sandbox_wakeups,
                                tab_id,
                                rendered.next_wakeup_ms,
                                Instant::now(),
                            );
                            sandbox_frames.insert(
                                tab_id,
                                (
                                    tab.browser.renderer_generation(),
                                    width,
                                    height,
                                    rgba_to_u32_pixels(&rendered.rgba_pixels),
                                ),
                            );
                            renderer_tabs.insert(tab_id);
                        }
                        Err(error) => {
                            notice = Some(format!("Sandboxed renderer startup failed: {error}"));
                            continue;
                        }
                    }
                }

                for event in events {
                    match dispatch_sandboxed_input(pool, tab, event, width, height, &mut clipboard)
                    {
                        Ok(TabInputOutcome::Rendered(rendered)) => {
                            update_sandbox_wakeup(
                                &mut sandbox_wakeups,
                                tab_id,
                                rendered.next_wakeup_ms,
                                Instant::now(),
                            );
                            sandbox_frames.insert(
                                tab_id,
                                (
                                    tab.browser.renderer_generation(),
                                    width,
                                    height,
                                    rgba_to_u32_pixels(&rendered.rgba_pixels),
                                ),
                            );
                        }
                        Ok(TabInputOutcome::NavigationRequested(request)) => {
                            if request.tab_id != tab_id {
                                notice = Some(
                                    "Renderer navigation rejected: tab identity mismatch".into(),
                                );
                                break;
                            }
                            let target = request.url.clone();
                            match tab.browser.follow_link_with_policy(
                                &request.url,
                                request.referrerpolicy,
                                request.rel,
                            ) {
                                Ok(()) => {
                                    tab.scroll_y = 0.0;
                                    tab.toolbar.navigation_succeeded();
                                    sandbox_frames.remove(&tab_id);
                                    renderer_tabs.remove(&tab_id);
                                    sandbox_wakeups.remove(&tab_id);
                                    println!("→ {target}");
                                }
                                Err(error) => {
                                    notice = Some(format!("Could not open {target}: {error}"));
                                }
                            }
                            break;
                        }
                        Ok(TabInputOutcome::FormSubmission(submission)) => {
                            let previous_generation = tab.browser.renderer_generation();
                            let outcome = tab.browser.submit_renderer_form(submission);
                            tab.report_page_outcome(outcome);
                            if tab.browser.renderer_generation() != previous_generation {
                                tab.toolbar.navigation_succeeded();
                                sandbox_frames.remove(&tab_id);
                                renderer_tabs.remove(&tab_id);
                                sandbox_wakeups.remove(&tab_id);
                            }
                            break;
                        }
                        Err(error) => {
                            notice = Some(format!("Sandboxed renderer input failed: {error}"));
                            let _ = pool.recover_tab(tab_id);
                            sandbox_frames.remove(&tab_id);
                            renderer_tabs.remove(&tab_id);
                            sandbox_wakeups.remove(&tab_id);
                            break;
                        }
                    }
                }
            }

            // A due wakeup is delivered as an ordinary IPC task, never as a
            // trusted pointer/keyboard gesture. Background tabs keep their
            // deadline but are not ticked until they become active again.
            {
                let tab = tabs.active_mut();
                let tab_id = tab.id;
                if tab.browser.is_renderer_only()
                    && renderer_tabs.contains(&tab_id)
                    && sandbox_wakeup_is_due(&sandbox_wakeups, tab_id, Instant::now())
                {
                    match dispatch_sandboxed_input(
                        pool,
                        tab,
                        RendererInputEvent::Tick,
                        width,
                        height,
                        &mut clipboard,
                    ) {
                        Ok(TabInputOutcome::Rendered(rendered)) => {
                            update_sandbox_wakeup(
                                &mut sandbox_wakeups,
                                tab_id,
                                rendered.next_wakeup_ms,
                                Instant::now(),
                            );
                            sandbox_frames.insert(
                                tab_id,
                                (
                                    tab.browser.renderer_generation(),
                                    width,
                                    height,
                                    rgba_to_u32_pixels(&rendered.rgba_pixels),
                                ),
                            );
                        }
                        Ok(_) => {
                            notice = Some(
                                "Worker attempted a privileged action during an event-loop Tick"
                                    .into(),
                            );
                            let _ = pool.recover_tab(tab_id);
                            sandbox_frames.remove(&tab_id);
                            renderer_tabs.remove(&tab_id);
                            sandbox_wakeups.remove(&tab_id);
                        }
                        Err(error) => {
                            notice = Some(format!("Sandboxed renderer Tick failed: {error}"));
                            let _ = pool.recover_tab(tab_id);
                            sandbox_frames.remove(&tab_id);
                            renderer_tabs.remove(&tab_id);
                            sandbox_wakeups.remove(&tab_id);
                        }
                    }
                }
            }

            // Broker-mediated fetch() answers are ordinary network tasks for
            // every tab with a live Renderer document, active or not.
            for tab in tabs.iter_mut() {
                let tab_id = tab.id;
                if !tab.browser.is_renderer_only() || !renderer_tabs.contains(&tab_id) {
                    continue;
                }
                match pump_sandboxed_fetches(pool, tab, width, height) {
                    Ok(Some(rendered)) => {
                        update_sandbox_wakeup(
                            &mut sandbox_wakeups,
                            tab_id,
                            rendered.next_wakeup_ms,
                            Instant::now(),
                        );
                        sandbox_frames.insert(
                            tab_id,
                            (
                                tab.browser.renderer_generation(),
                                width,
                                height,
                                rgba_to_u32_pixels(&rendered.rgba_pixels),
                            ),
                        );
                    }
                    Ok(None) => {}
                    Err(error) => {
                        notice = Some(format!("Sandboxed renderer fetch delivery failed: {error}"));
                        let _ = pool.recover_tab(tab_id);
                        sandbox_frames.remove(&tab_id);
                        renderer_tabs.remove(&tab_id);
                        sandbox_wakeups.remove(&tab_id);
                    }
                }
            }

            let live_tabs: std::collections::HashSet<u64> = tabs.ids().collect();
            let closed: Vec<u64> = renderer_workers
                .iter()
                .filter(|id| !live_tabs.contains(id))
                .copied()
                .collect();
            for id in closed {
                pool.close_tab(id);
                renderer_workers.remove(&id);
                renderer_tabs.remove(&id);
                sandbox_frames.remove(&id);
                sandbox_wakeups.remove(&id);
            }
        }
        // ── Async navigation poll & Event loop ────────────────────────────
        // Poll pending non-blocking top-level navigations on every frame before
        // ticking timers/rAF so completed navigations paint cleanly without
        // blocking the 60 Hz UI thread on slow or unreachable endpoints.
        for tab in tabs.iter_mut() {
            tab.poll_async_navigation();
            if !tab.browser.is_renderer_only() {
                tab.browser.tick();
            } else {
                tab.browser.pump_reporting_with_poll();
            }
        }

        // ── Draw ──────────────────────────────────────────────────────────
        let mut frame = strip
            .paint(&tabs.labels(), tabs.active_index())
            .to_u32_buffer();
        let tab = tabs.active_mut();
        let tab_id = tab.id;
        if !tab.browser.is_renderer_only() {
            let max_scroll =
                (tab.browser.document().content_height(width as f32) - height as f32).max(0.0);
            tab.scroll_y = tab.scroll_y.clamp(0.0, max_scroll);
        }

        // Hover is worked out against the tab on screen now, which may not
        // be the one the pointer was routed to earlier in the frame.
        let page_point = position.and_then(|(x, y)| {
            match route_window(&tab.toolbar, x, y, height, tab.scroll_y) {
                WindowPoint::Page { x, y } => Some((x, y)),
                _ => None,
            }
        });
        let hovered = if tab.browser.is_renderer_only() {
            None
        } else {
            page_point.and_then(|(x, y)| tab.browser.document().hit_test(x, y, width as f32))
        };
        let active = (is_mouse_down && press_on_page)
            .then(|| hovered.clone())
            .flatten();
        let pointer = PointerState {
            focused: active.clone().or(hovered.clone()),
            active,
            hovered,
        };

        #[cfg(target_os = "windows")]
        if let Some((cx, cy, ch)) = tab.ime_cursor_area(TAB_STRIP_HEIGHT, TOOLBAR_HEIGHT, width) {
            window.set_ime_cursor_area(cx, cy, ch);
        }
        let navigation = tab.navigation();
        let bar = tab
            .toolbar
            .paint(&tab.browser.url().to_string(), navigation);
        if let Some(pool) = sandbox_pool.as_deref_mut() {
            let current_generation = tab.browser.renderer_generation();
            let cached_same_generation = sandbox_frames
                .get(&tab_id)
                .is_some_and(|(generation, _, _, _)| *generation == current_generation);
            let cached_exact_viewport = sandbox_frames.get(&tab_id).is_some_and(
                |(generation, cached_width, cached_height, _)| {
                    *generation == current_generation
                        && *cached_width == width
                        && *cached_height == height
                },
            );

            if !cached_exact_viewport {
                renderer_workers.insert(tab_id);
                renderer_tabs.insert(tab_id);
                let rendered = if cached_same_generation {
                    match dispatch_sandboxed_input(
                        pool,
                        tab,
                        RendererInputEvent::Scroll { delta_y: 0 },
                        width,
                        height,
                        &mut clipboard,
                    ) {
                        Ok(TabInputOutcome::Rendered(outcome)) => {
                            update_sandbox_wakeup(
                                &mut sandbox_wakeups,
                                tab_id,
                                outcome.next_wakeup_ms,
                                Instant::now(),
                            );
                            Ok(rgba_to_u32_pixels(&outcome.rgba_pixels))
                        }
                        Ok(TabInputOutcome::NavigationRequested(_)) => {
                            Err("unexpected navigation request during viewport repaint".into())
                        }
                        Ok(TabInputOutcome::FormSubmission(_)) => {
                            Err("unexpected form submission during viewport repaint".into())
                        }
                        Err(error) => Err(error),
                    }
                } else {
                    render_sandboxed_tab(pool, tab, width, height).map(|outcome| {
                        update_sandbox_wakeup(
                            &mut sandbox_wakeups,
                            tab_id,
                            outcome.next_wakeup_ms,
                            Instant::now(),
                        );
                        rgba_to_u32_pixels(&outcome.rgba_pixels)
                    })
                };

                match rendered {
                    Ok(pixels) => {
                        sandbox_frames.insert(tab_id, (current_generation, width, height, pixels));
                    }
                    Err(error) => {
                        notice = Some(format!("Sandboxed renderer failed: {error}"));
                        let _ = pool.recover_tab(tab_id);
                        sandbox_frames.remove(&tab_id);
                        renderer_tabs.remove(&tab_id);
                        sandbox_wakeups.remove(&tab_id);
                    }
                }
            }

            frame.extend(bar.to_u32_buffer());
            if let Some((_, _, _, pixels)) = sandbox_frames.get(&tab_id) {
                frame.extend(pixels.iter().copied());
            } else {
                frame.extend(Canvas::new(width, height, Color::rgb(255, 255, 255)).to_u32_buffer());
            }
        } else {
            let page = tab.browser.render(width, height, tab.scroll_y, &pointer);
            frame.extend(compose(&bar, &page));
        }
        window.update_with_buffer(&frame, width, window_height)?;

        let status = match &notice {
            Some(notice) => format!("{notice} — {}", tabs.active().status()),
            None => tabs.active().status(),
        };
        if status != title {
            window.set_title(&status);
            title = status;
        }
    }
    Ok(tabs.into_active())
}

/// Carry out a tab-strip click or tab shortcut. Returns false when the last
/// tab was closed, which closes the window.
fn apply_tab_command(
    tabs: &mut Tabs,
    strip: &mut TabStrip,
    command: TabCommand,
    open_tab: &impl Fn() -> Result<Browser, LoadError>,
    notice: &mut Option<String>,
) -> bool {
    *notice = None;
    let count = tabs.len();
    let applied = tabs.apply(command, strip.capacity(), open_tab);
    if tabs.len() != count {
        // A press armed on the strip names a tab by index, which now points
        // at a different tab; its release must not close that one.
        strip.cancel_press();
    }
    match applied {
        Applied::Continue => true,
        Applied::Notice(message) => {
            *notice = Some(message);
            true
        }
        Applied::CloseWindow => false,
    }
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use browser_engine::{
        layout::Rect,
        net::{MemoryLoader, Url},
    };

    #[test]
    fn sandbox_wakeup_scheduler_is_idle_until_a_bounded_deadline() {
        let mut wakeups = HashMap::new();
        let now = Instant::now();
        assert!(!sandbox_wakeup_is_due(&wakeups, 7, now));
        update_sandbox_wakeup(&mut wakeups, 7, Some(16), now);
        assert!(!sandbox_wakeup_is_due(
            &wakeups,
            7,
            now + Duration::from_millis(15)
        ));
        assert!(sandbox_wakeup_is_due(
            &wakeups,
            7,
            now + Duration::from_millis(16)
        ));
        update_sandbox_wakeup(&mut wakeups, 7, None, now);
        assert!(!sandbox_wakeup_is_due(
            &wakeups,
            7,
            now + Duration::from_secs(1)
        ));
    }

    #[test]
    fn sandboxed_renderer_window_options_are_accepted() {
        let options = parse_options(
            vec![
                "--sandboxed-renderer".to_string(),
                "--window".to_string(),
                "--quiet".to_string(),
            ]
            .into_iter(),
        )
        .unwrap();
        assert!(options.sandboxed_renderer);
        assert!(options.show_window);
        assert_eq!(sandboxed_options_error(&options), None);
    }

    #[test]
    fn sandboxed_renderer_still_rejects_broker_dom_diagnostics() {
        let options = parse_options(
            vec!["--sandboxed-renderer".to_string(), "--stats".to_string()].into_iter(),
        )
        .unwrap();
        assert!(sandboxed_options_error(&options).is_some());
    }

    const WIDTH: usize = 800;

    fn browser(url: &str) -> Browser {
        let mut site = MemoryLoader::new();
        for page in ["a", "b", "c"] {
            site.insert(
                format!("demo:///{page}.html"),
                format!("<title>{page}</title>"),
            );
        }
        Browser::open(Box::new(site), &Url::parse(url).unwrap()).unwrap()
    }

    /// Tabs a, b, c with a active.
    fn three_tabs() -> Tabs {
        let mut tabs = Tabs::new(browser("demo:///a.html"), WIDTH);
        tabs.open(browser("demo:///b.html"));
        tabs.open(browser("demo:///c.html"));
        tabs.select(0);
        tabs
    }

    fn labels(tabs: &Tabs) -> Vec<String> {
        tabs.labels()
    }

    fn center(rect: Rect) -> (f32, f32) {
        (rect.x + rect.width / 2.0, rect.y + rect.height / 2.0)
    }

    fn no_tab() -> Result<Browser, LoadError> {
        panic!("no tab should be opened")
    }

    fn apply(tabs: &mut Tabs, strip: &mut TabStrip, command: TabCommand) -> bool {
        apply_tab_command(tabs, strip, command, &no_tab, &mut None)
    }

    #[test]
    fn closing_a_tab_mid_press_never_closes_the_tab_that_slid_under_the_pointer() {
        let mut tabs = three_tabs();
        let mut strip = TabStrip::new(WIDTH);
        // Press b's close button, Ctrl+W closes a, release on the same pixel.
        let (x, y) = center(strip.close_rect(1, 3));
        assert_eq!(strip.press(x, y, 3), None);
        assert!(apply(&mut tabs, &mut strip, TabCommand::Close(0)));
        assert_eq!(strip.release(x, y, tabs.len()), None);
        assert_eq!(labels(&tabs), ["b", "c"]);

        // Same with a middle press on b.
        let mut tabs = three_tabs();
        let (x, y) = center(strip.tab_rect(1, 3));
        strip.press_middle(x, y, 3);
        assert!(apply(&mut tabs, &mut strip, TabCommand::Close(0)));
        assert_eq!(strip.release_middle(x, y, tabs.len()), None);
        assert_eq!(labels(&tabs), ["b", "c"]);
    }

    #[test]
    fn opening_a_tab_mid_press_cancels_the_press_too() {
        let mut tabs = three_tabs();
        tabs.close(2);
        let mut strip = TabStrip::new(WIDTH);
        let (x, y) = center(strip.close_rect(1, 2));
        strip.press(x, y, 2);
        let opened = apply_tab_command(
            &mut tabs,
            &mut strip,
            TabCommand::New,
            &|| Ok(browser("demo:///c.html")),
            &mut None,
        );
        assert!(opened);
        assert_eq!(strip.release(x, y, tabs.len()), None);
        assert_eq!(labels(&tabs), ["a", "b", "c"]);
    }

    #[test]
    fn commands_that_keep_the_tabs_leave_a_press_armed() {
        // Switching tabs moves no tab, so the press still names the tab it
        // was made on and its release closes exactly that tab.
        let mut tabs = three_tabs();
        let mut strip = TabStrip::new(WIDTH);
        let (x, y) = center(strip.close_rect(1, 3));
        strip.press(x, y, 3);
        assert!(apply(&mut tabs, &mut strip, TabCommand::Next));
        let release = strip.release(x, y, tabs.len());
        assert_eq!(release, Some(TabCommand::Close(1)));
        assert!(apply(&mut tabs, &mut strip, release.unwrap()));
        assert_eq!(labels(&tabs), ["a", "c"]);

        // A new tab refused at capacity adds nothing, so a middle press
        // survives it and still closes the tab it was made on.
        let mut narrow = TabStrip::new(200);
        assert_eq!(narrow.capacity(), 2);
        let (x, y) = center(narrow.tab_rect(1, 2));
        narrow.press_middle(x, y, 2);
        let mut notice = None;
        assert!(apply_tab_command(
            &mut tabs,
            &mut narrow,
            TabCommand::New,
            &no_tab,
            &mut notice
        ));
        assert!(notice.is_some_and(|n| n.contains("Tab limit")));
        assert_eq!(
            narrow.release_middle(x, y, tabs.len()),
            Some(TabCommand::Close(1))
        );
    }

    #[test]
    fn closing_the_last_tab_reports_that_the_window_closes() {
        let mut tabs = Tabs::new(browser("demo:///a.html"), WIDTH);
        let mut strip = TabStrip::new(WIDTH);
        assert!(!apply(&mut tabs, &mut strip, TabCommand::Close(0)));
    }

    #[test]
    fn e4_sync_window_size_updates_viewport_and_routes_resized_page_coordinates() {
        let mut site = MemoryLoader::new();
        site.insert(
            "demo:///resize.html",
            r#"<!doctype html><html><head><title>Init</title><style>
                html, body { margin: 0; padding: 0; }
                #b { display: block; width: 120px; height: 40px; margin-left: 50%; margin-top: 10px; }
            </style></head><body><input id="b"><script>
                let b = document.getElementById("b");
                b.addEventListener("focus", function() {
                    document.querySelector("title").textContent = "FocusedB";
                });
            </script></body></html>"#,
        );
        let b = Browser::open(Box::new(site), &Url::parse("demo:///resize.html").unwrap()).unwrap();
        let mut width = 800;
        let mut height = 600;
        let mut tabs = Tabs::new(b, width);
        let mut strip = TabStrip::new(width);

        // At width=800, #b starts at x=400, so page x=280 misses #b.
        if let WindowPoint::Page { x, y } =
            route_window(&tabs.active().toolbar, 280.0, 88.0, height, 0.0)
        {
            tabs.active_mut().browser.click_at(x, y, width as f32);
        }
        assert_ne!(
            tabs.active().browser.document().title().as_deref(),
            Some("FocusedB")
        );

        // After resizing client area to 500x468, viewport becomes 500x400 and #b starts at x=250.
        let win_h = sync_window_size((500, 468), &mut width, &mut height, &mut strip, &mut tabs);
        assert_eq!((width, height, win_h), (500, 400, 468));

        if let WindowPoint::Page { x, y } =
            route_window(&tabs.active().toolbar, 280.0, 88.0, height, 0.0)
        {
            tabs.active_mut().browser.click_at(x, y, width as f32);
        }
        assert_eq!(
            tabs.active().browser.document().title().as_deref(),
            Some("FocusedB")
        );
    }
}
