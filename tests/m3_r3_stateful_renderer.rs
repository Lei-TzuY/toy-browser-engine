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
