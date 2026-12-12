use std::time::{Duration, Instant};

use browser_engine::{
    async_nav::AsyncNavOutcome,
    net::{MemoryLoader, Url},
    Browser,
};

fn sandbox_site() -> MemoryLoader {
    let mut loader = MemoryLoader::new();
    loader.insert(
        "demo:///one.html",
        "<title>ONE_SHOULD_STAY_IN_RENDERER</title><p>first page</p>",
    );
    loader.insert(
        "demo:///two.html",
        "<title>TWO_SHOULD_STAY_IN_RENDERER</title><p>second page</p>",
    );
    loader
}

fn assert_shadow_document_is_empty(browser: &Browser, forbidden: &str) {
    assert!(browser.is_renderer_only());
    assert!(browser.document().title().is_none());
    let shadow = browser_engine::script::dom_api::outer_html(&browser.document().dom);
    assert!(
        !shadow.contains(forbidden),
        "page markup leaked into the Broker shadow Document: {shadow}"
    );
}

#[test]
fn sandboxed_browser_keeps_initial_and_navigated_html_out_of_broker_dom() {
    let one = Url::parse("demo:///one.html").unwrap();
    let two = Url::parse("demo:///two.html").unwrap();
    let mut browser = Browser::open_sandboxed(Box::new(sandbox_site()), &one).unwrap();
    let initial_generation = browser.renderer_generation();
    assert_eq!(initial_generation, 1);

    assert_eq!(
        browser.renderer_source_html(),
        Some("<title>ONE_SHOULD_STAY_IN_RENDERER</title><p>first page</p>")
    );
    assert_shadow_document_is_empty(&browser, "ONE_SHOULD_STAY_IN_RENDERER");

    browser.navigate(&two).unwrap();
    assert_eq!(browser.url(), &two);
    let two_generation = browser.renderer_generation();
    assert!(two_generation > initial_generation);
    assert!(browser
        .renderer_source_html()
        .unwrap()
        .contains("TWO_SHOULD_STAY_IN_RENDERER"));
    assert_shadow_document_is_empty(&browser, "TWO_SHOULD_STAY_IN_RENDERER");

    assert!(browser.back());
    assert_eq!(browser.url(), &one);
    let back_generation = browser.renderer_generation();
    assert!(back_generation > two_generation);
    assert!(browser
        .renderer_source_html()
        .unwrap()
        .contains("ONE_SHOULD_STAY_IN_RENDERER"));
    assert_shadow_document_is_empty(&browser, "ONE_SHOULD_STAY_IN_RENDERER");

    assert!(browser.forward());
    assert_eq!(browser.url(), &two);
    let forward_generation = browser.renderer_generation();
    assert!(forward_generation > back_generation);
    assert!(browser
        .renderer_source_html()
        .unwrap()
        .contains("TWO_SHOULD_STAY_IN_RENDERER"));
    assert_shadow_document_is_empty(&browser, "TWO_SHOULD_STAY_IN_RENDERER");

    browser.reload().unwrap();
    assert!(browser.renderer_generation() > forward_generation);
    assert_shadow_document_is_empty(&browser, "TWO_SHOULD_STAY_IN_RENDERER");
}

#[test]
fn sandboxed_async_navigation_commits_source_without_parsing_in_broker() {
    let one = Url::parse("demo:///one.html").unwrap();
    let two = Url::parse("demo:///two.html").unwrap();
    let mut browser = Browser::open_sandboxed(Box::new(sandbox_site()), &one).unwrap();
    let initial_generation = browser.renderer_generation();
    let mut navigation = browser
        .begin_async_navigate(&two, 77)
        .unwrap()
        .expect("different-document navigation should be asynchronous");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match browser.poll_async_navigate(&mut navigation) {
            AsyncNavOutcome::Pending if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            AsyncNavOutcome::Committed(url) => {
                assert_eq!(url, two);
                break;
            }
            other => panic!("unexpected async navigation result: {other:?}"),
        }
    }

    assert_eq!(browser.url(), &two);
    assert!(browser.renderer_generation() > initial_generation);
    assert!(browser
        .renderer_source_html()
        .unwrap()
        .contains("TWO_SHOULD_STAY_IN_RENDERER"));
    assert_shadow_document_is_empty(&browser, "TWO_SHOULD_STAY_IN_RENDERER");
}
