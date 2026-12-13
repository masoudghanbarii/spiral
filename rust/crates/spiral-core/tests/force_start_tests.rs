//! Force-start tests (issue #141) — the operator's manual run trigger
//! and the fleet UI's manual-run button:
//!
//!   - the `force_started` fold: a seen, queued or parked item
//!     re-queues and the view's force-start flag turns on; other states
//!     keep their state (and still carry the flag);
//!   - [`plan`]: the pre-analysis gates never stand between an operator
//!     and the queue — an item whose intake verdict skipped it
//!     (cooldown, cap, any gate) still force-starts;
//!   - [`status`]: the button's state machine — visible whenever an
//!     enabled trigger stands and the item is in the manual-invocation
//!     window (seen, queued, parked; disabled while a run is in
//!     flight), pending from the accepted invocation until the new
//!     attempt links;
//!   - the trigger toggle (pitfall two): only the configuration's
//!     enabled flag moves the button, and a toggling sequence lands it
//!     back where it was.

use spiral_core::force_start::{
    force_start_span, plan, status, trigger_configured, ForceStartStatus, FLAG_ATTR, NOTE_ATTR,
    OPERATOR_ATTR, ORIGIN_ATTR, ORIGIN_MANUAL, PRIORITY_ATTR, PRIORITY_ELEVATED,
};
use spiral_core::span::{span_id, Span, Stage};
use spiral_core::state::{fold, ItemState};
use spiral_core::trigger_engine::{EventKind, TriggerAction, TriggerRule};

/// One span of one item's trace; `attrs` merged in. The ts strings are
/// all distinct, so store order equals the order the tests spell.
fn span(item: &str, run: Option<u64>, ts: &str, kind: &str, attrs: serde_json::Value) -> Span {
    Span::new(
        span_id("test", &format!("{item}:{run:?}:{ts}:{kind}:{attrs}")),
        ts.into(),
        Some(item.parse().unwrap()),
        run,
        Stage::Run,
        kind,
        "test",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

/// The spans of one finished run, `status` spelled in `finish_attrs` —
/// the way the runner leaves a run's trail on file.
fn finished_run(item: &str, run: u64, at: &str, finish_attrs: serde_json::Value) -> Vec<Span> {
    vec![
        span(
            item,
            Some(run),
            &format!("{at}:00:00Z"),
            "queued",
            serde_json::json!({}),
        ),
        span(
            item,
            Some(run),
            &format!("{at}:30:00Z"),
            "run_started",
            serde_json::json!({}),
        ),
        span(
            item,
            Some(run),
            &format!("{at}:40:00Z"),
            "run_finished",
            finish_attrs,
        ),
    ]
}

/// An enabled-or-not trigger rule covering (or not) the test item's
/// repo, the table [`trigger_configured`] reads.
fn rule(id: &str, repo: Option<&str>, enabled: bool) -> TriggerRule {
    TriggerRule::validated(
        id,
        EventKind::Queued,
        repo.map(str::to_string),
        None,
        None,
        None,
        TriggerAction::RecordOnly,
        enabled,
    )
    .unwrap()
}

const ITEM: &str = "masoudghanbarii/spiral#141";
const REPO: &str = "masoudghanbarii/spiral";

// ---------------------------------------------------------------- fold

/// The appended force-start span re-queues a seen, queued or parked
/// item and turns the view's flag on; every other state keeps its
/// state (a merged item does not move) — and the flag is on for all of
/// them, the manual origin readable even where the run never re-queued.
#[test]
fn test_fold_force_started_requeues_invokable_items() {
    let force = |ts: &str| span(ITEM, None, ts, "force_started", serde_json::json!({}));
    // A seen item re-queues.
    let seen = vec![
        span(
            ITEM,
            None,
            "2026-12-10T21:00:00Z",
            "event_seen",
            serde_json::json!({}),
        ),
        force("2026-12-12T21:00:00Z"),
    ];
    let view = fold(&seen);
    assert_eq!(view.state, Some(ItemState::Queued));
    assert!(view.force_started);
    // A parked item returns the same way (the manual path is the way
    // back from a park, the issue's invokable states).
    let mut parked = finished_run(
        ITEM,
        51,
        "2026-12-10T21",
        serde_json::json!({"status": "failed"}),
    );
    parked.push(span(
        ITEM,
        None,
        "2026-12-11T21:00:00Z",
        "parked",
        serde_json::json!({}),
    ));
    assert_eq!(fold(&parked).state, Some(ItemState::Parked));
    parked.push(force("2026-12-12T22:00:00Z"));
    assert_eq!(fold(&parked).state, Some(ItemState::Queued));
    // A merged item does not move — but the flag records the attempt.
    let mut merged = finished_run(
        ITEM,
        51,
        "2026-12-10T21",
        serde_json::json!({"status": "success"}),
    );
    merged.push(span(
        ITEM,
        None,
        "2026-12-11T21:00:00Z",
        "pr_merged",
        serde_json::json!({}),
    ));
    assert_eq!(fold(&merged).state, Some(ItemState::Merged));
    merged.push(force("2026-12-12T23:00:00Z"));
    let view = fold(&merged);
    assert_eq!(view.state, Some(ItemState::Merged));
    assert!(view.force_started);
    // An item the force-start never touched carries no flag.
    assert!(
        !fold(&finished_run(
            ITEM,
            51,
            "2026-12-10T21",
            serde_json::json!({"status": "success"}),
        ))
        .force_started
    );
}

// ----------------------------------------------------------------- plan

/// Pitfall one: the pre-analysis gates never stand between the
/// operator and the queue. An intake pass judged this item and skipped
/// it (a cooldown gate's skip span rides the item's trace); the item
/// sits seen, unqueued — and the manual path still plans the run.
#[test]
fn test_plan_bypasses_the_pre_analysis_gates() {
    let item = ITEM;
    let mut spans = vec![
        span(
            item,
            None,
            "2026-12-10T21:00:00Z",
            "event_seen",
            serde_json::json!({}),
        ),
        // The gate's verdict that would have blocked the automatic
        // path: a cooldown skip — exactly the shape the intake writes
        // for a judged-and-refused event on a watched item (issue
        // #141's "fails pre-analysis" work item).
        span(
            item,
            None,
            "2026-12-10T21:01:00Z",
            "skipped",
            serde_json::json!({"reason": "cooldown"}),
        ),
    ];
    assert_eq!(fold(&spans).state, Some(ItemState::Seen));
    plan(&spans, true).expect("the manual path runs without the gates");
    // Nothing in the plan even mentions the gate skip: the refusal
    // vocabulary has no gate code at all.
    assert!(matches!(plan(&spans, true), Ok(())));
    // The queue signal the endpoint writes: the span the fold re-queues
    // on. After it, the item reads queued — the run is enqueued.
    spans.push(span(
        item,
        None,
        "2026-12-10T21:02:00Z",
        "force_started",
        serde_json::json!({"origin": "manual", "force_start": true}),
    ));
    assert_eq!(fold(&spans).state, Some(ItemState::Queued));
}

// --------------------------------------------------------------- status

/// The manual-run button's honest lifecycle: visible and allowed on a
/// seen item under an active trigger; pending (still visible,
/// disabled) from the accepted invocation until the new attempt
/// links; disabled through the flight; hidden once the item leaves the
/// manual-invocation window (answered).
#[test]
fn test_status_tracks_the_manual_run_lifecycle() {
    let item = ITEM;
    // Visible and allowed on the seen item.
    let mut spans = vec![span(
        item,
        None,
        "2026-12-10T21:00:00Z",
        "event_seen",
        serde_json::json!({}),
    )];
    let s = status(&spans, true);
    let want = ForceStartStatus {
        visible: true,
        allowed: true,
        reason: String::new(),
        pending: false,
        attempt_run: None,
    };
    assert_eq!(s, want);
    // The accepted invocation: the run is queued but has not linked —
    // pending, still rendered (disabled), a second press refused.
    spans.push(span(
        item,
        None,
        "2026-12-12T21:00:00Z",
        "force_started",
        serde_json::json!({"origin": "manual", "force_start": true}),
    ));
    let s = status(&spans, true);
    assert!(s.visible);
    assert!(!s.allowed);
    assert_eq!(s.reason, "run_already_pending");
    assert!(s.pending, "the queued run has not linked yet");
    assert_eq!(s.attempt_run, None);
    // The new attempt links (a later run_started): no longer pending,
    // still visible and disabled — a run is in flight.
    spans.push(span(
        item,
        Some(52),
        "2026-12-12T21:10:00Z",
        "run_started",
        serde_json::json!({}),
    ));
    let s = status(&spans, true);
    assert!(s.visible, "the in-flight moment keeps the button rendered");
    assert!(!s.allowed);
    assert_eq!(s.reason, "attempt_in_flight");
    assert!(!s.pending, "the attempt linked");
    assert_eq!(s.attempt_run, Some(52));
    // The attempt succeeds: the item is answered, outside the manual
    // window — the button hides until the item is invokable again.
    spans.push(span(
        item,
        Some(52),
        "2026-12-12T21:20:00Z",
        "run_finished",
        serde_json::json!({"status": "success"}),
    ));
    let s = status(&spans, true);
    assert!(!s.visible);
    assert!(!s.allowed);
    assert_eq!(s.reason, "not_invokable");
}

// ------------------------------------------------------------ triggers

/// Pitfall two: the button renders exactly when an enabled trigger
/// covers the item, and a toggling sequence (off, on) lands it back —
/// no transient read can leave it stuck. The same rules table, the
/// same read the backend makes ([`trigger_configured`]).
#[test]
fn test_trigger_toggle_drives_the_button_visibility() {
    let item: spiral_core::span::ItemRef = ITEM.parse().unwrap();
    let spans = vec![span(
        ITEM,
        None,
        "2026-12-10T21:00:00Z",
        "event_seen",
        serde_json::json!({}),
    )];
    // The trigger is on: the button renders.
    assert!(trigger_configured(&[rule("fleet-wide", None, true)], &item));
    assert!(status(&spans, true).visible);
    // Toggled off: the same trace renders nothing.
    assert!(!trigger_configured(
        &[rule("fleet-wide", None, false)],
        &item
    ));
    assert!(!status(&spans, false).visible);
    // Toggled back on: rendered again — the toggle never wedges it.
    assert!(trigger_configured(&[rule("fleet-wide", None, true)], &item));
    assert_eq!(
        status(&spans, true),
        ForceStartStatus {
            visible: true,
            allowed: true,
            reason: String::new(),
            pending: false,
            attempt_run: None,
        }
    );
    // Scope mismatch is the same off: a rule naming another repo never
    // renders the button for this item.
    assert!(!trigger_configured(
        &[rule("other", Some("octo/other"), true)],
        &item
    ));
    // An item-scoped rule reaches exactly its item.
    assert!(trigger_configured(
        &[rule("this-item", Some(REPO.to_owned().as_str()), true)],
        &item
    ));
}

// ----------------------------------------------------------------- span

/// The recorded span carries the manual trigger origin, the operator
/// identity and the force-start flag (the issue's span criterion), on
/// the span the endpoint appends — linked to the same work item,
/// nothing rewritten.
#[test]
fn test_the_recorded_span_carries_the_origin_and_flag() {
    let item: spiral_core::span::ItemRef = ITEM.parse().unwrap();
    let record = force_start_span(&item, 1_765_400.0, "masoud", Some("critical bug"));
    assert_eq!(record.kind, "force_started");
    assert_eq!(record.item.as_ref(), Some(&item));
    assert_eq!(record.attrs[ORIGIN_ATTR], serde_json::json!(ORIGIN_MANUAL));
    assert_eq!(record.attrs[FLAG_ATTR], serde_json::json!(true));
    assert_eq!(
        record.attrs[PRIORITY_ATTR],
        serde_json::json!(PRIORITY_ELEVATED)
    );
    assert_eq!(record.attrs[OPERATOR_ATTR], serde_json::json!("masoud"));
    assert_eq!(record.attrs[NOTE_ATTR], serde_json::json!("critical bug"));
    assert_eq!(record.run, None, "the span is linked, not run-scoped");
}
