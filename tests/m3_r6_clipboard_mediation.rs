use std::time::Duration;

use browser_engine::broker::{
    BrokerResourceMediator, ClipboardAccess, TabInputOutcome, TabRendererPool, TabSecurityContext,
};
use browser_engine::ipc::RendererInputEvent;
use browser_engine::net::{DefaultLoader, MemoryLoader, Url};
use browser_engine::Browser;

struct TestClipboard {
    text: Option<String>,
    write_allowed: bool,
}

impl Default for TestClipboard {
    fn default() -> Self {
        Self {
            text: None,
            write_allowed: true,
        }
    }
}

impl ClipboardAccess for TestClipboard {
    fn get_text(&mut self) -> Option<String> {
        self.text.clone()
    }

    fn set_text(&mut self, text: &str) -> bool {
        if !self.write_allowed {
            return false;
        }
        self.text = Some(text.to_string());
        true
    }
}

fn setup() -> (
    Browser,
    TabSecurityContext,
    BrokerResourceMediator,
    TabRendererPool,
) {
    setup_page(
        concat!(
            "<html><head><style>body{margin:0}input{display:block;width:180px;height:32px}</style></head>",
            "<body><input id='field' value='hello'></body></html>"
        ),
        "demo:///clipboard.html",
        71,
    )
}

fn setup_page(
    html: &str,
    page_url: &str,
    tab_id: u64,
) -> (
    Browser,
    TabSecurityContext,
    BrokerResourceMediator,
    TabRendererPool,
) {
    let mut memory = MemoryLoader::new();
    memory.insert(page_url, html);
    let loader = DefaultLoader::new().with_memory(memory);
    let url = Url::parse(page_url).unwrap();
    let browser = Browser::open_sandboxed(Box::new(loader), &url).unwrap();
    let context = TabSecurityContext::from_document_url(
        tab_id,
        browser.url().clone(),
        Some(browser.site()),
        browser.cookie_jar(),
        browser.hsts_cache(),
    );
    let mediator = BrokerResourceMediator::new(browser.loader_arc());
    let worker = std::path::PathBuf::from(env!("CARGO_BIN_EXE_renderer_worker"));
    let pool = TabRendererPool::new(worker, 1).with_timeout(Duration::from_secs(10));
    (browser, context, mediator, pool)
}

fn dispatch(
    pool: &mut TabRendererPool,
    context: &TabSecurityContext,
    mediator: &BrokerResourceMediator,
    clipboard: &mut TestClipboard,
    event: RendererInputEvent,
) -> TabInputOutcome {
    pool.dispatch_input_event_with_action_and_clipboard(
        context.tab_id,
        context,
        Some(mediator),
        event,
        320,
        200,
        true,
        clipboard,
    )
    .expect("trusted input should complete through Broker clipboard mediation")
}

fn key(
    pool: &mut TabRendererPool,
    context: &TabSecurityContext,
    mediator: &BrokerResourceMediator,
    clipboard: &mut TestClipboard,
    key: &str,
    ctrl: bool,
) {
    let down = dispatch(
        pool,
        context,
        mediator,
        clipboard,
        RendererInputEvent::KeyDown {
            key: key.into(),
            shift: false,
            ctrl,
            alt: false,
        },
    );
    assert!(
        matches!(down, TabInputOutcome::Rendered(_)),
        "keydown: {down:?}"
    );
    let up = dispatch(
        pool,
        context,
        mediator,
        clipboard,
        RendererInputEvent::KeyUp {
            key: key.into(),
            shift: false,
            ctrl,
            alt: false,
        },
    );
    assert!(matches!(up, TabInputOutcome::Rendered(_)), "keyup: {up:?}");
}

#[test]
fn copy_cut_and_paste_roundtrip_through_broker_owned_clipboard() {
    let (browser, context, mediator, mut pool) = setup();
    let mut clipboard = TestClipboard::default();
    pool.render_tab(
        context.tab_id,
        &context,
        Some(&mediator),
        browser.renderer_source_html().unwrap(),
        "",
        320,
        200,
        true,
    )
    .expect("initial document should render");

    let focused = dispatch(
        &mut pool,
        &context,
        &mediator,
        &mut clipboard,
        RendererInputEvent::FocusAt { x: 12, y: 12 },
    );
    assert!(matches!(focused, TabInputOutcome::Rendered(_)));

    key(&mut pool, &context, &mediator, &mut clipboard, "a", true);
    key(&mut pool, &context, &mediator, &mut clipboard, "c", true);
    assert_eq!(clipboard.text.as_deref(), Some("hello"));

    key(&mut pool, &context, &mediator, &mut clipboard, "x", true);
    assert_eq!(clipboard.text.as_deref(), Some("hello"));

    // If cut left the selection/value intact, Ctrl+C would overwrite this sentinel.
    clipboard.text = Some("sentinel".into());
    key(&mut pool, &context, &mediator, &mut clipboard, "a", true);
    key(&mut pool, &context, &mediator, &mut clipboard, "c", true);
    assert_eq!(clipboard.text.as_deref(), Some("sentinel"));

    clipboard.text = Some("pasted ?".into());
    key(&mut pool, &context, &mediator, &mut clipboard, "v", true);
    key(&mut pool, &context, &mediator, &mut clipboard, "a", true);
    key(&mut pool, &context, &mediator, &mut clipboard, "c", true);
    assert_eq!(clipboard.text.as_deref(), Some("pasted ?"));
}

#[test]
fn password_selection_is_never_copied_to_system_clipboard() {
    let html = concat!(
        "<html><head><style>body{margin:0}input{display:block;width:180px;height:32px}</style></head>",
        "<body><input id='password' type='password' value='secret'></body></html>"
    );
    let mut memory = MemoryLoader::new();
    memory.insert("demo:///password.html", html);
    let loader = DefaultLoader::new().with_memory(memory);
    let url = Url::parse("demo:///password.html").unwrap();
    let browser = Browser::open_sandboxed(Box::new(loader), &url).unwrap();
    let context = TabSecurityContext::from_document_url(
        72,
        browser.url().clone(),
        Some(browser.site()),
        browser.cookie_jar(),
        browser.hsts_cache(),
    );
    let mediator = BrokerResourceMediator::new(browser.loader_arc());
    let worker = std::path::PathBuf::from(env!("CARGO_BIN_EXE_renderer_worker"));
    let mut pool = TabRendererPool::new(worker, 1).with_timeout(Duration::from_secs(10));
    let mut clipboard = TestClipboard {
        text: Some("unchanged".into()),
        write_allowed: true,
    };
    pool.render_tab(
        context.tab_id,
        &context,
        Some(&mediator),
        browser.renderer_source_html().unwrap(),
        "",
        320,
        200,
        true,
    )
    .expect("password document should render");
    let focused = dispatch(
        &mut pool,
        &context,
        &mediator,
        &mut clipboard,
        RendererInputEvent::FocusAt { x: 12, y: 12 },
    );
    assert!(matches!(focused, TabInputOutcome::Rendered(_)));
    key(&mut pool, &context, &mediator, &mut clipboard, "a", true);
    key(&mut pool, &context, &mediator, &mut clipboard, "c", true);
    assert_eq!(clipboard.text.as_deref(), Some("unchanged"));
}

#[test]
fn failed_clipboard_write_does_not_destroy_cut_selection() {
    let (browser, context, mediator, mut pool) = setup();
    let mut clipboard = TestClipboard {
        text: Some("sentinel".into()),
        write_allowed: false,
    };
    pool.render_tab(
        context.tab_id,
        &context,
        Some(&mediator),
        browser.renderer_source_html().unwrap(),
        "",
        320,
        200,
        true,
    )
    .expect("initial document should render");
    let focused = dispatch(
        &mut pool,
        &context,
        &mediator,
        &mut clipboard,
        RendererInputEvent::FocusAt { x: 12, y: 12 },
    );
    assert!(matches!(focused, TabInputOutcome::Rendered(_)));

    key(&mut pool, &context, &mediator, &mut clipboard, "a", true);
    key(&mut pool, &context, &mediator, &mut clipboard, "x", true);
    assert_eq!(clipboard.text.as_deref(), Some("sentinel"));

    clipboard.write_allowed = true;
    key(&mut pool, &context, &mediator, &mut clipboard, "a", true);
    key(&mut pool, &context, &mediator, &mut clipboard, "c", true);
    assert_eq!(
        clipboard.text.as_deref(),
        Some("hello"),
        "failed OS clipboard writes must not delete the selected value"
    );
}

#[test]
fn textarea_selection_roundtrips_newlines_through_broker_clipboard() {
    let html = concat!(
        "<html><head><style>body{margin:0}textarea{display:block;width:180px;height:80px}</style></head>",
        "<body><textarea id='field'>line one\nline two</textarea></body></html>"
    );
    let (browser, context, mediator, mut pool) = setup_page(html, "demo:///textarea.html", 74);
    let mut clipboard = TestClipboard::default();
    pool.render_tab(
        context.tab_id,
        &context,
        Some(&mediator),
        browser.renderer_source_html().unwrap(),
        "",
        320,
        200,
        true,
    )
    .expect("textarea document should render");
    let focused = dispatch(
        &mut pool,
        &context,
        &mediator,
        &mut clipboard,
        RendererInputEvent::FocusAt { x: 12, y: 12 },
    );
    assert!(matches!(focused, TabInputOutcome::Rendered(_)));
    key(&mut pool, &context, &mediator, &mut clipboard, "a", true);
    key(&mut pool, &context, &mediator, &mut clipboard, "c", true);
    assert_eq!(clipboard.text.as_deref(), Some("line one\nline two"));
}

#[test]
fn keydown_prevent_default_suppresses_clipboard_operation() {
    let html = concat!(
        "<html><head><style>body{margin:0}input{display:block;width:180px;height:32px}</style></head>",
        "<body><input id='field' value='hello'><script>",
        "document.getElementById('field').addEventListener('keydown', function(event) {",
        "if (event.ctrlKey && event.key === 'c') event.preventDefault();",
        "});</script></body></html>"
    );
    let (browser, context, mediator, mut pool) = setup_page(html, "demo:///prevent-copy.html", 75);
    let mut clipboard = TestClipboard {
        text: Some("unchanged".into()),
        write_allowed: true,
    };
    pool.render_tab(
        context.tab_id,
        &context,
        Some(&mediator),
        browser.renderer_source_html().unwrap(),
        "",
        320,
        200,
        true,
    )
    .expect("prevent-default document should render");
    let focused = dispatch(
        &mut pool,
        &context,
        &mediator,
        &mut clipboard,
        RendererInputEvent::FocusAt { x: 12, y: 12 },
    );
    assert!(matches!(focused, TabInputOutcome::Rendered(_)));
    key(&mut pool, &context, &mediator, &mut clipboard, "a", true);
    key(&mut pool, &context, &mediator, &mut clipboard, "c", true);
    assert_eq!(clipboard.text.as_deref(), Some("unchanged"));
}
