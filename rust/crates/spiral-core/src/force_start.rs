//! spiral_core::force_start — the operator's manual run trigger (issue
//! #141, ADR-0001 D2). An operator who is confident an agent can handle
//! a work item force-starts it: the pre-analysis gates are skipped, the
//! run is queued through the normal queue with an elevated priority
//! flag, and the manual origin is recorded on the span. The pure half:
//!
//!   - [`plan`], the pure check: whether an item accepts a manual
//!     invocation right now, and why not when it does not — an enabled
//!     trigger missing (the manual path does not exist without one),
//!     a run already in flight, a manual run already queued, or the
//!     state not accepting manual invocation;
//!   - [`status`], the button state: visible, allowed, pending and the
//!     linked attempt — the same projection [`crate::retry::status`]
//!     gives the retry button, read off the same spans;
//!   - [`FORCE_START_KIND`], the span kind the server (and the desktop
//!     app's worker) appends on a successful force-start — a new span
//!     linked to the same work item, never a rewrite of the item's
//!     history (the store is append-only).
//!
//! The fold (`state::fold`) reads the appended span: an invokable item
//! (seen, queued or parked) re-queues, so the next pass picks the run up
//! through the normal queue, and every span of every earlier run stays
//! readable in place.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The clock-shaped double-submit guard is the server's
//! edge concern (`spiral-cli::serve` owns it); the core only sees the
//! spans.

use crate::intake::IntakeJob;
use crate::span::{ItemRef, Span};
use crate::stage_history::{run_statuses, RunStatus};
use crate::state::{fold, ItemState};
use crate::trigger_engine::TriggerRule;
use serde::Serialize;

/// The span kind the server appends on a successful force-start (issue
/// #141). The kind is open (ADR-0001 D4); the state fold maps it: an
/// invokable item re-queues, any other state stays as it is.
pub const FORCE_START_KIND: &str = "force_started";

/// The `attrs` key marking the manual trigger origin (issue #141): the
/// span records *where* the run was invoked from, and a manual one
/// carries [`ORIGIN_MANUAL`].
pub const ORIGIN_ATTR: &str = "origin";

/// The manual trigger origin's spelling (issue #141): the operator
/// pressed the button (or named the endpoint) — no gate passed it.
pub const ORIGIN_MANUAL: &str = "manual";

/// The `attrs` key carrying the operator identity (issue #141): *who*
/// invoked the run. The endpoint body names one; the span always keeps
/// some spelling of the invoker, never an empty string.
pub const OPERATOR_ATTR: &str = "operator";

/// The `attrs` key carrying the elevated priority flag (issue #141): a
/// manually triggered run queues ahead of the automatically queued ones.
pub const PRIORITY_ATTR: &str = "priority";

/// The elevated priority spelling (issue #141).
pub const PRIORITY_ELEVATED: &str = "elevated";

/// The `attrs` key of the force-start flag itself (issue #141): the
/// boolean that marks the span — and the queued run it starts — as a
/// manual override of the pre-analysis gates.
pub const FLAG_ATTR: &str = "force_start";

/// The `attrs` key carrying an operator's optional note (issue #141).
pub const NOTE_ATTR: &str = "note";

/// The operator spelling the fold and the API serve when a request
/// names none: an operator identity is never an empty string, so the
/// default names the local operator plainly.
pub const DEFAULT_OPERATOR: &str = "operator";

/// Why a manual run may not start right now (issue #141's known
/// pitfalls). The codes are the API's `reason` spellings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejection {
    /// No enabled trigger rule covers the work item — the manual path
    /// is the trigger's own capability, and it does not exist without
    /// one (pitfall: configuration mismatch between trigger setup and
    /// the manual path).
    TriggerNotConfigured,
    /// A force-start is already queued and no run has linked yet — a
    /// second invocation would enqueue duplicate agent work (pitfall:
    /// concurrent invocations).
    RunAlreadyPending,
    /// The work item already has a run in flight — a manual run would
    /// collide with the live attempt.
    AttemptInFlight { run: u64 },
    /// The item's state does not accept manual invocation — only a
    /// `seen`, `queued` or `parked` item does (issue #141).
    NotInvokable { state: Option<String> },
}

impl Rejection {
    /// The snake_case spelling the API response carries as `reason`.
    pub fn code(&self) -> &'static str {
        match self {
            Rejection::TriggerNotConfigured => "trigger_not_configured",
            Rejection::RunAlreadyPending => "run_already_pending",
            Rejection::AttemptInFlight { .. } => "attempt_in_flight",
            Rejection::NotInvokable { .. } => "not_invokable",
        }
    }

    /// The operator-facing one-liner the API response carries as
    /// `message`; every word explains, never blames.
    pub fn message(&self) -> String {
        match self {
            Rejection::TriggerNotConfigured => {
                "no enabled trigger covers this work item — the manual \
                 run path only exists for a configured trigger"
                    .to_string()
            }
            Rejection::RunAlreadyPending => {
                "a manual run of this work item is already queued — it \
                 has not started yet"
                    .to_string()
            }
            Rejection::AttemptInFlight { run } => {
                format!("run {run} is still in flight — a manual run would collide with it")
            }
            Rejection::NotInvokable { state: None } => {
                "the work item has no lifecycle state yet — there is \
                 nothing to force-start"
                    .to_string()
            }
            Rejection::NotInvokable { state: Some(state) } => format!(
                "the work item is in the {state} state — manual runs \
                 only start seen, queued or parked items"
            ),
        }
    }
}

/// Whether an enabled trigger rule covers `item` (issue #141): exactly
/// the same rules table the backend reads (`GET /api/triggers`, the
/// trigger artifact) — a rule counts when it is enabled and its scopes
/// reach the item (no repo scope matches any repo, a set one matches
/// the item's repo; the item scope, when set, must name this item).
pub fn trigger_configured(rules: &[TriggerRule], item: &ItemRef) -> bool {
    let repo = format!("{}/{}", item.owner, item.repo);
    let item_text = item.to_string();
    rules.iter().any(|rule| {
        if !rule.enabled {
            return false;
        }
        if let Some(want) = &rule.repo {
            if *want != repo {
                return false;
            }
        }
        if let Some(want) = &rule.item {
            if *want != item_text {
                return false;
            }
        }
        true
    })
}

/// The operator-facing words under the desktop button's disabled state
/// (issue #141): the reason code the [`status`] fold writes, spelled as
/// the one-liner the inspector paints. Same story as [`Rejection::message`]
/// on the API side — explaining, never blaming.
pub fn reason_words(reason: &str) -> &'static str {
    match reason {
        "attempt_in_flight" => "A run is in flight — the manual run would collide with it.",
        "run_already_pending" => "A manual run is already queued — it has not started yet.",
        "trigger_not_configured" => "No enabled trigger covers this work item.",
        "not_invokable" => "This item's state does not accept a manual run.",
        // The allowed status carries an empty reason; anything else is a
        // code this build does not know — the general words, never a lie.
        _ => "The item cannot take a manual run right now.",
    }
}

/// The item states the manual path starts (issue #141): seen, queued or
/// parked. Everything else — runs in flight, the done states, the
/// failed states the retry owns — does not.
fn invokable(state: Option<ItemState>) -> bool {
    matches!(
        state,
        Some(ItemState::Seen) | Some(ItemState::Queued) | Some(ItemState::Parked)
    )
}

/// Whether the item's spans name a state that accepts manual
/// invocation (issue #141's UI half); the folded state is the same
/// read the fold maps [`FORCE_START_KIND`] against.
pub fn invokable_state(spans: &[Span]) -> bool {
    invokable(fold(spans).state)
}

/// Why a manual run is refused, computed over the same spans [`plan`]
/// reads and in its order. Exposed for the status projection and the
/// tests; the endpoint calls [`plan`] directly.
fn rejection(spans: &[Span], trigger_configured: bool) -> Option<Rejection> {
    if !trigger_configured {
        return Some(Rejection::TriggerNotConfigured);
    }
    // Pitfall: a manual run colliding with the live attempt. Any run
    // the spans opened and never finished blocks the path.
    if let Some((&run, _)) = run_statuses(spans)
        .iter()
        .rev()
        .find(|(_, status)| **status == RunStatus::InFlight)
    {
        return Some(Rejection::AttemptInFlight { run });
    }
    // Pitfall: concurrent invocations enqueueing duplicate runs. A
    // force-start span with no run linked after it is already in the
    // queue — the second invocation refuses here, whatever the
    // server's double-submit guard window said.
    if let Some(at) = spans.iter().rposition(|span| span.kind == FORCE_START_KIND) {
        if !spans[at + 1..]
            .iter()
            .any(|span| span.kind == "run_started")
        {
            return Some(Rejection::RunAlreadyPending);
        }
    }
    // The state must accept manual invocation.
    let view = fold(spans);
    if !invokable(view.state) {
        let spelled = view
            .state
            .and_then(|state| serde_json::to_value(state).ok())
            .and_then(|value| value.as_str().map(str::to_string));
        return Some(Rejection::NotInvokable { state: spelled });
    }
    None
}

/// The pure manual-trigger check (issue #141): may this work item be
/// force-started, given exactly the spans the store holds and whether
/// an enabled trigger covers it?
///
/// The `spans` slice is one item's trace in store order (`ts`, then
/// `id`). The checks, in the guards' order:
///
///   1. the trigger configuration is on ([`Rejection::TriggerNotConfigured`])
///      — the manual path without a trigger would be an ungated
///      duplicate of every run path;
///   2. a run still in flight collides ([`Rejection::AttemptInFlight`]);
///   3. a manual run already queued (and not yet linked to an attempt)
///      refuses a second invocation ([`Rejection::RunAlreadyPending`]);
///   4. the item's state must be seen, queued or parked
///      ([`Rejection::NotInvokable`]).
pub fn plan(spans: &[Span], trigger_configured: bool) -> Result<(), Rejection> {
    match rejection(spans, trigger_configured) {
        Some(rejection) => Err(rejection),
        None => Ok(()),
    }
}

/// The manual run still owed to the operator (issue #141): the item's
/// latest `force_started` span while no later span says the queue
/// served it — a `run_started` (the attempt picked it up), a `queued`
/// (the enqueue's own record, the way the engine's reconcile writes it)
/// or a `run_denied` (issue #208's deterministic refusal: the ticket
/// was served — by a refusal, never by a rerun) all answer. This is the
/// reconcile's pickup key: the invocation surfaces (the API, the CLI,
/// the desktop button) only ever append the span; the runner queue
/// lives in the runner process, so the span is the cross-process queue
/// ticket, and this read is what turns it into one elevated queue
/// entry. Idempotent by construction: as soon as any consumer records
/// the pickup, the `Some` goes away.
pub fn pickup(spans: &[Span]) -> Option<&Span> {
    let at = spans
        .iter()
        .rposition(|span| span.kind == FORCE_START_KIND)?;
    let rest = &spans[at + 1..];
    let served = rest.iter().any(|span| {
        span.kind == "run_started" || span.kind == "queued" || span.kind == "run_denied"
    });
    (!served).then_some(&spans[at])
}

/// The manual-run button's state (issue #141), folded out of the same
/// spans the API serves and the same trigger configuration the backend
/// reads: whether the button renders at all (`visible` — an active
/// trigger and a state that accepts manual invocation, with the
/// in-flight and already-queued moments still visible but disabled),
/// whether a click would be accepted (`allowed`), why not (`reason`),
/// and the pending/linkage probe of a submitted invocation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ForceStartStatus {
    /// The button renders: the trigger is active and the item is
    /// either invokable or in one of the disabled moments (a run in
    /// flight, a manual run queued) — the button never disappears
    /// mid-flight while the trigger stands (pitfall 2), it disables.
    pub visible: bool,
    /// A manual run may start now (`plan` accepts the spans).
    pub allowed: bool,
    /// [`Rejection::code`] spelling when not allowed; `""` when allowed.
    pub reason: String,
    /// A force-start span exists and no later run started — the queued
    /// manual run has not been picked up yet.
    pub pending: bool,
    /// The linked attempt's run id once a `run_started` span followed
    /// the latest force-start span.
    pub attempt_run: Option<u64>,
}

/// The pure status read behind the API's `manual_run` field and the
/// desktop button's state (issue #141).
pub fn status(spans: &[Span], trigger_configured: bool) -> ForceStartStatus {
    let flight = rejection(spans, trigger_configured);
    let allowed = flight.is_none();
    // The linkage probe: the last force-start span, then any later
    // `run_started`.
    let force_at = spans.iter().rposition(|span| span.kind == FORCE_START_KIND);
    let (attempt_run, pending) = match force_at {
        Some(at) => {
            let linked = spans[at + 1..]
                .iter()
                .find(|span| span.kind == "run_started");
            match linked {
                Some(span) => (span.run, false),
                None => (None, true),
            }
        }
        None => (None, false),
    };
    // Visible whenever the trigger stands and the item's folded state
    // is in the manual-invocation lifecycle window: `seen`, `queued` or
    // `parked` (invokable) — or `building`, the disabled moment while a
    // run is in flight (the acceptance criterion's disabled state). A
    // done, failed or merged state hides the button; no transient read
    // can blank it while the trigger stands (pitfall 2).
    let view = fold(spans);
    let visible = trigger_configured
        && matches!(
            view.state,
            Some(ItemState::Seen | ItemState::Queued | ItemState::Parked | ItemState::Building)
        );
    ForceStartStatus {
        visible,
        allowed,
        reason: flight
            .as_ref()
            .map(|rejection| rejection.code().to_string())
            .unwrap_or_default(),
        pending,
        attempt_run,
    }
}

/// The span the endpoint (and the CLI) appends on a successful
/// force-start (issue #141): linked to the same work item, kind
/// [`FORCE_START_KIND`], with the manual trigger origin, the operator
/// identity, the force-start flag and the elevated priority on its
/// `attrs` — the words the fold and the audit trail read back. The
/// operator identity is never an empty string: an unnamed operator is
/// [`DEFAULT_OPERATOR`], a named one is trimmed and capped at 200
/// characters. A trimmed-empty note rides nothing.
#[must_use]
pub fn force_start_span(item: &ItemRef, ts: f64, operator: &str, note: Option<&str>) -> Span {
    let mut attrs = serde_json::Map::new();
    attrs.insert(ORIGIN_ATTR.into(), serde_json::json!(ORIGIN_MANUAL));
    attrs.insert(FLAG_ATTR.into(), serde_json::json!(true));
    attrs.insert(PRIORITY_ATTR.into(), serde_json::json!(PRIORITY_ELEVATED));
    let operator = operator.trim();
    let operator = if operator.is_empty() {
        DEFAULT_OPERATOR
    } else {
        operator
    };
    attrs.insert(
        OPERATOR_ATTR.into(),
        serde_json::json!(operator.chars().take(200).collect::<String>()),
    );
    if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty()) {
        attrs.insert(
            NOTE_ATTR.into(),
            serde_json::json!(note.chars().take(200).collect::<String>()),
        );
    }
    Span::new(
        crate::span::span_id("spiral", &format!("force-start:{item}:{ts}")),
        crate::lifecycle::iso(Some(ts)).unwrap_or_else(|| format!("{ts}")),
        Some(item.clone()),
        None,
        crate::span::Stage::Run,
        FORCE_START_KIND.to_string(),
        "spiral",
        "unknown",
        attrs,
    )
}

/// The queue entry one un-served [`pickup`] becomes (issue #141): the
/// manual run is a queue-front job with no webhook identity of its own
/// — the event names `manual`, the delivery is the force-start span's
/// own id (unique per invocation, so the dispatch turn-taking sees one
/// event per request), the payload is `None` (the builder degrades to
/// the repo/issue it already reads) and the force-start flag rides the
/// queue entry, distinguishing it from every automatically queued one.
#[must_use]
pub fn job(item: &ItemRef, force_span_id: &str, epoch: f64) -> IntakeJob {
    IntakeJob {
        item: item.clone(),
        event: "manual".into(),
        action: "force_start".into(),
        delivery: force_span_id.to_string(),
        queued_epoch: epoch,
        payload: None,
        owner: None,
        // The requested model (issue #190): the force-start path has no
        // factory context here — the exec edge stamps the dispatch
        // chain's first entry on the queued span.
        model: None,
        force_start: true,
        runner: Option::None,
        // A force-start run skips the queue and its stages: it
        // dispatches like the operator asked, not through stage 0.
        stage: String::new(),
        step: String::new(),
    }
}

/// The enqueue's own record (issue #141): kind `queued`, on the item,
/// carrying the manual facts beside the auto path's queued epoch — the
/// origin, the operator and the note from the force-start span, the
/// force-start flag and the run number the queue assigned at the head
/// insert. This span is also the pickup's served marker: once the
/// reconcile has written it, the same ticket reads served forever, and
/// an intake restart (queue memory lost) re-serves only a ticket whose
/// job never started.
///
/// The stamp is the one subtlety: trace readers order canonically by
/// `ts`, then `id` — and ids are opaque hashes, so a marker stamped in
/// the same second as its ticket could canonically sort *before* it and
/// read back unserved forever (the ticket would re-enqueue on every
/// reconcile). The stamp therefore always moves at least one whole
/// second past the force span's own stamp — strictly after, whichever
/// of the reconcile clock and the request clock ran later.
#[must_use]
pub fn queued_span(item: &ItemRef, run: u64, force_span: &Span, epoch: f64, factory: &str) -> Span {
    let force_epoch =
        crate::lifecycle::to_epoch_scalar(Some(&serde_json::json!(force_span.ts))).unwrap_or(0.0);
    let epoch = epoch.max(force_epoch) + 1.0;
    let mut attrs = serde_json::Map::new();
    attrs.insert("queued_epoch".into(), serde_json::json!(epoch));
    attrs.insert("event".into(), serde_json::json!("manual"));
    attrs.insert("action".into(), serde_json::json!("force_start"));
    attrs.insert(FLAG_ATTR.into(), serde_json::json!(true));
    attrs.insert("run".into(), serde_json::json!(run));
    for key in [ORIGIN_ATTR, OPERATOR_ATTR, NOTE_ATTR] {
        if let Some(value) = force_span.attrs.get(key) {
            attrs.insert(key.into(), value.clone());
        }
    }
    Span::new(
        crate::span::span_id("spiral", &format!("queued|force-start:{}", force_span.id)),
        crate::lifecycle::iso(Some(epoch)).unwrap_or_else(|| format!("{epoch}")),
        Some(item.clone()),
        None,
        crate::span::Stage::Intake,
        "queued",
        "spiral",
        factory,
        attrs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::{span_id, Stage};
    use serde_json::{json, Map};

    /// One span of `kind` for the fixture item, at one second past
    /// 2026-12-10T21:00:00Z * `index` (so store order == ts order).
    fn work_span(kind: &str, index: usize, attrs: Map<String, serde_json::Value>) -> Span {
        Span::new(
            span_id("spiral", &format!("fs-{kind}-{index}")),
            crate::lifecycle::iso(Some(1_765_400.0 + index as f64 * 60.0))
                .unwrap_or_else(|| "2026-12-10T21:00:00Z".into()),
            Some("masoudghanbarii/spiral#141".parse().unwrap()),
            None,
            Stage::Run,
            kind.to_string(),
            "spiral",
            "unknown",
            attrs,
        )
    }

    /// One of [`work_span`]'s spans carrying a run number — the shape a
    /// real runner-written span has.
    fn running_span(
        kind: &str,
        index: usize,
        attrs: Map<String, serde_json::Value>,
        run: u64,
    ) -> Span {
        let mut span = work_span(kind, index, attrs);
        span.run = Some(run);
        span
    }

    fn seen_index() -> Vec<Span> {
        vec![work_span("event_seen", 0, Map::new())]
    }

    fn rule(id: &str, repo: Option<&str>, enabled: bool) -> TriggerRule {
        TriggerRule::validated(
            id,
            crate::trigger_engine::EventKind::Queued,
            repo.map(str::to_string),
            None,
            None,
            None,
            crate::trigger_engine::TriggerAction::RecordOnly,
            enabled,
        )
        .unwrap()
    }

    #[test]
    fn plan_accepts_a_seen_item_under_an_active_trigger() {
        assert!(plan(&seen_index(), true).is_ok());
    }

    #[test]
    fn plan_refuses_without_a_configured_trigger() {
        assert_eq!(
            plan(&seen_index(), false),
            Err(Rejection::TriggerNotConfigured)
        );
    }

    #[test]
    fn plan_refuses_an_item_that_failed_pre_analysis_style_states() {
        let merged = vec![
            work_span("event_seen", 0, Map::new()),
            work_span("pr_merged", 1, Map::new()),
        ];
        assert_eq!(
            plan(&merged, true),
            Err(Rejection::NotInvokable {
                state: Some("merged".to_string())
            })
        );
    }

    #[test]
    fn plan_refuses_when_a_run_is_still_in_flight() {
        let spans = vec![
            work_span("event_seen", 0, Map::new()),
            running_span("run_started", 1, Map::new(), 51),
        ];
        assert_eq!(
            plan(&spans, true),
            Err(Rejection::AttemptInFlight { run: 51 })
        );
    }

    #[test]
    fn plan_refuses_a_building_item_with_no_run_number_yet() {
        // The transition moment: a `run_started` span on file without a
        // run number (the fold says building). The state check refuses.
        let spans = vec![
            work_span("event_seen", 0, Map::new()),
            work_span("run_started", 1, Map::new()),
        ];
        assert_eq!(
            plan(&spans, true),
            Err(Rejection::NotInvokable {
                state: Some("building".to_string())
            })
        );
    }

    #[test]
    fn a_parked_item_is_invokable_again() {
        let spans = vec![
            work_span("event_seen", 0, Map::new()),
            work_span("run_started", 1, Map::new()),
            work_span(
                "run_finished",
                2,
                json!({"status": "failed"}).as_object().unwrap().clone(),
            ),
            work_span("parked", 3, Map::new()),
        ];
        assert!(plan(&spans, true).is_ok());
    }

    #[test]
    fn a_second_rapid_invocation_refuses_until_the_run_links() {
        let mut spans = seen_index();
        spans.push(work_span(FORCE_START_KIND, 1, attrs_manual()));
        assert_eq!(plan(&spans, true), Err(Rejection::RunAlreadyPending));
        // The run linked: the pending refusal clears and the live
        // attempt takes over — an in-flight run is a collision, the
        // same refusal a second manual press gets once the agent is
        // actually working.
        spans.push(running_span("run_started", 2, Map::new(), 51));
        assert_eq!(
            plan(&spans, true),
            Err(Rejection::AttemptInFlight { run: 51 })
        );
    }

    fn attrs_manual() -> Map<String, serde_json::Value> {
        let mut attrs = Map::new();
        attrs.insert(ORIGIN_ATTR.into(), json!(ORIGIN_MANUAL));
        attrs.insert(OPERATOR_ATTR.into(), json!(DEFAULT_OPERATOR));
        attrs.insert(FLAG_ATTR.into(), json!(true));
        attrs.insert(PRIORITY_ATTR.into(), json!(PRIORITY_ELEVATED));
        attrs
    }

    #[test]
    fn trigger_coverage_follows_the_rules_table() {
        let item: ItemRef = "masoudghanbarii/spiral#141".parse().unwrap();
        assert!(trigger_configured(&[rule("on-open", None, true)], &item));
        assert!(trigger_configured(
            &[rule("repo-only", Some("masoudghanbarii/spiral"), true)],
            &item
        ));
        assert!(!trigger_configured(
            &[rule("other-repo", Some("octo/other"), true)],
            &item
        ));
        assert!(!trigger_configured(&[rule("off", None, false)], &item));
    }

    #[test]
    fn status_reports_the_button_states() {
        // Visible and allowed under an active trigger.
        let st = status(&seen_index(), true);
        assert!(st.visible);
        assert!(st.allowed);
        // A trigger without an enabled rule hides the button (pitfall 2
        // toggled off).
        assert!(!status(&seen_index(), false).visible);
        // A queued manual run: visible but disabled and pending.
        let mut spans = seen_index();
        spans.push(work_span(FORCE_START_KIND, 1, attrs_manual()));
        let st = status(&spans, true);
        assert!(st.visible);
        assert!(!st.allowed);
        assert!(st.pending);
        // The run linked: pending clears, the attempt run recorded, the
        // button still renders (disabled — the in-flight moment, the
        // acceptance criterion's disabled state).
        spans.push(running_span("run_started", 2, Map::new(), 51));
        let st = status(&spans, true);
        assert!(st.visible);
        assert!(!st.allowed);
        assert!(!st.pending);
        assert_eq!(st.attempt_run, Some(51));
    }
    #[test]
    fn the_force_start_span_carries_the_manual_origin_and_flag() {
        let item: ItemRef = "masoudghanbarii/spiral#141".parse().unwrap();
        let span = force_start_span(&item, 1_765_400.0, "  masoud  ", Some("  ship it  "));
        assert_eq!(span.kind, FORCE_START_KIND);
        assert_eq!(span.item.as_ref(), Some(&item));
        assert_eq!(span.attrs[ORIGIN_ATTR], json!(ORIGIN_MANUAL));
        assert_eq!(span.attrs[FLAG_ATTR], json!(true));
        assert_eq!(span.attrs[PRIORITY_ATTR], json!(PRIORITY_ELEVATED));
        assert_eq!(span.attrs[OPERATOR_ATTR], json!("masoud"));
        assert_eq!(span.attrs[NOTE_ATTR], json!("ship it"));
        assert_eq!(span.source, "spiral");
        assert_eq!(span.run, None);
        // An unnamed operator is the default spelling, never an empty
        // string; a trimmed-empty note rides nothing.
        let fallback = force_start_span(&item, 1_765_400.0, "   ", Some("   "));
        assert_eq!(fallback.attrs[OPERATOR_ATTR], json!(DEFAULT_OPERATOR));
        assert!(!fallback.attrs.contains_key(NOTE_ATTR));
    }

    #[test]
    fn the_served_marker_stamps_strictly_after_its_ticket() {
        // The reconcile clock and the request clock can land in the same
        // whole second — and trace readers order canonically by `ts`,
        // then by hash `id`, so an equal-second marker could sort before
        // its own force span and read back unserved forever. The stamp
        // always moves past the ticket's own stamp.
        let item: ItemRef = "masoudghanbarii/spiral#141".parse().unwrap();
        let span = force_start_span(&item, 1_765_400.0, "octocat", None);
        let marker = queued_span(&item, 3, &span, 1_765_400.0, "test-factory");
        assert!(marker.ts > span.ts, "the marker sorts after, even at ties");

        // And the served read holds in the store's canonical order:
        // `(ts, id)` — exactly what `read_item` returns.
        let mut spans = vec![marker.clone(), span.clone()];
        spans.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));
        assert!(pickup(&spans).is_none(), "the ticket reads served");
    }
}
