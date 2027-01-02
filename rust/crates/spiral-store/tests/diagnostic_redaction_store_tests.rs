//! End-to-end check for issue #5633: a synthetic failure carrying all four
//! secret categories (provider key, three-segment JWT, PEM private key,
//! standalone bearer value) is clean in the rendered prompt, the stored
//! span on disk, and the dashboard / JSON API serialization of the span.

use serde_json::{json, Map, Value};
use spiral_core::redact::{redact_diagnostic, REDACTED};
use spiral_core::runner::{render_builder_prompt, BuilderJob, RUNNER_PROMPT_MAX_CHARS};
use spiral_core::span::{span_id, Span, Stage};
use spiral_core::verify::{render_verifier_prompt, Criterion};
use spiral_store::trace::TraceStore;

const PROVIDER_KEY: &str = "sk-proj-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6AbCd";
const JWT: &str =
    "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiJzZXJ2aWNlIn0.c2lnbmF0dXJlLXNlY3JldC12YWx1ZQ";
const PEM_BODY: &str = "b3BlbnNzaC1rZXktdjEAAAAAAAAAENDTOENDSECRETKEYMATERIAL999888777";
const BEARER_VALUE: &str = "opaqueBearerValue9876543210";

fn synthetic_failure() -> String {
    format!(
        "ERROR 401 Unauthorized from model gateway\n\
         provider response: invalid api key {PROVIDER_KEY}\n\
         Authorization: Bearer {BEARER_VALUE}\n\
         standalone bearer {BEARER_VALUE} echoed twice\n\
         X-Api-Key: hyphenatedHeaderKey554433\n\
         jwt assertion: {JWT}\n\
         -----BEGIN OPENSSH PRIVATE KEY-----\n\
         {PEM_BODY}\n\
         -----END OPENSSH PRIVATE KEY-----\n\
         retry 1 of 3"
    )
}

fn assert_clean(label: &str, rendered: &str) {
    for secret in [
        PROVIDER_KEY,
        "Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6",
        JWT,
        "c2lnbmF0dXJlLXNlY3JldC12YWx1ZQ",
        BEARER_VALUE,
        PEM_BODY,
        "SECRETKEYMATERIAL999888777",
        "hyphenatedHeaderKey554433",
        "PRIVATE KEY-----",
    ] {
        assert!(
            !rendered.contains(secret),
            "{label} leaked {secret:?}:\n{rendered}"
        );
    }
}

#[test]
fn prompt_span_and_dashboard_json_are_all_clean_for_a_four_secret_failure() {
    let failure = synthetic_failure();
    let expected = redact_diagnostic(&failure);
    assert!(
        expected.contains("retry 1 of 3"),
        "surviving context: {expected}"
    );

    // 1. Prompts built from the failure text.
    let job = BuilderJob {
        repo: "octo/spiral".into(),
        number: 5633,
        issue_url: None,
        title: "agent run failed".into(),
        state: "open".into(),
        author: "daemon".into(),
        labels: vec![],
        assignees: vec![],
        body: failure.clone(),
        event: "issues".into(),
        action: "opened".into(),
        comment: None,
        follow_up: None,
    };
    let prompt = render_builder_prompt("Failure details:\n{{body}}", &job, RUNNER_PROMPT_MAX_CHARS);
    assert_clean("rendered builder prompt", &prompt);
    assert!(prompt.contains(&expected));

    let verifier_prompt = render_verifier_prompt(
        "CI:\n{{ci}}\nDiff:\n{{diff}}",
        "agent run failed",
        &[] as &[Criterion],
        "+ no code change",
        &failure,
        50_000,
    );
    assert_clean("rendered verifier prompt", &verifier_prompt);

    // 2. The same failure text written to a span in the trace store.
    let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("temp trace home: {e:?}"));
    let store = TraceStore::open(dir.path()).unwrap_or_else(|e| panic!("open trace store: {e:?}"));
    let item: spiral_core::span::ItemRef = "octo/spiral#5633"
        .parse()
        .unwrap_or_else(|e| panic!("item ref: {e:?}"));

    let mut attrs = Map::new();
    attrs.insert("error".into(), Value::String(failure.clone()));
    attrs.insert("stderr".into(), Value::String(failure.clone()));
    attrs.insert("log_tail".into(), json!([{ "line": failure }]));
    let span = Span::new(
        span_id("ci", "issue-5633-e2e"),
        "2027-01-02T12:34:56Z".into(),
        Some(item.clone()),
        Some(5633),
        Stage::Verify,
        "ci_failed",
        "ci",
        "0123456789ab",
        attrs,
    );
    store
        .append(&span)
        .unwrap_or_else(|e| panic!("append span: {e:?}"));

    // Raw JSONL on disk (trace store file itself is clean).
    let raw_file = std::fs::read_to_string(store.item_file_path(&item))
        .unwrap_or_else(|e| panic!("read trace file: {e:?}"));
    assert_clean("raw stored trace JSONL", &raw_file);

    // Read-back span fields.
    let trace = store.read_item(&item);
    assert_eq!(trace.parse_errors, 0);
    assert_eq!(trace.spans.len(), 1);
    let stored = &trace.spans[0];
    assert_eq!(
        stored.attrs.get("error").and_then(Value::as_str),
        Some(expected.as_str()),
        "stored span error text is redacted by the shared routine"
    );
    assert_eq!(
        stored.attrs.get("stderr").and_then(Value::as_str),
        Some(expected.as_str())
    );

    // 3. Dashboard / JSON API view: spans serialized to JSON and to plain text.
    let api_json = serde_json::to_string(&trace.spans)
        .unwrap_or_else(|e| panic!("serialize spans to JSON: {e:?}"));
    assert_clean("JSON API span serialization", &api_json);
    let dashboard_json = json!({
        "item": "octo/spiral#5633",
        "spans": trace.spans,
    })
    .to_string();
    assert_clean("dashboard run-detail JSON", &dashboard_json);
    let pretty = serde_json::to_string_pretty(&json!(stored))
        .unwrap_or_else(|e| panic!("pretty json: {e:?}"));
    assert_clean("pretty dashboard detail", &pretty);
    assert!(api_json.contains(REDACTED));
}
