use browser_engine::forms::{
    allows_implicit_submission, implicit_submitter, prepare_submission_with_submitter,
    submission_skips_validation,
    SubmissionMethod,
};
use browser_engine::html::parse_html;
use browser_engine::net::Url;
use browser_engine::script::dom_api;

#[test]
fn submitter_overrides_destination_method_and_contributes_its_value() {
    let dom = parse_html(
        r#"<form id="f" action="/save" method="post">
             <input name="title" value="Toy Browser">
             <button id="preview" name="intent" value="preview"
                     formaction="/preview" formmethod="get">Preview</button>
           </form>"#,
    );
    let form = dom_api::get_element_by_id(&dom, "f").unwrap();
    let preview = dom_api::get_element_by_id(&dom, "preview").unwrap();
    let base = Url::parse("http://example.test/editor").unwrap();

    let submission =
        prepare_submission_with_submitter(&dom, &form, Some(&preview), &base).unwrap();

    assert_eq!(submission.method, SubmissionMethod::Get);
    assert_eq!(
        submission.url.to_string(),
        "http://example.test/preview?title=Toy+Browser&intent=preview"
    );
}

#[test]
fn disabled_first_submit_button_remains_default_and_suppresses_implicit_submission() {
    let dom = parse_html(
        r#"<form id="f">
             <input name="q" required>
             <button disabled>disabled</button>
             <button id="draft" formnovalidate>Save draft</button>
             <button id="publish">Publish</button>
           </form>"#,
    );
    let form = dom_api::get_element_by_id(&dom, "f").unwrap();
    let draft = dom_api::get_element_by_id(&dom, "draft").unwrap();

    let disabled_default = implicit_submitter(&dom, &form).unwrap();
    assert!(
        dom_api::node_at(&dom, &disabled_default)
            .and_then(|node| node.as_element())
            .is_some_and(|element| element.is_disabled())
    );
    assert!(!allows_implicit_submission(&dom, &form));
    assert!(submission_skips_validation(&dom, &form, Some(&draft)));
}
