use std::time::Duration;

use browser_engine::broker::{
    BrokerResourceMediator, TabInputOutcome, TabRendererPool, TabSecurityContext,
};
use browser_engine::browser::ClickOutcome;
use browser_engine::forms::SubmissionMethod;
use browser_engine::ipc::RendererInputEvent;
use browser_engine::net::{
    static_fetch, DefaultLoader, FetchError, FetchRequest, FetchResponse, LoadError, MemoryLoader,
    Method, Resource, ResourceLoader, Url,
};
use browser_engine::Browser;

struct PostAwareLoader {
    memory: MemoryLoader,
    post_capture: std::sync::Arc<std::sync::Mutex<Option<(String, Vec<u8>)>>>,
    response_html: Vec<u8>,
}

impl ResourceLoader for PostAwareLoader {
    fn load(&self, url: &Url) -> Result<Resource, LoadError> {
        self.memory.load(url)
    }

    fn fetch(&self, request: &FetchRequest) -> Result<FetchResponse, FetchError> {
        if request.method == Method::Post {
            let content_type = request.headers.get("content-type").unwrap_or_default();
            let body = request.body.clone().unwrap_or_default();
            *self.post_capture.lock().unwrap() = Some((content_type, body));
            return Ok(FetchResponse::synthetic(
                request.url.clone(),
                200,
                Some("text/html"),
                self.response_html.clone(),
            ));
        }
        static_fetch(|url| self.memory.load(url), request)
    }

    fn fetch_once(&self, request: &FetchRequest) -> Result<FetchResponse, FetchError> {
        self.fetch(request)
    }
}

fn setup_form_page(
    page_html: &str,
    result_url: &str,
    result_html: &str,
) -> (
    Browser,
    TabSecurityContext,
    BrokerResourceMediator,
    TabRendererPool,
) {
    let mut memory = MemoryLoader::new();
    memory.insert("demo:///form.html", page_html);
    memory.insert(result_url, result_html);
    let loader = DefaultLoader::new().with_memory(memory);
    let page_url = Url::parse("demo:///form.html").unwrap();
    let browser = Browser::open_sandboxed(Box::new(loader), &page_url).unwrap();
    let context = TabSecurityContext::from_document_url(
        51,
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

fn render_initial(
    browser: &Browser,
    context: &TabSecurityContext,
    mediator: &BrokerResourceMediator,
    pool: &mut TabRendererPool,
) {
    pool.render_tab(
        context.tab_id,
        context,
        Some(mediator),
        browser.renderer_source_html().unwrap(),
        "",
        320,
        200,
        true,
    )
    .expect("sandboxed form page should render");
}

fn click_submit(
    context: &TabSecurityContext,
    mediator: &BrokerResourceMediator,
    pool: &mut TabRendererPool,
) -> browser_engine::forms::Submission {
    match pool
        .dispatch_input_event_with_action(
            context.tab_id,
            context,
            Some(mediator),
            RendererInputEvent::ClickAt {
                x: 12,
                y: 12,
                shift: false,
            },
            320,
            200,
            true,
        )
        .expect("submit button click should be handled")
    {
        TabInputOutcome::FormSubmission(submission) => submission,
        TabInputOutcome::Rendered(frame) => {
            panic!("submit button did not submit; frame={}", frame.sha256_hex)
        }
        TabInputOutcome::NavigationRequested(request) => {
            panic!(
                "submit button unexpectedly requested link navigation: {}",
                request.url
            )
        }
    }
}

#[test]
fn sandboxed_get_form_is_validated_serialized_and_submitted_by_broker() {
    let html = concat!(
        "<html><head><style>body{margin:0}button{display:block;width:120px;height:40px}</style></head>",
        "<body><form id='search' action='/results' method='get'>",
        "<input type='hidden' name='q' value='toy browser'>",
        "<button id='go' type='submit' name='intent' value='search'>Search</button>",
        "</form></body></html>"
    );
    let expected = Url::parse("demo:///results?q=toy+browser&intent=search").unwrap();
    let (mut browser, context, mediator, mut pool) = setup_form_page(
        html,
        "demo:///results?q=toy+browser&intent=search",
        "<title>FORM_RESULT_COMMITTED</title><p>results</p>",
    );
    render_initial(&browser, &context, &mediator, &mut pool);

    let submission = click_submit(&context, &mediator, &mut pool);
    assert_eq!(submission.method, SubmissionMethod::Get);
    assert_eq!(submission.url, expected);
    assert_eq!(
        submission.entries,
        vec![
            ("q".into(), "toy browser".into()),
            ("intent".into(), "search".into())
        ]
    );

    let generation = browser.renderer_generation();
    let outcome = browser.submit_renderer_form(submission);
    assert_eq!(outcome, ClickOutcome::Navigated(expected.clone()));
    assert_eq!(browser.url(), &expected);
    assert!(browser.renderer_generation() > generation);
    assert!(browser
        .renderer_source_html()
        .unwrap()
        .contains("FORM_RESULT_COMMITTED"));
}

#[test]
fn sandboxed_enter_key_uses_implicit_submitter_and_returns_form_request() {
    let html = concat!(
        "<html><head><style>body{margin:0}input{display:block;width:180px;height:32px}</style></head>",
        "<body><form action='/results' method='get'>",
        "<input id='q' name='q' value='enter path'>",
        "<button type='submit' name='intent' value='implicit'>Go</button>",
        "</form></body></html>"
    );
    let (browser, context, mediator, mut pool) = setup_form_page(
        html,
        "demo:///results?q=enter+path&intent=implicit",
        "<title>ENTER_RESULT</title>",
    );
    render_initial(&browser, &context, &mediator, &mut pool);

    pool.dispatch_input_event(
        context.tab_id,
        &context,
        Some(&mediator),
        RendererInputEvent::FocusAt { x: 12, y: 12 },
        320,
        200,
        true,
    )
    .expect("text input should receive focus");
    let result = pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            Some(&mediator),
            RendererInputEvent::KeyDown {
                key: "Enter".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            320,
            200,
            true,
        )
        .expect("Enter should be handled");

    match result {
        TabInputOutcome::FormSubmission(submission) => {
            assert_eq!(submission.method, SubmissionMethod::Get);
            assert_eq!(
                submission.url,
                Url::parse("demo:///results?q=enter+path&intent=implicit").unwrap()
            );
        }
        other => panic!("Enter did not produce a form submission: {other:?}"),
    }
}

#[test]
fn sandboxed_invalid_required_control_blocks_submission_and_focuses_first_invalid() {
    let html = concat!(
        "<html><head><style>body{margin:0}button{display:block;width:120px;height:40px}</style></head>",
        "<body><form action='/results' method='get'>",
        "<input id='required' name='q' required>",
        "<button type='submit'>Search</button>",
        "</form></body></html>"
    );
    let (browser, context, mediator, mut pool) =
        setup_form_page(html, "demo:///results", "<title>SHOULD_NOT_LOAD</title>");
    render_initial(&browser, &context, &mediator, &mut pool);

    let outcome = pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            Some(&mediator),
            RendererInputEvent::ClickAt {
                x: 12,
                y: 12,
                shift: false,
            },
            320,
            200,
            true,
        )
        .expect("invalid submit attempt should be handled without crashing");

    assert!(
        matches!(outcome, TabInputOutcome::Rendered(_)),
        "invalid required field must block the default submission: {outcome:?}"
    );
    assert_eq!(browser.url(), &Url::parse("demo:///form.html").unwrap());
}

#[test]
fn sandboxed_post_form_is_dispatched_by_broker_as_urlencoded_request() {
    let html = concat!(
        "<html><head><style>body{margin:0}button{display:block;width:120px;height:40px}</style></head>",
        "<body><form action='/submit' method='post'>",
        "<input type='hidden' name='q' value='post payload'>",
        "<button type='submit' name='intent' value='save'>Save</button>",
        "</form></body></html>"
    );
    let expected = Url::parse("demo:///submit").unwrap();
    let mut memory = MemoryLoader::new();
    memory.insert("demo:///form.html", html);
    let post_capture = std::sync::Arc::new(std::sync::Mutex::new(None));
    let loader = PostAwareLoader {
        memory,
        post_capture: post_capture.clone(),
        response_html: b"<title>POST_RESULT_COMMITTED</title><p>saved</p>".to_vec(),
    };
    let page_url = Url::parse("demo:///form.html").unwrap();
    let mut browser = Browser::open_sandboxed(Box::new(loader), &page_url).unwrap();
    let context = TabSecurityContext::from_document_url(
        51,
        browser.url().clone(),
        Some(browser.site()),
        browser.cookie_jar(),
        browser.hsts_cache(),
    );
    let mediator = BrokerResourceMediator::new(browser.loader_arc());
    let worker = std::path::PathBuf::from(env!("CARGO_BIN_EXE_renderer_worker"));
    let mut pool = TabRendererPool::new(worker, 1).with_timeout(Duration::from_secs(10));
    render_initial(&browser, &context, &mediator, &mut pool);

    let submission = click_submit(&context, &mediator, &mut pool);
    assert_eq!(submission.method, SubmissionMethod::Post);
    assert_eq!(submission.url, expected);
    assert_eq!(
        submission.entries,
        vec![
            ("q".into(), "post payload".into()),
            ("intent".into(), "save".into())
        ]
    );

    let outcome = browser.submit_renderer_form(submission);
    assert_eq!(outcome, ClickOutcome::Navigated(expected.clone()));
    assert_eq!(browser.url(), &expected);
    assert_eq!(
        post_capture.lock().unwrap().as_ref(),
        Some(&(
            "application/x-www-form-urlencoded; charset=UTF-8".to_string(),
            b"q=post+payload&intent=save".to_vec()
        ))
    );
    assert!(browser
        .renderer_source_html()
        .unwrap()
        .contains("POST_RESULT_COMMITTED"));
}

#[test]
fn programmatic_form_submit_inside_click_handler_uses_broker_submission_path() {
    let html = concat!(
        "<html><head><style>body{margin:0}button{display:block;width:120px;height:40px}</style></head>",
        "<body><form id='f' action='/results' method='get'>",
        "<input type='hidden' name='q' value='script submit'>",
        "<button id='trigger' type='button'>Trigger</button>",
        "</form><script>",
        "document.getElementById('trigger').addEventListener('click', function(){",
        "document.getElementById('f').submit();",
        "});",
        "</script></body></html>"
    );
    let expected = Url::parse("demo:///results?q=script+submit").unwrap();
    let (mut browser, context, mediator, mut pool) = setup_form_page(
        html,
        "demo:///results?q=script+submit",
        "<title>PROGRAMMATIC_RESULT_COMMITTED</title>",
    );
    render_initial(&browser, &context, &mediator, &mut pool);

    let submission = click_submit(&context, &mediator, &mut pool);
    assert_eq!(submission.method, SubmissionMethod::Get);
    assert_eq!(submission.url, expected);
    let outcome = browser.submit_renderer_form(submission);
    assert_eq!(outcome, ClickOutcome::Navigated(expected));
    assert!(browser
        .renderer_source_html()
        .unwrap()
        .contains("PROGRAMMATIC_RESULT_COMMITTED"));
}

#[test]
fn implicit_enter_does_not_submit_multiple_text_fields_without_a_submit_button() {
    let html = concat!(
        "<html><head><style>body{margin:0}input{display:block;width:180px;height:32px}</style></head>",
        "<body><form action='/results' method='get'>",
        "<input id='first' name='first' value='one'>",
        "<input id='second' name='second' value='two'>",
        "</form></body></html>"
    );
    let (browser, context, mediator, mut pool) =
        setup_form_page(html, "demo:///results", "<title>SHOULD_NOT_LOAD</title>");
    render_initial(&browser, &context, &mediator, &mut pool);
    pool.dispatch_input_event(
        context.tab_id,
        &context,
        Some(&mediator),
        RendererInputEvent::FocusAt { x: 12, y: 12 },
        320,
        200,
        true,
    )
    .expect("first text input should receive focus");

    let outcome = pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            Some(&mediator),
            RendererInputEvent::KeyDown {
                key: "Enter".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            320,
            200,
            true,
        )
        .expect("Enter should be handled without implicit submission");
    assert!(
        matches!(outcome, TabInputOutcome::Rendered(_)),
        "multiple blocking fields without a default submit button must not submit: {outcome:?}"
    );
    assert_eq!(browser.url(), &Url::parse("demo:///form.html").unwrap());
}

#[test]
fn implicit_enter_uses_default_submitter_with_multiple_text_fields() {
    let html = concat!(
        "<html><head><style>body{margin:0}input{display:block;width:180px;height:32px}button{display:block;width:120px;height:40px}</style></head>",
        "<body><form action='/results' method='get'>",
        "<input id='first' name='first' value='one'>",
        "<input id='second' name='second' value='two'>",
        "<button type='submit' name='intent' value='default'>Search</button>",
        "</form></body></html>"
    );
    let expected = Url::parse("demo:///results?first=one&second=two&intent=default").unwrap();
    let (browser, context, mediator, mut pool) =
        setup_form_page(html, "demo:///results", "<title>RESULT</title>");
    render_initial(&browser, &context, &mediator, &mut pool);
    pool.dispatch_input_event(
        context.tab_id,
        &context,
        Some(&mediator),
        RendererInputEvent::FocusAt { x: 12, y: 12 },
        320,
        200,
        true,
    )
    .expect("first text input should receive focus");

    let outcome = pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            Some(&mediator),
            RendererInputEvent::KeyDown {
                key: "Enter".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            320,
            200,
            true,
        )
        .expect("Enter should use the default submit button");
    match outcome {
        TabInputOutcome::FormSubmission(submission) => {
            assert_eq!(submission.url, expected);
            assert_eq!(
                submission.entries,
                vec![
                    ("first".into(), "one".into()),
                    ("second".into(), "two".into()),
                    ("intent".into(), "default".into())
                ]
            );
        }
        other => panic!("Enter did not use the default submit button: {other:?}"),
    }
    assert_eq!(browser.url(), &Url::parse("demo:///form.html").unwrap());
}

#[test]
fn implicit_enter_does_not_skip_disabled_default_submit_button() {
    let html = concat!(
        "<html><head><style>body{margin:0}input{display:block;width:180px;height:32px}button{display:block;width:120px;height:40px}</style></head>",
        "<body><form action='/results' method='get'>",
        "<input id='q' name='q' value='one'>",
        "<button type='submit' disabled name='intent' value='disabled'>Disabled</button>",
        "<button type='submit' name='intent' value='enabled'>Enabled</button>",
        "</form></body></html>"
    );
    let (browser, context, mediator, mut pool) =
        setup_form_page(html, "demo:///results", "<title>SHOULD_NOT_LOAD</title>");
    render_initial(&browser, &context, &mediator, &mut pool);
    pool.dispatch_input_event(
        context.tab_id,
        &context,
        Some(&mediator),
        RendererInputEvent::FocusAt { x: 12, y: 12 },
        320,
        200,
        true,
    )
    .expect("text input should receive focus");

    let outcome = pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            Some(&mediator),
            RendererInputEvent::KeyDown {
                key: "Enter".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            320,
            200,
            true,
        )
        .expect("Enter should not skip the disabled default submit button");
    assert!(
        matches!(outcome, TabInputOutcome::Rendered(_)),
        "disabled default submit button must suppress implicit submission: {outcome:?}"
    );
    assert_eq!(browser.url(), &Url::parse("demo:///form.html").unwrap());
}

#[test]
fn enter_on_submit_button_runs_validation_and_returns_submitter_data() {
    let html = concat!(
        "<html><head><style>body{margin:0}button{display:block;width:120px;height:40px}</style></head>",
        "<body><form action='/results' method='get'>",
        "<input type='hidden' name='q' value='button enter'>",
        "<button id='go' type='submit' name='intent' value='keyboard'>Go</button>",
        "</form></body></html>"
    );
    let (browser, context, mediator, mut pool) = setup_form_page(
        html,
        "demo:///results?q=button+enter&intent=keyboard",
        "<title>BUTTON_ENTER_RESULT</title>",
    );
    render_initial(&browser, &context, &mediator, &mut pool);
    pool.dispatch_input_event(
        context.tab_id,
        &context,
        Some(&mediator),
        RendererInputEvent::FocusAt { x: 12, y: 12 },
        320,
        200,
        true,
    )
    .expect("submit button should receive focus");

    let outcome = pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            Some(&mediator),
            RendererInputEvent::KeyDown {
                key: "Enter".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            320,
            200,
            true,
        )
        .expect("Enter on submit button should be handled");

    match outcome {
        TabInputOutcome::FormSubmission(submission) => {
            assert_eq!(submission.method, SubmissionMethod::Get);
            assert_eq!(
                submission.url,
                Url::parse("demo:///results?q=button+enter&intent=keyboard").unwrap()
            );
        }
        other => panic!("submit-button Enter did not submit: {other:?}"),
    }
}


#[test]
fn unmodified_space_on_submit_button_uses_the_broker_submission_path() {
    let html = concat!(
        "<html><head><style>body{margin:0}button{display:block;width:120px;height:40px}</style></head>",
        "<body><form action='/results' method='get'>",
        "<input type='hidden' name='q' value='button space'>",
        "<button id='go' type='submit' name='intent' value='keyboard'>Go</button>",
        "</form></body></html>"
    );
    let (browser, context, mediator, mut pool) = setup_form_page(
        html,
        "demo:///results?q=button+space&intent=keyboard",
        "<title>BUTTON_SPACE_RESULT</title>",
    );
    render_initial(&browser, &context, &mediator, &mut pool);
    pool.dispatch_input_event(
        context.tab_id,
        &context,
        Some(&mediator),
        RendererInputEvent::FocusAt { x: 12, y: 12 },
        320,
        200,
        true,
    )
    .expect("submit button should receive focus");

    let outcome = pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            Some(&mediator),
            RendererInputEvent::KeyDown {
                key: " ".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            320,
            200,
            true,
        )
        .expect("unmodified Space on submit button should be handled");

    match outcome {
        TabInputOutcome::FormSubmission(submission) => {
            assert_eq!(submission.method, SubmissionMethod::Get);
            assert_eq!(
                submission.url,
                Url::parse("demo:///results?q=button+space&intent=keyboard").unwrap()
            );
        }
        other => panic!("submit-button Space did not submit: {other:?}"),
    }
}
