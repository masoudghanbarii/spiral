//! Tests for `spiral_core::evidence` — the visual-evidence gate and the
//! failure-mode coverage gate (issue #248).

use serde_json::Value;
use spiral_core::evidence::{
    assess, is_visual_pr, missing_failure_modes, visual_evidence, Gate, VisualEvidence,
    SENSITIVE_AREAS,
};
use spiral_core::span::ItemRef;
use spiral_core::verify::{parse_verdict, Criterion, Overall, Verdict};

fn criteria() -> Vec<Criterion> {
    vec![Criterion {
        index: 1,
        text: "the change works".into(),
        checked: false,
    }]
}

fn item() -> ItemRef {
    "octo/sp#1".parse().unwrap()
}

fn pass_verdict() -> Verdict {
    let body = r#"{"results":[{"index":1,"pass":true,"evidence":"shown"}]}"#;
    parse_verdict(body, &criteria(), &item(), Some(5), "abc", "test/model")
}

// --------------------------------------------------------- visual gate

/// A non-visual pull request: no hints in the paths, no render code in
/// the diff — the gate passes untouched.
#[test]
fn a_non_visual_pr_skips_the_evidence_gate() {
    let a = assess(&["rust/crates/spiral-core/src/retry.rs"], "", "");
    assert!(!a.visual);
    assert_eq!(a.gate, Gate::Pass);
    assert!(!a.gate.requires_human_review());
}

/// review.rs must not read as a view file.
#[test]
fn review_rs_is_not_a_view() {
    let a = assess(&["rust/crates/spiral-core/src/review.rs"], "", "");
    assert!(!a.visual);
}

#[test]
fn a_view_file_or_style_file_makes_the_pr_visual() {
    for path in [
        "rust/crates/spiral-app/src/ui.rs",
        "rust/crates/spiral-app/src/fleet_view.rs",
        "rust/crates/spiral-app/src/components/button.rs",
        "rust/crates/spiral-app/src/theme/mod.rs",
        "design/tokens.css",
        "app/assets/icon.png",
        "web/src/main.tsx.html",
    ] {
        let a = assess(&[path], "", "");
        assert!(a.visual, "{path} is visual");
    }
}

/// A docs-only change is prose, never visual.
#[test]
fn a_docs_change_is_never_visual() {
    let a = assess(&["docs/ui-notes.md", "docs/assets.md"], "", "");
    assert!(!a.visual);
}

/// Render code in the diff makes an innocently named file visual.
#[test]
fn render_code_in_the_diff_makes_the_pr_visual() {
    let diff = "diff --git a/x b/x\n\
                +CentralPanel::default().show(ctx, |ui| {\n\
                +    ui.label(\"hello\");\n";
    assert!(is_visual_pr(&["src/plain.rs"], diff));
    // Only added lines count: the same text removed is no render code.
    let removed = "diff --git a/x b/x\n\
                   -CentralPanel::default().show(ctx, |ui| {\n";
    assert!(!is_visual_pr(&["src/plain.rs"], removed));
}

#[test]
fn visual_evidence_reads_the_description() {
    // A markdown attachment (GitHub's upload shape) is proof.
    assert_eq!(
        visual_evidence("Here is the result:\n\n![screenshot](https://github.com/user-attachments/assets/x.png)"),
        VisualEvidence::Present
    );
    // A video link is proof.
    assert_eq!(
        visual_evidence("recording: youtu.be/xyz"),
        VisualEvidence::Present
    );
    // The headless declaration, exactly as the policy says.
    assert_eq!(
        visual_evidence("visual-evidence: headless"),
        VisualEvidence::HeadlessDeclared
    );
    // The declaration never overrides present evidence.
    assert_eq!(
        visual_evidence("![shot](user-attachments/a.png)\nvisual-evidence: headless"),
        VisualEvidence::Present
    );
    // Nothing: missing.
    assert_eq!(
        visual_evidence("a plain description"),
        VisualEvidence::Missing
    );
}

#[test]
fn an_empty_description_is_missing_evidence() {
    assert_eq!(visual_evidence(""), VisualEvidence::Missing);
}

// -------------------------------------------- failure-mode coverage gate

#[test]
fn sensitive_areas_carry_the_issue_required_modes() {
    let ids: Vec<(&str, Vec<&str>)> = SENSITIVE_AREAS
        .iter()
        .map(|area| (area.id, area.modes.iter().map(|m| m.id).collect()))
        .collect();
    assert_eq!(
        ids,
        vec![
            (
                "updater",
                vec![
                    "updater_corrupt_archive",
                    "updater_symlink_target",
                    "updater_oversized_download",
                    "updater_unsupported_platform",
                ]
            ),
            (
                "sandbox",
                vec![
                    "sandbox_env_leak",
                    "sandbox_non_atomic_write",
                    "sandbox_malformed_input",
                ]
            ),
            (
                "rate_limiter",
                vec!["limiter_lru_eviction", "limiter_header_parsing"],
            ),
        ]
    );
}

#[test]
fn a_sandbox_pr_without_the_failure_tests_is_missing_them() {
    let a = assess(
        &["rust/crates/spiral-exec/src/sandbox.rs"],
        "diff --git a/s b/s\n+fn run(command: &str) {\n+    spawn(command)\n+}",
        "",
    );
    assert_eq!(
        a.missing_failure_modes,
        vec![
            "sandbox_env_leak",
            "sandbox_non_atomic_write",
            "sandbox_malformed_input",
        ]
    );
    assert!(!a.visual, "sandbox code is not visual");
}

/// One added test function per mode name covers the modes.
#[test]
fn added_failure_mode_tests_cover_the_modes() {
    let diff = "diff --git t t\n\
                +#[test]\n\
                +fn envs_do_not_leak_into_the_child() {}\n\
                +#[test]\n\
                +fn partial_result_write_is_not_published() {}\n\
                +#[test]\n\
                +fn malformed_input_is_rejected() {}\n";
    assert_eq!(
        missing_failure_modes(&["src/sandbox.rs"], diff),
        Vec::<&str>::new()
    );
}

/// Only added lines count: the same names in removed lines cover
/// nothing.
#[test]
fn removed_tests_do_not_cover_a_mode() {
    let diff = "diff --git t t\n\
                -fn envs_do_not_leak_into_the_child() {}\n\
                -fn malformed_input_is_rejected() {}\n";
    assert_eq!(
        missing_failure_modes(&["src/sandbox.rs"], diff),
        vec![
            "sandbox_env_leak",
            "sandbox_non_atomic_write",
            "sandbox_malformed_input",
        ]
    );
}

#[test]
fn an_updater_pr_needs_the_four_failure_modes() {
    let a = assess(
        &["rust/crates/spiral-cli/src/update.rs"],
        "+fn apply() {}",
        "",
    );
    assert_eq!(
        a.missing_failure_modes,
        vec![
            "updater_corrupt_archive",
            "updater_symlink_target",
            "updater_oversized_download",
            "updater_unsupported_platform",
        ]
    );
}

#[test]
fn a_limiter_pr_needs_eviction_and_header_tests() {
    let a = assess(
        &["rust/crates/spiral-exec/src/rate_limiter.rs"],
        "+fn allow(key: &str) -> bool { true }",
        "",
    );
    assert_eq!(
        a.missing_failure_modes,
        vec!["limiter_lru_eviction", "limiter_header_parsing"]
    );
}

#[test]
fn an_unrelated_pr_needs_no_failure_modes() {
    let a = assess(
        &["rust/crates/spiral-core/src/retry.rs"],
        "+fn retry() {}",
        "",
    );
    assert!(a.missing_failure_modes.is_empty());
}

// -------------------------------------------------------- the combined gate

#[test]
fn a_visual_pr_without_evidence_fails_the_gate() {
    let a = assess(
        &["rust/crates/spiral-app/src/ui.rs"],
        "+ui.label(\"x\");",
        "plain description",
    );
    assert!(a.visual);
    assert_eq!(
        a.gate,
        Gate::Fail {
            reasons: vec!["visual change without rendered proof: add a screenshot or \
                 video of the rendered result to the pull request description"
                .into()],
            review: false,
        }
    );
}

#[test]
fn a_visual_headless_pr_is_held_for_human_review() {
    let a = assess(
        &["rust/crates/spiral-app/src/ui.rs"],
        "+ui.label(\"x\");",
        "visual-evidence: headless",
    );
    assert!(a.gate.requires_human_review());
    assert!(matches!(a.gate, Gate::Fail { review: true, .. }));
}

#[test]
fn a_visual_pr_with_a_screenshot_passes_even_headless_declared() {
    let a = assess(
        &["rust/crates/spiral-app/src/ui.rs"],
        "+ui.label(\"x\");",
        "![after](https://github.com/user-attachments/assets/after.png)\n\
         visual-evidence: headless",
    );
    assert_eq!(a.gate, Gate::Pass);
}

#[test]
fn evidence_and_mode_failures_stack_into_one_gate() {
    let a = assess(
        &["rust/crates/spiral-app/src/ui.rs", "src/sandbox.rs"],
        "+ui.label(\"x\");\n+fn run() {}",
        "",
    );
    let Gate::Fail { reasons, review } = &a.gate else {
        panic!("the gate must fail");
    };
    assert_eq!(reasons.len(), 2, "visual and failure-mode reasons");
    assert!(!*review);
}

#[test]
fn gate_failures_force_a_failing_verdict_with_the_note() {
    let a = assess(
        &["rust/crates/spiral-app/src/ui.rs"],
        "+ui.label(\"x\");",
        "",
    );
    let verdict = a.gate.enforce(pass_verdict());
    assert_eq!(verdict.overall, Overall::Fail);
    assert!(
        verdict
            .note
            .contains("visual change without rendered proof"),
        "the note names the missing evidence",
    );
}

/// A failing criteria verdict stays failing, and the gate reason joins
/// its note.
#[test]
fn the_gate_adds_to_an_already_failing_verdict() {
    let body = r#"{"results":[{"index":1,"pass":false,"evidence":"broken"}]}"#;
    let base = parse_verdict(body, &criteria(), &item(), Some(5), "abc", "m");
    let a = assess(
        &["rust/crates/spiral-app/src/ui.rs"],
        "+ui.label(\"x\");",
        "",
    );
    let verdict = a.gate.enforce(base);
    assert_eq!(verdict.overall, Overall::Fail);
    assert!(verdict.note.contains("without rendered proof"));
}

/// An error verdict is unusable already: the gate carries it through
/// untouched, so the retry path stays the error's own.
#[test]
fn an_error_verdict_passes_the_gate_through_untouched() {
    let a = assess(
        &["rust/crates/spiral-app/src/ui.rs"],
        "+ui.label(\"x\");",
        "",
    );
    let base = parse_verdict("no json", &criteria(), &item(), Some(5), "abc", "m");
    assert_eq!(base.overall, Overall::Error);
    let verdict = a.gate.enforce(base);
    assert_eq!(verdict.overall, Overall::Error);
}

/// A skipped verdict (no criteria) is held by the gate too: the verdict
/// must not read as a merge verdict when evidence is missing.
#[test]
fn a_skipped_verdict_is_held_by_a_failing_gate() {
    let a = assess(
        &["rust/crates/spiral-app/src/ui.rs"],
        "+ui.label(\"x\");",
        "",
    );
    let base = parse_verdict("", &[], &item(), Some(5), "abc", "m");
    assert_eq!(base.overall, Overall::Skipped);
    let verdict = a.gate.enforce(base);
    assert_eq!(verdict.overall, Overall::Fail);
}

/// A passing gate returns the verdict unchanged.
#[test]
fn a_passing_gate_leaves_the_verdict_untouched() {
    let a = assess(&["src/plain.rs"], "", "");
    let verdict = a.gate.enforce(pass_verdict());
    assert_eq!(verdict.overall, Overall::Pass);
    assert!(verdict.note.is_empty());
}

// ---------------------------------------------------------------- attrs

#[test]
fn the_assessment_writes_only_meaningful_attrs() {
    let mut held = assess(
        &["src/ui.rs"],
        "+ui.label(\"x\");",
        "visual-evidence: headless",
    );
    held.missing_failure_modes.push("sandbox_env_leak");
    let attrs = held.attrs();
    assert_eq!(attrs.get("visual").and_then(Value::as_bool), Some(true));
    assert_eq!(
        attrs.get("visual_evidence").and_then(Value::as_str),
        Some("headless_declared")
    );
    assert_eq!(
        attrs.get("requires_human_review").and_then(Value::as_bool),
        Some(true)
    );
    let modes = attrs
        .get("missing_failure_modes")
        .and_then(Value::as_array)
        .expect("modes ride along");
    assert_eq!(modes[0].as_str(), Some("sandbox_env_leak"));
}

#[test]
fn a_plain_assessment_writes_no_gate_attrs() {
    let a = assess(&["src/plain.rs"], "", "");
    let attrs = a.attrs();
    assert_eq!(attrs.get("visual").and_then(Value::as_bool), Some(false));
    assert!(attrs.get("visual_evidence").is_none());
    assert!(attrs.get("missing_failure_modes").is_none());
    assert!(attrs.get("requires_human_review").is_none());
}

/// A non-visual PR's attrs never claim the headless flag, whatever the
/// description says — the gate ignored the declaration with the check.
#[test]
fn a_declared_headless_marker_on_a_non_visual_pr_is_ignored() {
    let a = assess(&["src/plain.rs"], "", "visual-evidence: headless");
    assert!(a.visual_evidence == VisualEvidence::HeadlessDeclared && !a.visual);
    let attrs = a.attrs();
    assert!(attrs.get("requires_human_review").is_none());
}
