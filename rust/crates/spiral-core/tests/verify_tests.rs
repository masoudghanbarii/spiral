//! Acceptance tests for the acceptance-criteria parser and verdict types
//! (issue #25, ADR-0001 D6): the `parse_criteria` reader, the
//! `parse_verdict` decoder, the `verdict_span` projection, and the two
//! report comments.

use serde_json::{json, Value};
use spiral_core::span::{span_id, ItemRef, Stage};
use spiral_core::verify::{
    feedback_comment, park_comment, parse_criteria, parse_verdict, verdict_span, Criterion, Overall,
};

const ITEM: &str = "masoudghanbarii/spiral#25";
const SHA: &str = "0123456789abcdef";
const MODEL: &str = "test/model";

fn item() -> ItemRef {
    ITEM.parse::<ItemRef>().unwrap()
}

/// Criteria parsed out of the canonical acceptance-criteria checklist.
fn sample_criteria() -> Vec<Criterion> {
    parse_criteria(
        "## Context\n\
         Some prose.\n\n\
         ## Acceptance criteria\n\
         - [ ] First criterion.\n\
         - [x] Second criterion.\n\
         - [ ] Third criterion.\n",
    )
}

// ------------------------------------------------------------- parse_criteria

#[test]
fn criteria_get_one_based_indexes_and_the_checked_flag() {
    let criteria = sample_criteria();
    assert_eq!(criteria.len(), 3);
    assert_eq!(criteria[0].index, 1);
    assert_eq!(criteria[1].index, 2);
    assert_eq!(criteria[2].index, 3);
    assert_eq!(criteria[0].text, "First criterion.");
    assert_eq!(criteria[1].text, "Second criterion.");
    assert_eq!(criteria[2].text, "Third criterion.");
    assert!(!criteria[0].checked);
    assert!(criteria[1].checked);
    assert!(!criteria[2].checked);
}

#[test]
fn heading_match_is_case_insensitive_and_works_at_levels_2_3_4() {
    for heading in [
        "## ACCEPTANCE CRITERIA",
        "### Acceptance Criteria",
        "#### acceptance criteria",
    ] {
        let body = format!("{heading}\n- [x] One.\n");
        let criteria = parse_criteria(&body);
        assert_eq!(criteria.len(), 1, "failed on heading: {heading}");
        assert_eq!(criteria[0].text, "One.");
        assert!(criteria[0].checked);
    }
}

#[test]
fn the_first_matching_heading_wins() {
    let body = "## Context\n- [x] Not a criterion.\n\n### Acceptance criteria\n- [ ] A.\n\n\
                ## Unrelated\n- [ ] B.\n";
    let criteria = parse_criteria(body);
    assert_eq!(criteria.len(), 1);
    assert_eq!(criteria[0].text, "A.");
}

#[test]
fn collection_stops_at_the_next_heading_of_the_same_or_a_higher_level() {
    let body = "## Acceptance criteria\n- [ ] A.\n\n### A deeper part\n- [ ] B.\n\n\
                ## Done elsewhere\n- [ ] C.\n";
    let criteria = parse_criteria(body);
    let texts: Vec<&str> = criteria.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(texts, ["A.", "B."]);
}

#[test]
fn an_indented_continuation_line_is_appended_to_its_item() {
    let body = "## Acceptance criteria\n- [ ] A first part\n     and its second part.\n\
                - [ ] B.\n";
    let criteria = parse_criteria(body);
    assert_eq!(criteria.len(), 2);
    assert_eq!(criteria[0].text, "A first part and its second part.");
    assert_eq!(criteria[1].text, "B.");
}

#[test]
fn a_body_without_the_heading_returns_an_empty_list() {
    assert_eq!(
        parse_criteria("## Context\n- [ ] Not a criterion.\n"),
        Vec::<Criterion>::new()
    );
    assert_eq!(parse_criteria(""), Vec::<Criterion>::new());
    assert_eq!(
        parse_criteria("## Acceptance criteria\n(no items, just prose)\n"),
        Vec::<Criterion>::new()
    );
}

#[test]
fn star_bullets_and_either_x_case_are_read() {
    let body = "## Acceptance criteria\n* [ ] Lowercase unchecked.\n* [X] Uppercase checked.\n";
    let criteria = parse_criteria(body);
    assert_eq!(criteria.len(), 2);
    assert!(!criteria[0].checked);
    assert!(criteria[1].checked);
}

// -------------------------------------------------------------- parse_verdict

/// A JSON verdict over the three sample criteria.
fn output(results: Value) -> String {
    json!({ "results": results }).to_string()
}

#[test]
fn a_json_object_surrounded_by_prose_is_found() {
    let agent = format!(
        "I checked the change against the criteria:\n\n{}\n\nLooks good to me.",
        output(json!([
            {"index": 1, "pass": true, "evidence": "test present"},
            {"index": 2, "pass": true, "evidence": "clean"},
            {"index": 3, "pass": true, "evidence": "clean"}
        ]))
    );
    let verdict = parse_verdict(&agent, &sample_criteria(), &item(), Some(30), SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Pass);
    assert_eq!(verdict.results.len(), 3);
    assert_eq!(
        verdict.results[0],
        spiral_core::verify::CriterionResult {
            index: 1,
            pass: true,
            evidence: "test present".into()
        }
    );

    // A prose brace ahead of the verdict must not eat the real object.
    let with_prose_brace = format!(
        "The map {{a, b}} is not JSON. The real verdict:\n\n{}",
        output(json!([{"index": 1, "pass": true, "evidence": "a"}]))
    );
    let verdict = parse_verdict(
        &with_prose_brace,
        &sample_criteria(),
        &item(),
        None,
        SHA,
        MODEL,
    );
    assert_eq!(verdict.overall, Overall::Pass);
}

#[test]
fn a_json_object_in_a_fenced_code_block_is_found() {
    let agent = format!(
        "```json\n{}\n```",
        output(json!([
            {"index": 1, "pass": true, "evidence": "a"},
            {"index": 2, "pass": true, "evidence": "b"},
            {"index": 3, "pass": false, "evidence": "c"}
        ]))
    );
    let verdict = parse_verdict(&agent, &sample_criteria(), &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Fail);
    assert_eq!(verdict.pr, None);
    assert_eq!(verdict.sha, SHA);
    assert_eq!(verdict.model, MODEL);
    assert_eq!(verdict.item, item());
}

#[test]
fn a_missing_a_duplicate_and_an_unknown_index_each_give_error() {
    let missing = output(json!([
        {"index": 1, "pass": true, "evidence": "a"},
        {"index": 3, "pass": true, "evidence": "b"},
        {"pass": true, "evidence": "no index"}
    ]));
    let verdict = parse_verdict(&missing, &sample_criteria(), &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Error);
    assert!(verdict.note.contains("missing"));

    let duplicated = output(json!([
        {"index": 1, "pass": true, "evidence": "a"},
        {"index": 1, "pass": true, "evidence": "a again"},
        {"index": 3, "pass": true, "evidence": "c"}
    ]));
    let verdict = parse_verdict(&duplicated, &sample_criteria(), &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Error);
    assert!(verdict.note.contains("duplicate"));

    let unknown = output(json!([
        {"index": 1, "pass": true, "evidence": "a"},
        {"index": 7, "pass": true, "evidence": "out of range"}
    ]));
    let verdict = parse_verdict(&unknown, &sample_criteria(), &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Error);
    assert!(verdict.note.contains("7"));
}

#[test]
fn no_json_and_invalid_json_give_error() {
    let verdict = parse_verdict(
        "just prose, no JSON at all",
        &sample_criteria(),
        &item(),
        None,
        SHA,
        MODEL,
    );
    assert_eq!(verdict.overall, Overall::Error);
    assert!(verdict.note.contains("JSON"));

    // A balanced but unreadable object (a trailing comma).
    let agent = r#"```json
{"results": [{"index": 1, "pass": true,}]}
```"#;
    let verdict = parse_verdict(agent, &sample_criteria(), &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Error);
    assert!(verdict.note.contains("JSON"));
}

#[test]
fn empty_criteria_give_skipped() {
    let verdict = parse_verdict(&output(json!([])), &[], &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Skipped);
    assert_eq!(verdict.note, "no acceptance criteria");
}

#[test]
fn one_failing_result_gives_fail_and_all_passing_gives_pass() {
    let failing = output(json!([
        {"index": 1, "pass": true, "evidence": "a"},
        {"index": 2, "pass": false, "evidence": "b is missing"}
    ]));
    let verdict = parse_verdict(&failing, &sample_criteria(), &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Fail);

    let passing = output(json!([
        {"index": 1, "pass": true, "evidence": "a"},
        {"index": 3, "pass": true, "evidence": "c"}
    ]));
    let verdict = parse_verdict(&passing, &sample_criteria(), &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Pass);
}

#[test]
fn the_overall_enum_serialises_in_lowercase() {
    let verdict = parse_verdict(
        &output(json!([])),
        &sample_criteria(),
        &item(),
        Some(1),
        "0123456789abcdef",
        "m",
    );
    let text = serde_json::to_string(&verdict.overall).unwrap();
    assert_eq!(text, "\"pass\"");
    assert_eq!(
        verdict.overall,
        serde_json::from_str::<Overall>("\"pass\"").unwrap()
    );
    for (text, overall) in [
        ("\"fail\"", Overall::Fail),
        ("\"skipped\"", Overall::Skipped),
        ("\"error\"", Overall::Error),
    ] {
        let read = serde_json::from_str::<Overall>(text).unwrap();
        assert_eq!(read, overall);
        assert_eq!(read.as_str(), &text[1..text.len() - 1]);
    }
}

// -------------------------------------------------------------- verdict_span

#[test]
fn the_verdict_span_carries_the_verdict_and_its_context() {
    let agent = output(json!([
        {"index": 1, "pass": true, "evidence": "a"},
        {"index": 2, "pass": false, "evidence": "b"}
    ]));
    let verdict = parse_verdict(&agent, &sample_criteria(), &item(), Some(30), SHA, MODEL);
    let ts = "2026-12-11T00:00:00Z";
    let span = verdict_span(&verdict, ts, "3fa9c1e2b7d0");

    assert_eq!(span.kind, "verdict");
    assert_eq!(span.stage, Stage::Verify);
    assert_eq!(span.source, "spiral");
    assert_eq!(span.ts, ts);
    assert_eq!(span.item, Some(item()));
    assert_eq!(span.factory, "3fa9c1e2b7d0");
    assert_eq!(
        span.id,
        span_id("spiral", &format!("verdict:{ITEM}:{SHA}:fail"))
    );

    let attrs = &span.attrs;
    assert_eq!(attrs.get("overall"), Some(&json!("fail")));
    assert_eq!(attrs.get("pr"), Some(&json!(30)));
    assert_eq!(attrs.get("sha"), Some(&json!(SHA)));
    assert_eq!(attrs.get("model"), Some(&json!(MODEL)));
    let results = attrs.get("results").unwrap().as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(
        results[0],
        json!({"index": 1, "pass": true, "evidence": "a"})
    );

    // A passing verdict's id differs, so the two never share an identity.
    let passing = output(json!([{"index": 1, "pass": true, "evidence": "a"}]));
    let criteria = parse_criteria("## Acceptance criteria\n- [ ] Only one.\n");
    let pass = parse_verdict(&passing, &criteria, &item(), Some(30), SHA, MODEL);
    let pass_span = verdict_span(&pass, ts, "3fa9c1e2b7d0");
    assert_eq!(
        pass_span.id,
        span_id("spiral", &format!("verdict:{ITEM}:{SHA}:pass"))
    );
    assert_ne!(pass_span.id, span.id);
}

// ----------------------------------------------------------------- comments

#[test]
fn the_feedback_comment_lists_every_failed_criterion_and_no_html_comment() {
    let agent = output(json!([
        {"index": 1, "pass": true, "evidence": "fine"},
        {"index": 2, "pass": false, "evidence": "no second test"},
        {"index": 3, "pass": false, "evidence": "untouched"}
    ]));
    let verdict = parse_verdict(&agent, &sample_criteria(), &item(), Some(30), SHA, MODEL);
    let comment = feedback_comment(&verdict, &sample_criteria());

    assert!(
        comment.contains("Second criterion."),
        "criterion text: {comment}"
    );
    assert!(comment.contains("Third criterion."));
    assert!(comment.contains("no second test"), "evidence: {comment}");
    assert!(comment.contains("untouched"));
    assert!(!comment.contains("First criterion."));
    assert!(!comment.contains("<!--"));
    assert!(comment.to_lowercase().contains("same branch"));
}

#[test]
fn the_park_comment_states_retries_and_ends_with_the_marker() {
    let agent = output(json!([
        {"index": 1, "pass": true, "evidence": "fine"},
        {"index": 2, "pass": false, "evidence": "no second test"},
        {"index": 3, "pass": true, "evidence": "fine"}
    ]));
    let verdict = parse_verdict(&agent, &sample_criteria(), &item(), None, SHA, MODEL);
    let marker = "<!-- spiral:parked -->";
    let comment = park_comment(&verdict, &sample_criteria(), 3, marker);
    assert!(comment.contains("3"), "retries: {comment}");
    assert!(comment.contains("Second criterion."));
    assert!(!comment.contains("First criterion."));
    assert!(comment.ends_with(marker));
    assert!(comment.ends_with(&format!("\n{marker}")));
}
