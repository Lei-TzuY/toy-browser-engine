use std::time::Duration;

use browser_engine::broker::{BrokerResourceMediator, TabRendererPool, TabSecurityContext};
use browser_engine::ipc::RendererInputEvent;
use browser_engine::net::{DefaultLoader, MemoryLoader, Url};
use browser_engine::Browser;

fn input_page_loader() -> DefaultLoader {
    let mut memory = MemoryLoader::new();
    memory.insert(
        "demo:///input.html",
        concat!(
            "<html><head><style>",
            "body{margin:0;background:#ffffff;color:#111111}",
            "input{width:180px;height:32px;font-size:20px}",
            "#output{font-size:24px;color:#123456}",
            "</style></head><body>",
            "<input id='field' value=''>",
            "<p id='output'>empty</p>",
            "<script>",
            "var field = document.getElementById('field');",
            "field.addEventListener('input', function(e) {",
            "document.getElementById('output').textContent = field.value;",
            "});",
            "</script></body></html>"
        ),
    );
    DefaultLoader::new().with_memory(memory)
}

#[test]
fn confined_renderer_keeps_document_and_input_state_across_ipc_calls() {
    let url = Url::parse("demo:///input.html").unwrap();
    let browser = Browser::open_sandboxed(Box::new(input_page_loader()), &url).unwrap();
    let source = browser.renderer_source_html().unwrap();
    let context = TabSecurityContext::from_document_url(
        9,
        browser.url().clone(),
        Some(browser.site()),
        browser.cookie_jar(),
        browser.hsts_cache(),
    );
    let mediator = BrokerResourceMediator::new(browser.loader_arc());
    let worker = std::path::PathBuf::from(env!("CARGO_BIN_EXE_renderer_worker"));
    let mut pool = TabRendererPool::new(worker, 1).with_timeout(Duration::from_secs(10));

    let initial = pool
        .render_tab(9, &context, Some(&mediator), source, "", 320, 200, true)
        .expect("initial page should render in the confined worker");
    assert!(pool.confinement(9).is_some_and(|report| report.confined));

    let focused = pool
        .dispatch_input_event(
            9,
            &context,
            Some(&mediator),
            RendererInputEvent::FocusAt { x: 10, y: 10 },
            320,
            200,
            true,
        )
        .expect("focus event should be dispatched");
    assert_eq!(focused.tab_id, 9);

    let key_down = pool
        .dispatch_input_event(
            9,
            &context,
            Some(&mediator),
            RendererInputEvent::KeyDown {
                key: "a".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            320,
            200,
            true,
        )
        .expect("key-down should reach the persistent Document");
    assert_ne!(
        key_down.sha256_hex, initial.sha256_hex,
        "typing into the focused input should mutate the page and fire its input listener"
    );

    let key_up = pool
        .dispatch_input_event(
            9,
            &context,
            Some(&mediator),
            RendererInputEvent::KeyUp {
                key: "a".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            320,
            200,
            true,
        )
        .expect("key-up should reach the same Document");
    assert_eq!(key_up.tab_id, 9);

    let preedit = pool
        .dispatch_input_event(
            9,
            &context,
            Some(&mediator),
            RendererInputEvent::ImePreedit {
                text: "\u{310a}\u{3127}".into(),
                cursor: 2,
            },
            320,
            200,
            true,
        )
        .expect("IME preedit should be retained in the worker");
    assert_ne!(preedit.sha256_hex, key_up.sha256_hex);

    let committed = pool
        .dispatch_input_event(
            9,
            &context,
            Some(&mediator),
            RendererInputEvent::ImeCommit {
                text: "\u{6e2c}\u{8a66}".into(),
            },
            320,
            200,
            true,
        )
        .expect("IME commit should mutate the focused input");
    assert_ne!(committed.sha256_hex, preedit.sha256_hex);
}

#[test]
fn confined_renderer_click_dispatches_script_and_broker_navigation_request() {
    use browser_engine::broker::TabInputOutcome;

    let mut memory = MemoryLoader::new();
    memory.insert(
        "demo:///click.html",
        concat!(
            "<html><head><style>",
            "body{margin:0}button{display:block;width:120px;height:40px}",
            "a{display:block;margin-top:20px;height:40px}",
            "</style></head><body>",
            "<button id='change' type='button'>change</button>",
            "<p id='result'>before</p>",
            "<a id='next' href='two.html' referrerpolicy='no-referrer' rel='noreferrer'>next</a>",
            "<script>",
            "document.getElementById('change').addEventListener('click',function(){",
            "document.getElementById('result').textContent='after';});",
            "</script></body></html>"
        ),
    );
    memory.insert(
        "demo:///two.html",
        "<title>TWO_RENDERER_OWNED</title><p>second page</p>",
    );
    let loader = DefaultLoader::new().with_memory(memory);
    let click_url = Url::parse("demo:///click.html").unwrap();
    let mut browser = Browser::open_sandboxed(Box::new(loader), &click_url).unwrap();
    let context = TabSecurityContext::from_document_url(
        19,
        browser.url().clone(),
        Some(browser.site()),
        browser.cookie_jar(),
        browser.hsts_cache(),
    );
    let mediator = BrokerResourceMediator::new(browser.loader_arc());
    let worker = std::path::PathBuf::from(env!("CARGO_BIN_EXE_renderer_worker"));
    let mut pool = TabRendererPool::new(worker, 1).with_timeout(Duration::from_secs(10));

    let initial = pool
        .render_tab(
            19,
            &context,
            Some(&mediator),
            browser.renderer_source_html().unwrap(),
            "",
            320,
            200,
            true,
        )
        .unwrap();

    let button = pool
        .dispatch_input_event_with_action(
            19,
            &context,
            Some(&mediator),
            RendererInputEvent::ClickAt {
                x: 5,
                y: 5,
                shift: false,
            },
            320,
            200,
            true,
        )
        .expect("button click should dispatch in the confined Worker");
    let button_frame = match button {
        TabInputOutcome::Rendered(frame) => frame,
        other => panic!("button click unexpectedly requested navigation: {other:?}"),
    };
    assert_ne!(
        button_frame.sha256_hex, initial.sha256_hex,
        "click listener should mutate the page inside the Worker"
    );

    let link = pool
        .dispatch_input_event_with_action(
            19,
            &context,
            Some(&mediator),
            RendererInputEvent::ClickAt {
                x: 5,
                y: 120,
                shift: false,
            },
            320,
            200,
            true,
        )
        .expect("link click should return a Broker navigation request");
    let request = match link {
        TabInputOutcome::NavigationRequested(request) => request,
        TabInputOutcome::Rendered(frame) => {
            panic!(
                "link click did not navigate; resulting frame {}",
                frame.sha256_hex
            )
        }
        TabInputOutcome::FormSubmission(_) => {
            panic!("link click unexpectedly returned a form submission")
        }
    };
    assert_eq!(request.tab_id, 19);
    assert_eq!(request.url, Url::parse("demo:///two.html").unwrap());
    assert_eq!(request.referrerpolicy.as_deref(), Some("no-referrer"));
    assert_eq!(request.rel.as_deref(), Some("noreferrer"));

    browser
        .follow_link_with_policy(&request.url, request.referrerpolicy, request.rel)
        .expect("Broker should perform the top-level navigation");
    assert_eq!(browser.url(), &Url::parse("demo:///two.html").unwrap());
    assert!(browser
        .renderer_source_html()
        .unwrap()
        .contains("TWO_RENDERER_OWNED"));
    assert!(browser.document().title().is_none());
}
