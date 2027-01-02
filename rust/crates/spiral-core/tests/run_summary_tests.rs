//! Acceptance tests for the run-summary presentation (issue #117).
//!
//! The two regressions the issue asks for, plus the supporting table of
//! the pure contracts:
//!
//! 1. **Snapshot readiness.** A finished run whose archived snapshot is
//!    not yet consumed must never paint a partial transcript - no
//!    matter how many tails answer or what the tails carry. The tests
//!    fold real `Msg::RunTailLoaded` answers into a real state, so a
//!    future edge that streams before the gate would fail here.
//! 2. **Automation labeling.** A custom automation's own name is the
//!    run's display label, whole; the board column key is resolved
//!    from explicit stage metadata alone - never from label text, so
//!    an automation named `verify-nightly-sweep` never substring-matches
//!    the built-in `verify` column.
//!
//! The issue's follow-up traps, locked the same way: a name that
//! carries markdown link syntax speaks only its text in every
//! plain-text context (badges, tooltips, summary lines); and every
//! count the summaries carry - the fold's run list, the fleet's badge
//! rows, the timeline's partition - speaks for the individual runs,
//! never the groups they arrived in.

use spiral_core::app::{
    detail, fleet, group_header, update, AppState, Effect, InspectorTab, Msg, RunTail, RunView,
};
use spiral_core::run_summary::{
    plain_label, run_column_key, run_label, snapshot_status, transcript_withheld, Snapshot,
    SnapshotStatus,
};
use spiral_core::scorecard::{Outcome, Scorecard};
use spiral_core::serde_json::json;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use std::collections::BTreeSet;

const REF: &str = "masoudghanbarii/spiral#24";

fn item() -> ItemRef {
    ItemRef::parse(REF).expect("the test item parses")
}

/// One span of [`REF`], mirroring the way the store holds daemon spans
/// (unknown keys pass into `attrs` losslessly).
fn sp(ts: &str, kind: &str, run: Option<u64>, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id(kind, ts),
        ts.into(),
        Some(item()),
        run,
        Stage::Run,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// Run 11's two spans: the start and, one where the caller says, the
/// finish. The finish is the fold's finished-truth
/// (`app::run_finished_in` reads it from the detail's timeline group).
fn spans_finished() -> Vec<Span> {
    vec![
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({ "model": "claude-3" }),
        ),
        sp(
            "2026-12-01T09:05:00Z",
            "run_finished",
            Some(11),
            json!({ "status": "success", "duration_s": 12.0 }),
        ),
    ]
}

/// A state selected on [`REF`], Run tab open, following run 11 whose
/// detail is `spans` - the shape the real window holds right before a
/// tail answer arrives.
fn state_with(spans: Vec<Span>) -> AppState {
    let item = item();
    AppState {
        selected: Some(item.clone()),
        tab: InspectorTab::Run,
        items: vec![detail(&item, &spans).view],
        detail: Some(detail(&item, &spans)),
        run: RunView {
            run: Some(11),
            ..RunView::default()
        },
        ..AppState::default()
    }
}

/// A tail answer: run 11's log found, three transcript lines carrying
/// real step text, the reader's resume offset, and the snapshot the
/// caller observed. The answer carries the state's tail stream's next
/// token (issue #353) - the fresh `Request`, as the worker would have
/// echoed. The token is issued on the very state the answer folds into,
/// so the fold's supersession check sees it as the latest.
fn tail(state: &mut AppState, snapshot: Snapshot, offset: u64) -> Msg {
    Msg::RunTailLoaded(spiral_core::supersession::Request::new(
        state.loads.tail.begin(),
        RunTail {
            item: item(),
            run: 11,
            found: true,
            lines: vec![
                r#"{"type":"step","text":"line 1"}"#.to_string(),
                r#"{"type":"step","text":"line 2"}"#.to_string(),
                r#"{"type":"step","text":"line 3"}"#.to_string(),
            ],
            offset,
            snapshot,
        },
    ))
}

#[test]
fn a_live_run_never_gates_the_stream() {
    // No `run_finished` in the detail: run 11 is live, its snapshot is
    // nothing, and the tail streams the old way - the gate must not
    // fire on a guess.
    let spans = vec![sp(
        "2026-12-01T09:00:00Z",
        "run_started",
        Some(11),
        json!({ "model": "claude-3" }),
    )];
    let mut state = state_with(spans);
    let msg = tail(&mut state, Snapshot::absent(), 120);
    let effects = update(&mut state, msg);
    assert_eq!(state.run.snapshot, None, "a live run derives no status");
    assert_eq!(state.run.blocks.len(), 3, "the live stream never gates");
    assert!(effects.is_empty());
    assert_eq!(state.run.tail_offset, 120);
}

#[test]
fn a_pending_snapshot_withholds_the_partial_replay() {
    // Regression (issue #117): the run has finished, the ingest pass
    // has stamped "not fully consumed", yet the tail still carries log
    // lines. Folding them must install none of them - the partial copy
    // would flicker away and be refilled, which is exactly the bug.
    let mut state = state_with(spans_finished());
    let msg = tail(&mut state, Snapshot::observed(true, false), 120);
    let effects = update(&mut state, msg);
    assert_eq!(state.run.snapshot, Some(SnapshotStatus::Pending));
    assert!(
        state.run.blocks.is_empty(),
        "a pending snapshot never shows even one block"
    );
    assert!(effects.is_empty());

    // Every later tail while still pending: the answer stays withheld
    // and only the resume offset advances.
    let msg = tail(&mut state, Snapshot::observed(true, false), 800);
    let effects = update(&mut state, msg);
    assert_eq!(state.run.snapshot, Some(SnapshotStatus::Pending));
    assert!(state.run.blocks.is_empty());
    assert_eq!(state.run.tail_offset, 800);
    assert!(effects.is_empty());

    // A tail answer with no stamp yet (the mirror landed after the
    // stamp pass - or an un-migrated store): unknown consumed reads as
    // not-consumed, so nothing is shown either.
    let msg = tail(
        &mut state,
        Snapshot {
            present: true,
            consumed: None,
        },
        900,
    );
    let _ = update(&mut state, msg);
    assert_eq!(state.run.snapshot, Some(SnapshotStatus::Pending));
    assert!(state.run.blocks.is_empty());
}

#[test]
fn an_unavailable_snapshot_says_so_and_shows_nothing() {
    // The run finished but no mirror ever landed: the graceful message,
    // never a pretend-empty transcript, never a partial replay.
    let mut state = state_with(spans_finished());
    let msg = tail(&mut state, Snapshot::absent(), 120);
    let _ = update(&mut state, msg);
    assert_eq!(state.run.snapshot, Some(SnapshotStatus::Unavailable));
    assert!(state.run.blocks.is_empty());
    assert_eq!(state.run.tail_offset, 120);
}

#[test]
fn a_completed_snapshot_releases_the_final_summary_after_a_refetch() {
    // The gate released while tails ran at withheld offsets: the reads
    // advanced past content the view never got. The fold answers with a
    // whole-log refetch from the start - then the final summary is the
    // truth and every block lands.
    let mut state = state_with(spans_finished());
    state.run.tail_offset = 90;
    let msg = tail(&mut state, Snapshot::observed(true, true), 150);
    let effects = update(&mut state, msg);
    assert_eq!(state.run.snapshot, Some(SnapshotStatus::Complete));
    assert!(
        state.run.blocks.is_empty(),
        "the release refetches; it does not trust the withheld reads"
    );
    assert_eq!(state.run.tail_offset, 0);
    let Effect::TailRunLog { token, .. } = effects[0] else {
        panic!("the refetch asks for the log");
    };
    assert_eq!(
        token,
        state.loads.tail.latest_token().expect("a token was issued"),
        "the one-shot refetch asks the worker for the whole log"
    );

    // The refetched tail answers: the blocks land, whole.
    let msg = tail(&mut state, Snapshot::observed(true, true), 150);
    let effects = update(&mut state, msg);
    assert_eq!(state.run.blocks.len(), 3);
    assert!(effects.is_empty());
    assert_eq!(state.run.tail_offset, 150);

    // A finished run that was never gated (blocks already flowing when
    // the status completed) keeps appending - no spurious refetch.
    let mut state = state_with(spans_finished());
    state.run.blocks = Vec::new();
    state.run.tail_offset = 0;
    let msg = tail(&mut state, Snapshot::observed(true, true), 150);
    let _ = update(&mut state, msg);
    assert_eq!(state.run.blocks.len(), 3);
    assert_eq!(state.run.tail_offset, 150);
}

#[test]
fn the_status_table_is_exact_for_every_observation() {
    // Pure contract (issue #117): live → none; finished → unavailable
    // without a snapshot, pending until consumed, complete once it is;
    // the gate withholds pending and unavailable only.
    assert_eq!(snapshot_status(false, Snapshot::absent()), None);
    assert_eq!(snapshot_status(false, Snapshot::observed(true, true)), None);
    assert_eq!(
        snapshot_status(true, Snapshot::absent()),
        Some(SnapshotStatus::Unavailable)
    );
    assert_eq!(
        snapshot_status(true, Snapshot::observed(true, false)),
        Some(SnapshotStatus::Pending)
    );
    assert_eq!(
        snapshot_status(
            true,
            Snapshot {
                present: true,
                consumed: None
            }
        ),
        Some(SnapshotStatus::Pending),
        "unknown consumed reads as pending, never as complete"
    );
    assert_eq!(
        snapshot_status(true, Snapshot::observed(true, true)),
        Some(SnapshotStatus::Complete)
    );
    assert!(transcript_withheld(Some(SnapshotStatus::Pending)));
    assert!(transcript_withheld(Some(SnapshotStatus::Unavailable)));
    assert!(!transcript_withheld(Some(SnapshotStatus::Complete)));
    assert!(!transcript_withheld(None));
}

#[test]
fn the_run_summarises_its_stored_finish_words() {
    // The stored summary the pending tab names (issue #117): status and
    // duration from the run's own `run_finished` metadata.
    let state = state_with(spans_finished());
    let d = state.detail.expect("the detail folds");
    let row = d
        .groups
        .iter()
        .flat_map(|g| g.rows.iter())
        .find(|row| row.kind == "run_finished")
        .expect("the finished run carries its run_finished row");
    assert_eq!(row.summary, "run finished · success · 12s");
}

#[test]
fn an_automations_own_name_is_the_whole_display_label() {
    // Regression (issue #117): the automation's name is the label,
    // whole. No trim-collision, no fallback to event/action.
    assert_eq!(
        run_label(Some("verify-nightly-sweep"), "issues/opened"),
        "verify-nightly-sweep"
    );
    // A blank or missing name is no name: the built-in fallback stands.
    assert_eq!(run_label(Some("  "), "issues/opened"), "issues/opened");
    assert_eq!(run_label(None, "issues/opened"), "issues/opened");
    // A name that collides with a built-in key verbatim is still used
    // as a name, whole.
    assert_eq!(run_label(Some("verify"), "issues/opened"), "verify");
}

#[test]
fn the_column_key_resolves_from_stage_metadata_never_the_label() {
    // Regression (issue #117): a custom automation named
    // `verify-nightly-sweep` must land in the column its stage metadata
    // names - here `sweep` - and never in the built-in `verify` column
    // because of its name. `run_column_key` takes no label parameter
    // (structurally, the label cannot be consulted); the key comes from
    // the stage alone.
    assert_eq!(run_column_key(Some("sweep"), "verify"), "sweep");
    // No (or blank) stage metadata: the board default, never a guess.
    assert_eq!(run_column_key(None, "verify"), "verify");
    assert_eq!(run_column_key(Some("  "), "verify"), "verify");
    // The label text the run carries is never a key input: with the
    // stage absent, the default wins even though the label contains
    // "verify" verbatim.
    let label = run_label(Some("verify-nightly-sweep"), "issues/opened");
    assert!(label.contains("verify"), "the regression's premise");
    assert_eq!(
        run_column_key(None, "verify"),
        "verify",
        "a label that substring-matches a built-in key still resolves the default"
    );
    assert!(!transcript_withheld(None), "sanity: live runs stream");
}

#[test]
fn the_timeline_group_carries_the_whole_label_and_the_header_leads_with_it() {
    // The detail fold names run 11 with the automation's own name, from
    // the run_started metadata; the header leads with it. A run with
    // no automation keeps the built-in naming.
    let mut spans = spans_finished();
    spans.insert(
        0,
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({ "model": "claude-3", "automation": "verify-nightly-sweep", "stage": "sweep" }),
        ),
    );
    spans.remove(1); // the label comes from the earliest start anyway
    let d = detail(&item(), &spans);
    let group = d
        .groups
        .iter()
        .find(|g| g.run == Some(11))
        .expect("run 11 groups");
    assert_eq!(
        group.label.as_deref(),
        Some("verify-nightly-sweep"),
        "the label is the automation's name, whole"
    );
    let cards = vec![answered(11)];
    assert_eq!(
        group_header(group, &cards),
        "verify-nightly-sweep · Run 11 · answered"
    );

    // No automation metadata: built-in naming, unchanged.
    let built_in = detail(&item(), &spans_finished());
    let group = built_in
        .groups
        .iter()
        .find(|g| g.run == Some(11))
        .expect("run 11 groups");
    assert_eq!(group.label, None);
    assert_eq!(group_header(group, &cards), "Run 11 · answered");
}

/// One finished scorecard for run `run`, the `answered` outcome the
/// header assertions below read.
fn answered(run: u64) -> Scorecard {
    Scorecard {
        cross_run_attachment_attempts: 0,
        attachment_shadow_attempts: 0,
        last_reply: None,
        failure_cause: None,
        reason_class: None,
        item: Some(item()),
        run,
        factory: String::new(),
        model: None,
        agent: None,
        work_type: None,
        turn: None,
        fallbacks: 0,
        ci_runs: 0,
        ci_red: 0,
        first_pass_ci: None,
        verdicts_failed: 0,
        action_failures: 0,
        action_ambiguous: 0,
        duration_s: None,
        time_to_green_s: None,
        outcome: Outcome::Answered,
        classification: spiral_core::scorecard::classify_outcome(Outcome::Answered),
        finished_ts: None,
        escaped: false,
        source_identity: None,
        issue_url: None,
        failure_reason: None,
        failed_step: None,
        runner: None,
        owner: None,
        attribution: None,
        validation_fallback: None,
        model_requested: None,
        model_executed: None,
        reached_sdk: false,
        peak_context_fill: None,
        final_context_fill: None,
        compaction_count: 0,
        sandbox_allocation: None,
        delivered_payload_bytes: 0,
        wake_fold_count: 0,
        digest_count: 0,
        desktop_id: None,
        desktop_disk_bytes: 0,
        desktop_boot_seconds: 0.0,
        principal: None,
        environment: None,
        throughput: None,
        secrets_hardening: None,
    }
}

#[test]
fn a_markdown_link_name_speaks_only_its_text() {
    // Regression (issue #117, the plain-text trap): a run name that
    // carries markdown link syntax paints only its text in every
    // plain-text context - badges, tooltips, summary lines. The URL is
    // markup and never leaks; a name that merely looks like markdown
    // (no complete link) keeps every byte it came with.
    assert_eq!(
        run_label(
            Some("[nightly verify](https://ci.example/sweep/1)"),
            "issues/opened"
        ),
        "nightly verify"
    );
    // An image-syntax name collapses the same way - its alt text speaks.
    assert_eq!(
        run_label(Some("![sweep](https://img.example/s.png)"), "issues/opened"),
        "sweep"
    );
    // Text around links keeps its shape; each of several links
    // collapses to its own text.
    assert_eq!(
        run_label(
            Some("check [docs](https://doc.example), then [ci](https://ci.example)"),
            "issues/opened"
        ),
        "check docs, then ci"
    );
    // Nested links collapse to the innermost text - what an operator
    // would have read.
    assert_eq!(
        run_label(
            Some("[[a](https://b.example)](https://c.example)"),
            "issues/opened"
        ),
        "a"
    );
    // Unmatched brackets are not links: nothing is mangled.
    assert_eq!(
        run_label(Some("[not a link"), "issues/opened"),
        "[not a link"
    );
    assert_eq!(
        run_label(Some("[odd ]( gap"), "issues/opened"),
        "[odd ]( gap"
    );
    // A name that strips to nothing is no name: the fallback stands.
    assert_eq!(
        run_label(Some("[](https://x.example)"), "issues/opened"),
        "issues/opened"
    );
    // A plain name passes through exactly as before.
    assert_eq!(
        run_label(Some("verify-nightly-sweep"), "issues/opened"),
        "verify-nightly-sweep"
    );
    // Deep nesting unwinds layer by layer, to the innermost text - a
    // loop's way, never the stack's: a crafted name can nest as deeply
    // as it likes and the fold still answers.
    let mut deep = String::from("core");
    for _ in 0..500 {
        deep = format!("[{deep}](https://x.example)");
    }
    assert_eq!(plain_label(&deep), "core");
}

#[test]
fn a_markdown_link_name_leads_the_header_as_its_text() {
    // The plain-text trap through the detail fold (issue #117): the
    // group's label and the header the desktop paints carry the
    // automation's text, never its markup - while the board column key
    // still resolves from the stage metadata alone, untouched by what
    // the name says.
    let mut spans = spans_finished();
    spans.insert(
        0,
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({
                "model": "claude-3",
                "automation": "[nightly verify](https://ci.example/sweep/1)",
                "stage": "sweep"
            }),
        ),
    );
    spans.remove(1); // the label comes from the earliest start anyway
    let d = detail(&item(), &spans);
    let group = d
        .groups
        .iter()
        .find(|g| g.run == Some(11))
        .expect("run 11 groups");
    assert_eq!(
        group.label.as_deref(),
        Some("nightly verify"),
        "the label is the name's text, never the markdown"
    );
    let cards = vec![answered(11)];
    assert_eq!(
        group_header(group, &cards),
        "nightly verify · Run 11 · answered"
    );
    // The column key is the stage metadata's, never the label's.
    assert_eq!(run_column_key(Some("sweep"), "verify"), "sweep");
}

#[test]
fn the_counts_speak_for_the_runs_not_the_groups() {
    // Regression (issue #117, the counting trap): grouped and ungrouped
    // runs alike count as individual runs everywhere the summaries
    // count - the fold carries every distinct run number, the detail
    // timeline partitions every span exactly once across its groups,
    // and the fleet's badge rows count every item, not the shape the
    // runs arrived in. Nothing counts a group in a run's place.
    let spans = vec![
        // A runless span before any run: the "before first run" group.
        sp("2026-12-01T08:55:00Z", "event_seen", None, json!({})),
        // Runs 11 and 12, each grouped by its own window.
        sp(
            "2026-12-01T09:00:00Z",
            "run_started",
            Some(11),
            json!({ "model": "claude-3" }),
        ),
        sp(
            "2026-12-01T09:05:00Z",
            "run_finished",
            Some(11),
            json!({ "status": "success", "duration_s": 12.0 }),
        ),
        sp(
            "2026-12-01T09:10:00Z",
            "run_started",
            Some(12),
            json!({ "model": "claude-3" }),
        ),
        // Run 13: spans but no `run_started` - the ungrouped orphan.
        sp(
            "2026-12-01T09:20:00Z",
            "run_finished",
            Some(13),
            json!({ "status": "failed", "duration_s": 4.0 }),
        ),
    ];
    let d = detail(&item(), &spans);
    assert_eq!(
        d.view.runs,
        vec![11, 12, 13],
        "the fold counts three individual runs, not the two groups"
    );
    // The timeline groups partition the spans - grouped or not, every
    // span sits in exactly one group, and one group carries each run.
    let total: usize = d.groups.iter().map(|g| g.rows.len()).sum();
    assert_eq!(total, spans.len(), "every span sits in exactly one group");
    let run_runs: Vec<u64> = d.groups.iter().filter_map(|g| g.run).collect();
    assert_eq!(run_runs, vec![11, 12, 13], "one group per individual run");

    // The fleet's badge rows count the items: the two-run item and the
    // one-run item are two records, however their runs grouped.
    let solo = vec![sp(
        "2026-12-01T09:30:00Z",
        "run_finished",
        Some(13),
        json!({ "status": "success", "duration_s": 8.0 }),
    )];
    let rows = fleet(&[d.view, detail(&item(), &solo).view], &BTreeSet::new());
    assert_eq!(rows.len(), 1, "one repo, both items folded into it");
    assert_eq!(
        rows[0].total, 2,
        "the badge counts two items - a grouped pair and a solo run"
    );
}
