//! Acceptance tests for the acceptance-criteria parser and verdict types
//! (issue #25, ADR-0001 D6): the `parse_criteria` reader, the
//! `parse_verdict` decoder, the `verdict_span` projection, and the two
//! report comments.

use serde_json::{json, Value};
use spiral_core::span::{span_id, ItemRef, Stage};
use spiral_core::verify::{
    criteria_from_span, feedback_comment, park_comment, parse_criteria, parse_verdict,
    render_verifier_prompt, unavailable_park_comment, verdict_from_span, verdict_span, Criterion,
    CriterionResult, Overall, VERIFIER_PROMPT_MAX_CHARS,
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
        output(json!([
            {"index": 1, "pass": true, "evidence": "a"},
            {"index": 2, "pass": true, "evidence": "b"},
            {"index": 3, "pass": true, "evidence": "c"}
        ]))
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
fn a_criterion_without_a_result_gives_error_naming_the_indices() {
    for (results, note) in [
        (json!([]), "no result for index 1, 2, 3"),
        (
            json!([{"index": 2, "pass": true, "evidence": "b"}]),
            "no result for index 1, 3",
        ),
    ] {
        let verdict = parse_verdict(
            &output(results),
            &sample_criteria(),
            &item(),
            None,
            SHA,
            MODEL,
        );
        assert_eq!(verdict.overall, Overall::Error);
        assert_eq!(verdict.note, note);
        assert!(verdict.results.is_empty());
    }
}

#[test]
fn an_answered_failure_stands_when_other_criteria_are_unanswered() {
    let agent = output(json!([{"index": 2, "pass": false, "evidence": "b"}]));
    let verdict = parse_verdict(&agent, &sample_criteria(), &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Fail);
    assert_eq!(verdict.note, "no result for index 1, 3");
    assert_eq!(verdict.results.len(), 1);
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
        {"index": 2, "pass": false, "evidence": "b is missing"},
        {"index": 3, "pass": true, "evidence": "c"}
    ]));
    let verdict = parse_verdict(&failing, &sample_criteria(), &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Fail);

    let passing = output(json!([
        {"index": 1, "pass": true, "evidence": "a"},
        {"index": 2, "pass": true, "evidence": "b"},
        {"index": 3, "pass": true, "evidence": "c"}
    ]));
    let verdict = parse_verdict(&passing, &sample_criteria(), &item(), None, SHA, MODEL);
    assert_eq!(verdict.overall, Overall::Pass);
}

#[test]
fn the_overall_enum_serialises_in_lowercase() {
    let verdict = parse_verdict(
        &output(json!([
            {"index": 1, "pass": true, "evidence": "a"},
            {"index": 2, "pass": true, "evidence": "b"},
            {"index": 3, "pass": true, "evidence": "c"}
        ])),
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
        {"index": 2, "pass": false, "evidence": "b"},
        {"index": 3, "pass": true, "evidence": "c"}
    ]));
    let verdict = parse_verdict(&agent, &sample_criteria(), &item(), Some(30), SHA, MODEL);
    let ts = "2026-12-11T00:00:00Z";
    let criteria = sample_criteria();
    let span = verdict_span(&verdict, &criteria, 0, ts, "3fa9c1e2b7d0");

    assert_eq!(span.kind, "verdict");
    assert_eq!(span.stage, Stage::Verify);
    assert_eq!(span.source, "spiral");
    assert_eq!(span.ts, ts);
    assert_eq!(span.item, Some(item()));
    assert_eq!(span.factory, "3fa9c1e2b7d0");
    assert_eq!(
        span.id,
        span_id("spiral", &format!("verdict:{ITEM}:{SHA}:fail:0"))
    );

    let attrs = &span.attrs;
    assert_eq!(attrs.get("overall"), Some(&json!("fail")));
    assert_eq!(attrs.get("pr"), Some(&json!(30)));
    assert_eq!(attrs.get("sha"), Some(&json!(SHA)));
    assert_eq!(attrs.get("model"), Some(&json!(MODEL)));
    assert_eq!(attrs.get("attempt"), Some(&json!(0)));
    // The criteria ride along, so the report comments rebuild from the
    // span alone.
    assert_eq!(attrs.get("criteria"), Some(&json!(criteria)));
    let results = attrs.get("results").unwrap().as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(
        results[0],
        json!({"index": 1, "pass": true, "evidence": "a"})
    );

    // A passing verdict's id differs, so the two never share an identity.
    let passing = output(json!([{"index": 1, "pass": true, "evidence": "a"}]));
    let criteria = parse_criteria("## Acceptance criteria\n- [ ] Only one.\n");
    let pass = parse_verdict(&passing, &criteria, &item(), Some(30), SHA, MODEL);
    let pass_span = verdict_span(&pass, &criteria, 0, ts, "3fa9c1e2b7d0");
    assert_eq!(
        pass_span.id,
        span_id("spiral", &format!("verdict:{ITEM}:{SHA}:pass:0"))
    );
    assert_ne!(pass_span.id, span.id);
}

#[test]
fn a_verdict_span_round_trips_through_the_readers() {
    // Issue #29: the criteria and the verdict read back out of the span,
    // so the judge and the report comments work from the store alone.
    let agent = output(json!([
        {"index": 1, "pass": true, "evidence": "a"},
        {"index": 2, "pass": false, "evidence": "b"},
        {"index": 3, "pass": true, "evidence": "c"}
    ]));
    let criteria = sample_criteria();
    let verdict = parse_verdict(&agent, &criteria, &item(), Some(30), SHA, MODEL);
    let span = verdict_span(
        &verdict,
        &criteria,
        7,
        "2026-12-11T00:00:00Z",
        "3fa9c1e2b7d0",
    );

    assert_eq!(criteria_from_span(&span), criteria);
    let read = verdict_from_span(&span).expect("reads back");
    assert_eq!(read, verdict);

    // A distinct attempt on the same SHA gives a distinct span id, so a
    // retry after an error keeps its own verdict.
    let retry = verdict_span(
        &verdict,
        &criteria,
        8,
        "2026-12-11T00:00:00Z",
        "3fa9c1e2b7d0",
    );
    assert_ne!(retry.id, span.id);

    // A span that is not a verdict reads back as nothing.
    let mut other = span.clone();
    other.kind = "ran_build".into();
    assert_eq!(verdict_from_span(&other), None);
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

// ------------------------------------------------------------------- prompt

/// The canonical verifier template (the factory's `prompts/verifier.md`
/// shape): every placeholder the renderer fills.
fn template() -> &'static str {
    "# Verifier\n\nIssue: {{issue_title}}\n\n## Criteria\n\n{{criteria}}\n\n## Diff\n\n{{diff}}\n\n## CI\n\n{{ci}}\n"
}

#[test]
fn the_prompt_fills_every_placeholder() {
    let criteria = sample_criteria();
    let prompt = render_verifier_prompt(
        template(),
        "the issue title",
        &criteria,
        "diff --git a/x b/x\n+line\n",
        "ci: success",
        60_000,
    );
    assert!(prompt.contains("Issue: the issue title"), "{prompt}");
    assert!(prompt.contains("1. First criterion."));
    assert!(prompt.contains("2. Second criterion."));
    assert!(prompt.contains("3. Third criterion."));
    assert!(prompt.contains("+line"), "the diff: {prompt}");
    assert!(prompt.contains("ci: success"));
    assert!(!prompt.contains("{{"), "no placeholder is left: {prompt}");
    assert!(!prompt.contains("omitted"), "nothing was cut");
}

#[test]
fn a_missing_diff_placeholder_renders_nothing_in_its_place() {
    let prompt = render_verifier_prompt(
        "# Verifier\n\n{{criteria}}\n\n{{ci}}\n",
        "title",
        &sample_criteria(),
        "the diff nobody asked for",
        "ci",
        60_000,
    );
    assert!(!prompt.contains("nobody asked for"), "{prompt}");
    assert!(!prompt.contains("{{"));
}

#[test]
fn the_diff_is_truncated_to_the_budget_with_an_omission_note() {
    // A tiny budget: the rest of the prompt eats most of it, the diff
    // gets the rest, minus the omission note.
    let diff = "0123456789".repeat(1_000);
    let prompt = render_verifier_prompt(template(), "title", &sample_criteria(), &diff, "ci", 400);

    assert!(prompt.chars().count() <= 400, "{}", prompt.chars().count());
    assert!(
        prompt.contains("[diff truncated: "),
        "the note renders: {prompt}"
    );
    // The kept diff is the text between the template's diff heading and
    // the note's blank line - exactly the diff's first characters, and
    // the note names how many were cut off.
    let kept_diff = prompt
        .split("## Diff\n\n")
        .nth(1)
        .and_then(|tail| tail.split("\n\n[diff truncated: ").next())
        .expect("the kept diff sits before the note");
    let omitted: usize = prompt
        .split("[diff truncated: ")
        .nth(1)
        .and_then(|tail| tail.split(" characters").next())
        .and_then(|number| number.parse().ok())
        .expect("the note states the omitted count");
    assert_eq!(
        kept_diff.chars().count() + omitted,
        diff.chars().count(),
        "kept plus omitted is the whole diff"
    );
    assert_eq!(
        &diff[..kept_diff.len()],
        kept_diff,
        "the kept part is the diff's prefix"
    );
}

#[test]
fn the_stock_budget_keeps_a_small_diff_whole() {
    let diff = "diff --git a/x b/x\n+small change\n";
    let prompt = render_verifier_prompt(
        template(),
        "title",
        &sample_criteria(),
        diff,
        "",
        VERIFIER_PROMPT_MAX_CHARS,
    );
    assert!(prompt.contains("+small change"));
    assert!(!prompt.contains("omitted"));
    assert!(prompt.chars().count() <= VERIFIER_PROMPT_MAX_CHARS);
}

// ------------------------------------------------------- unavailable comment

#[test]
fn the_unavailable_park_comment_names_the_problem_and_ends_with_the_marker() {
    let marker = "<!-- issue-agent:autonomous-run -->";
    let comment = unavailable_park_comment(SHA, 3, "agent exited non-zero: down", marker);
    assert!(comment.contains(SHA), "the commit: {comment}");
    assert!(comment.contains("verifier unavailable"));
    assert!(comment.contains("3"), "the attempt count: {comment}");
    assert!(
        comment.contains("agent exited non-zero"),
        "the last error: {comment}"
    );
    assert!(comment.ends_with(marker));
    assert!(comment.ends_with(&format!("\n{marker}")));

    // An unknown last error is simply not mentioned.
    let plain = unavailable_park_comment(SHA, 1, "", marker);
    assert!(!plain.contains("Last verifier error"));
}

#[test]
fn the_verifier_prompt_max_chars_is_the_stock_budget() {
    // The shipped budget stays where the issue set it; a change here is
    // a factory-visible change, not an accident.
    assert_eq!(VERIFIER_PROMPT_MAX_CHARS, 60_000);
}

/// Issue #4949: a checkbox is a criterion whatever list marker carries it.
#[test]
fn every_list_marker_carries_a_criterion() {
    let criteria =
        parse_criteria("## Acceptance criteria\n- [ ] a\n+ [ ] b\n1. [ ] c\n12) [x] d\n*  [ ] e\n");
    let texts: Vec<&str> = criteria.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(texts, ["a", "b", "c", "d", "e"]);
}

/// Issue #4949: output that can be read two ways is no verdict.
#[test]
fn ambiguous_output_is_an_error() {
    let read = |answer: &str| {
        let criteria = &sample_criteria()[..1];
        let verdict = parse_verdict(answer, criteria, &item(), None, SHA, MODEL);
        (verdict.overall, verdict.note)
    };
    let pass = r#"{"results": [{"index": 1, "pass": true}]}"#;
    let fail = r#"{"results": [{"index": 1, "pass": false}]}"#;
    let ambiguous = [
        format!("Shape: {pass}\nVerdict: {fail}"),
        r#"{"results": [{"index": 1, "pass": false, "pass": true}]}"#.to_string(),
        r#"{"results": [{"index": 1, "pass": false}], "results": []}"#.to_string(),
        format!("Shape: {pass}\n{{\"results\": [{{\"index\": 1, \"pass\": false}},]}}"),
        format!("Shape: {pass}\n{{\"results\": [{{\"index\": 1, \"pass\": false}}"),
    ];
    for answer in ambiguous {
        let (overall, note) = read(&answer);
        assert_eq!(overall, Overall::Error, "{answer}: {note}");
    }
    // The same verdict twice says one thing, and prose braces say nothing.
    assert_eq!(read(&format!("{pass}\nAgain: {pass}")).0, Overall::Pass);
    assert_eq!(
        read(&format!("I read {{the diff}}. {pass}")).0,
        Overall::Pass
    );
    let shape = r#"{"results": [...]}"#;
    let prose = format!("The shape is {shape}. {pass}");
    assert_eq!(read(&prose).0, Overall::Pass);
}

/// Issue #4949: a pass already stored over part of its criteria reads back
/// as an error.
#[test]
fn a_stored_partial_pass_reads_as_error() {
    let criteria = sample_criteria();
    let mut verdict = parse_verdict("", &[], &item(), None, SHA, MODEL);
    verdict.overall = Overall::Pass;
    verdict.results = vec![CriterionResult {
        index: 1,
        pass: true,
        evidence: String::new(),
    }];
    let span = verdict_span(&verdict, &criteria, 0, "2026-12-30T00:00:00Z", "v");
    let read = verdict_from_span(&span).map(|verdict| verdict.overall);
    assert_eq!(read, Some(Overall::Error));
}
