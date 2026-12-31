//! spiral_core::notifications - the attention-event detector (issue
//! #298). Pure, like every decision here (ADR-0001 D2): given one item's
//! spans it answers which attention events the spans carry - a move the
//! fold made into [`ItemState::Failed`], one into [`ItemState::Parked`]
//! (the park's own note rides the detail), or a `merge_gate_held` span
//! (issue #235's enforce hold) - each with the snapshots the
//! notification names. The [`Watch`] registry is the detector's only
//! memory: the span keys it already answered for, so a re-fold of the
//! same store answers nothing new and one span reaches the dispatch
//! once. The I/O (the desktop popup, the fallback log, the API) lives
//! beside the server (`spiral_cli::notify`, `spiral_cli::serve`) and in
//! the store (`spiral_store::notifications`) - nothing here touches the
//! disk or a process.

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::notification_content::{recorded, Notice, Origin, NOTICE_ATTR};
use crate::span::Span;
use crate::state::{fold_traced, ItemState};

/// The schema version of one attention event.
pub const SCHEMA_VERSION: u64 = 1;

/// The event kind of a run failure: any move the fold made into
/// [`ItemState::Failed`].
pub const RUN_FAILED: &str = "run_failed";
/// The event kind of a park: any move the fold made into
/// [`ItemState::Parked`] - the budget stops, the dispatch denials, an
/// operator's park.
pub const ITEM_PARKED: &str = "item_parked";
/// The event kind of an enforce hold: one `merge_gate_held` span
/// (issue #235), the gate's refusal of the named head.
pub const MERGE_GATE_HELD: &str = "merge_gate_held";
/// The event kind of a merge (issue #1517): any move the fold made
/// into [`ItemState::Merged`] - the `pr_merged` span's own state move.
pub const ITEM_MERGED: &str = "item_merged";
/// The event kind of a rollback (issue #1517): any move the fold made
/// into [`ItemState::RolledBack`] - the `rolled_back` span's own
/// state move.
pub const ITEM_ROLLED_BACK: &str = "item_rolled_back";
/// The event kind of a raised needs-you flag (issue #5176): one
/// [`crate::needs_you::RAISED_KIND`] span.
pub const NEEDS_YOU: &str = "needs_you";

/// The event kind of a pending question (issue #5155): a `checkpoint`
/// span nobody has answered yet.
pub const NEEDS_INPUT: &str = "needs_input";
/// The `provenance` attr of a `checkpoint` span: its words are the
/// agent's own question, never tool output or a subagent's report.
pub const AGENT_QUESTION: &str = "agent_question";

/// The most characters of a question an alert carries: the agent writes it,
/// and a popup and the log are no place for a transcript.
pub const QUESTION_LIMIT: usize = 500;

/// The user-state key the opt-in lives at (issue #298): the app's
/// toggle writes it through issue #297's synced store, the watcher
/// reads it each tick - default off, and an unreadable store is off.
pub const OPT_IN_KEY: &str = "notifications_enabled";

/// The needs-you popup's own opt-in (issue #5176), apart from
/// [`OPT_IN_KEY`]: default off, and neither one reads the other. The
/// flag shows on the dashboard whatever this says.
pub const NEEDS_YOU_OPT_IN_KEY: &str = "needs_you_notifications_enabled";

/// The notification class (issue #1517): the kinds a notification can
/// carry, as an enum the desktop's click resolver matches exhaustively
/// adding a kind to the wire strings without a resolver case fails
/// here at compile time, not at runtime with a silently dropped click.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationClass {
    /// A run failed: the fold moved the item into [`ItemState::Failed`].
    RunFailed,
    /// The item parked: the fold moved it into [`ItemState::Parked`].
    ItemParked,
    /// The merge gate held a head: one `merge_gate_held` span.
    MergeGateHeld,
    /// The item merged: the fold moved it into [`ItemState::Merged`].
    ItemMerged,
    /// The item rolled back: the fold moved it into
    /// [`ItemState::RolledBack`].
    ItemRolledBack,
    /// A person or a hook raised the needs-you flag.
    NeedsYou,
    /// A run waits for an answer to the agent's question.
    NeedsInput,
    /// A kind this build does not know: kept so a stale payload
    /// (newer store, older app) still resolves and lands somewhere,
    /// never errors.
    #[serde(other)]
    Unknown,
}

/// Every class the detector can emit (issue #1517): the enumeration
/// test pins one resolver case per entry, so a new emit cannot ship
/// without a click handler.
pub const ALL_CLASSES: &[NotificationClass] = &[
    NotificationClass::RunFailed,
    NotificationClass::ItemParked,
    NotificationClass::MergeGateHeld,
    NotificationClass::ItemMerged,
    NotificationClass::ItemRolledBack,
    NotificationClass::NeedsYou,
    NotificationClass::NeedsInput,
];

impl NotificationClass {
    /// The wire kind string this class answers for.
    #[must_use]
    pub const fn kind(self) -> &'static str {
        match self {
            Self::RunFailed => RUN_FAILED,
            Self::ItemParked => ITEM_PARKED,
            Self::MergeGateHeld => MERGE_GATE_HELD,
            Self::ItemMerged => ITEM_MERGED,
            Self::ItemRolledBack => ITEM_ROLLED_BACK,
            Self::NeedsYou => NEEDS_YOU,
            Self::NeedsInput => NEEDS_INPUT,
            Self::Unknown => "",
        }
    }

    /// The class a wire kind string names; anything else is
    /// [`NotificationClass::Unknown`], never a panic.
    #[must_use]
    pub fn from_kind(kind: &str) -> Self {
        match kind {
            RUN_FAILED => Self::RunFailed,
            ITEM_PARKED => Self::ItemParked,
            MERGE_GATE_HELD => Self::MergeGateHeld,
            ITEM_MERGED => Self::ItemMerged,
            ITEM_ROLLED_BACK => Self::ItemRolledBack,
            NEEDS_YOU => Self::NeedsYou,
            NEEDS_INPUT => Self::NeedsInput,
            _ => Self::Unknown,
        }
    }

    /// The notification's title: the class's plain words.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::RunFailed => "Spiral - a work item failed",
            Self::ItemParked => "Spiral - a work item parked",
            Self::MergeGateHeld => "Spiral - the merge gate held a head",
            Self::ItemMerged => "Spiral - a work item merged",
            Self::ItemRolledBack => "Spiral - a work item rolled back",
            Self::NeedsYou => "Spiral - a work item needs you",
            Self::NeedsInput => "Spiral - a work item needs your answer",
            Self::Unknown => "Spiral",
        }
    }
}

/// The route a notification click lands on (issue #1517): the desktop
/// shell's own navigation targets, the same vocabulary the command
/// palette speaks. A payload's class plus its target reference resolve
/// to one of these; the fleet list is the landing of last resort.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Route {
    /// The fleet list - the default and the fallback of last resort.
    Fleet,
    /// One item's timeline: the fleet row focused on that item.
    Item(String),
    /// One item's live run view.
    LiveRun(String),
}

/// Resolve a notification payload's class to the route it lands on
/// (issue #1517): the resolver's one dispatch point. Every class
/// registers a case - an exhaustive match, so a class added to
/// [`NotificationClass`] without one fails the build here; an unknown
/// class (stale payload) and an empty item reference fall through to
/// the fleet list, the logged no-navigation path, never an error.
#[must_use]
pub fn route_for(class: NotificationClass, item: &str) -> Route {
    let target = if item.trim().is_empty() {
        // A payload with no resolvable target: the fleet list, logged
        // by the caller, never a dead end.
        return Route::Fleet;
    } else {
        item
    };
    match class {
        NotificationClass::RunFailed | NotificationClass::ItemRolledBack => {
            Route::Item(target.to_string())
        }
        NotificationClass::ItemParked | NotificationClass::ItemMerged => {
            Route::Item(target.to_string())
        }
        NotificationClass::MergeGateHeld
        | NotificationClass::NeedsYou
        | NotificationClass::NeedsInput => Route::Item(target.to_string()),
        NotificationClass::Unknown => Route::Fleet,
    }
}

/// Where the registry stops growing: past the mark the oldest quarter
/// of the keys drops, so a watcher that runs for years holds a bounded
/// set.
const PRUNE_MARK: usize = 50_000;
const PRUNE_DROP: usize = 12_500;

/// The registry of what the detector already answered (issue #298): the
/// span keys it emitted events for, so the same span never produces two
/// notifications across the watcher's ticks. Restart-quiet by design:
/// the watcher's first pass seeds a fresh registry with everything the
/// store already holds (attention that happened before the watcher
/// started stays behind it) by calling [`seed`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Watch {
    seen: BTreeSet<String>,
}

impl Watch {
    /// An empty registry: the watcher's cold start, before seeding.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `key` is fresh, recording it on the way. `true` says the
    /// caller may emit - exactly once per key.
    fn is_fresh(&mut self, key: String) -> bool {
        self.seen.insert(key)
    }

    /// How many span keys the registry holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    /// Whether the registry holds no keys.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// The bound ride: past the mark, drop a quarter of the keys ("the
    /// oldest" by key order - the keys are opaque, what matters is the
    /// bound and that only that bounded loss of dedup memory ever
    /// rides the drop; the failure mode of a pruned key is an old
    /// event re-emitting once, at most).
    pub fn prune(&mut self) -> usize {
        if self.seen.len() <= PRUNE_MARK {
            return 0;
        }
        let dropped: Vec<String> = self.seen.iter().take(PRUNE_DROP).cloned().collect();
        for key in &dropped {
            self.seen.remove(key);
        }
        dropped.len()
    }
}

/// One attention event (issue #298): what happened, to which item, in
/// which run - every snapshot captured at detection time, never re-read
/// later (a rebuilt backend or a re-run can never make an old event
/// name the wrong thing). The kinds are the three consts above;
/// `detail` is the causing span's own words when it carries any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionEvent {
    /// Schema version; [`SCHEMA_VERSION`] today.
    pub v: u64,
    /// The kind (`run_failed`, `item_parked`, `merge_gate_held`).
    pub kind: String,
    /// The work item, string form (`owner/repo#issue`).
    pub item: String,
    /// The agent run, when one carried the attention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    /// The causing span's RFC 3339 UTC timestamp.
    pub ts: String,
    /// The causing span's id - one span, one event, ever.
    pub span_id: String,
    /// The causing span's own words (its note/reason/detail attrs), or
    /// the kind's plain fallback.
    pub detail: String,
    /// The factory version the causing span stamped (ADR-0001 D9).
    pub factory: String,
    /// The causing span's event source (`daemon`, `ci`, `human`, …).
    pub source: String,
    /// Where `detail` comes from, when a run's [`Notice`] wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    /// The notice's tool marker, present with `origin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_output: Option<bool>,
}

impl AttentionEvent {
    /// The notification's title: the kind's plain words.
    #[must_use]
    pub fn title(&self) -> &str {
        NotificationClass::from_kind(&self.kind).title()
    }

    /// The notification's body: the item and the detail.
    #[must_use]
    pub fn body(&self) -> String {
        format!("{}: {}", self.item, self.detail)
    }

    /// Drop what the event quotes of a run, for a reader who may not read
    /// the item's runs: the kind's plain words stay.
    pub fn withhold_run_words(&mut self) {
        if self.origin.take().is_some() {
            self.tool_output = None;
            self.detail = kind_words(&self.kind).to_string();
        }
    }
}

/// Record what the store already holds, dispatching nothing: the
/// watcher's first pass over a fresh registry, so a restart stays
/// quiet (issue #298). The registry keeps everything the spans answer
/// for, exactly as a dispatching pass would have.
pub fn seed(spans: &[Span], watch: &mut Watch) {
    let _ = detect(spans, watch);
}

/// Detect one item's unreported attention events: fold the whole
/// history (the fold is order-dependent, so the full slice is the only
/// honest input) and report the moves into Failed and Parked plus the
/// `merge_gate_held` spans the registry has not answered yet. Every
/// reported span lands in the registry, whether or not the event
/// dispatches - a key is answered exactly once, and the returned
/// events, in the fold's `ts` order, are the ones to dispatch.
///
/// Fleet-level spans (`item: None`) name no item and produce nothing;
/// an item whose newest state is far past the attention move still
/// reports its unseen failure and park spans - the spans appended
/// while the watcher was away speak when it is back, exactly once.
#[must_use]
pub fn detect(spans: &[Span], watch: &mut Watch) -> Vec<AttentionEvent> {
    // The causing spans by id, for the events' details and snapshots.
    let mut by_id: HashMap<&str, &Span> = HashMap::new();
    for span in spans {
        by_id.insert(span.id.as_str(), span);
    }

    // The transitions into the attention states (issue #209's trace):
    // exactly the moves the fold made, attributed to their spans.
    let mut trace: Vec<crate::state::Transition> = Vec::new();
    let state = fold_traced(spans, Some(&mut trace)).state;

    let mut events: Vec<AttentionEvent> = Vec::new();
    for transition in &trace {
        // The attention kinds only; everything else the fold moved
        // through is no one's desktop popup. `push_event` re-derives
        // the item from the causing span (and skips fleet-level
        // spans), so a bare state name is all the transition owes.
        let Some(to) = transition.to else {
            continue;
        };
        let kind = match to {
            // A stop no timed wait ends (issue #5188) alerts as a failure;
            // a usage limit's wait ends by itself.
            ItemState::Blocked
                if by_id
                    .get(transition.span_id.as_str())
                    .is_some_and(|span| span.kind != crate::quota::WAIT_KIND) =>
            {
                RUN_FAILED
            }
            ItemState::Failed => RUN_FAILED,
            ItemState::Parked => ITEM_PARKED,
            ItemState::Merged => ITEM_MERGED,
            ItemState::RolledBack => ITEM_ROLLED_BACK,
            _ => continue,
        };
        if let Some(span) = by_id.get(transition.span_id.as_str()) {
            push_event(&mut events, watch, kind, span);
        }
    }

    // The enforce holds (issue #235): one event per unseen
    // `merge_gate_held` span, in the store's appended order.
    for span in spans.iter().filter(|s| s.kind == "merge_gate_held") {
        push_event(&mut events, watch, MERGE_GATE_HELD, span);
    }

    // The raised flags (issue #5176): every raise speaks once.
    for span in spans
        .iter()
        .filter(|s| s.kind == crate::needs_you::RAISED_KIND)
    {
        push_event(&mut events, watch, NEEDS_YOU, span);
    }

    // The pending questions (issue #5155), read from the `checkpoint`
    // span alone: only while the item still waits and only for a pause
    // nothing has ended, so an answered question never alerts late.
    if state == Some(ItemState::AwaitingInput) {
        for span in spans.iter().filter(|s| is_pending_question(s, spans)) {
            push_event(&mut events, watch, NEEDS_INPUT, span);
        }
    }

    events
}

/// Whether `span` is an agent's question that still waits.
pub(crate) fn is_pending_question(span: &Span, spans: &[Span]) -> bool {
    span.kind == "checkpoint"
        && span
            .attrs
            .get("provenance")
            .is_none_or(|from| from.as_str() == Some(AGENT_QUESTION))
        && !spans.iter().any(|end| {
            matches!(
                end.kind.as_str(),
                "checkpoint_resumed" | "checkpoint_cancelled" | "checkpoint_expired"
            ) && end.attrs.get("token") == span.attrs.get("token")
        })
}

/// The one event one causing span deserves, when its key is fresh:
/// build it from the span's snapshots, register the key either way.
fn push_event(events: &mut Vec<AttentionEvent>, watch: &mut Watch, kind: &str, span: &Span) {
    // The registry key is kind-scoped, so two attention kinds off one
    // span (a hold whose run also fails) are two events; the same kind
    // refolding the same span is still one.
    let key = format!("{kind}:{}", span.id);
    if !watch.is_fresh(key) {
        return;
    }
    let Some(item) = &span.item else {
        return;
    };
    let (detail, notice) = span_detail(span, kind);
    events.push(AttentionEvent {
        v: SCHEMA_VERSION,
        kind: kind.to_string(),
        item: item.to_string(),
        run: span.run,
        ts: span.ts.clone(),
        span_id: span.id.clone(),
        detail,
        factory: span.factory.clone(),
        source: span.source.clone(),
        origin: notice.as_ref().map(|notice| notice.origin),
        tool_output: notice.map(|notice| notice.tool_output),
    });
}

/// The causing span's own words: the first of its note-like attrs
/// (issue #186's park spelling), a finished run's [`Notice`], or the kind's
/// plain fallback.
fn span_detail(span: &Span, kind: &str) -> (String, Option<Notice>) {
    // A question is the question record's words and nothing else.
    let names: &[&str] = if kind == NEEDS_INPUT {
        &["question"]
    } else {
        &["note", "detail", "reason", "message"]
    };
    let note = names
        .iter()
        .find_map(|name| span.attrs.get(*name).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if let Some(text) = note {
        let text = match kind {
            NEEDS_INPUT => text.chars().take(QUESTION_LIMIT).collect(),
            _ => text.to_string(),
        };
        return (text, None);
    }
    let notice = (span.kind == "run_finished")
        .then(|| recorded(span.attrs.get(NOTICE_ATTR)))
        .flatten();
    match notice {
        Some(notice) => (notice.body.clone(), Some(notice)),
        None => (kind_words(kind).to_string(), None),
    }
}

/// The kind's plain words, the detail no span note offers.
fn kind_words(kind: &str) -> &str {
    match kind {
        RUN_FAILED => "the run failed",
        ITEM_PARKED => "the item parked",
        MERGE_GATE_HELD => "the gate held the head until it clears",
        ITEM_MERGED => "the item merged",
        ITEM_ROLLED_BACK => "the item rolled back",
        NEEDS_INPUT => "the agent named no question - read the transcript",
        _ => "attention",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::span::ItemRef;

    const ITEM: &str = "owner/repo#298";
    const FACTORY: &str = "3fa9c1e2b7d0";

    /// One span of [`ITEM`]: timestamp + kind + attrs, a `daemon`
    /// source, run 11 - the exact shape the spans carry.
    fn sp(ts: &str, run: Option<u64>, kind: &str, attrs: serde_json::Value) -> Span {
        Span::new(
            crate::span::span_id("daemon", &format!("{ts}:{kind}")),
            ts.into(),
            Some(ITEM.parse::<ItemRef>().unwrap()),
            run,
            crate::span::Stage::Run,
            kind,
            "daemon",
            FACTORY,
            attrs.as_object().cloned().unwrap_or_default(),
        )
    }

    /// One fleet-level span (item `None`).
    fn fleet_sp(ts: &str, kind: &str) -> Span {
        Span::new(
            crate::span::span_id("daemon", &format!("{ts}:{kind}")),
            ts.into(),
            None,
            None,
            crate::span::Stage::Run,
            kind,
            "daemon",
            FACTORY,
            serde_json::Map::new(),
        )
    }

    #[test]
    fn a_run_failure_reports_once_and_not_again() {
        let spans = [
            sp("2026-12-18T09:00:00Z", Some(11), "run_started", json!({})),
            sp(
                "2026-12-18T09:30:00Z",
                Some(11),
                "action_failed",
                json!({"status": "failed"}),
            ),
        ];
        let mut watch = Watch::new();
        let events = detect(&spans, &mut watch);
        assert_eq!(events.len(), 1, "one failure move, one event");
        let failed = &events[0];
        assert_eq!(failed.kind, RUN_FAILED);
        assert_eq!(failed.item, ITEM);
        assert_eq!(failed.run, Some(11));
        assert_eq!(failed.factory, FACTORY);
        assert_eq!(failed.source, "daemon");
        // The fold again answers nothing: the registry holds the span.
        assert!(detect(&spans, &mut watch).is_empty());
        // The same spans in a fresh registry report again - a restart
        // without seeding is a replays story, and seeding is the fix.
        let mut fresh = Watch::new();
        assert_eq!(detect(&spans, &mut fresh).len(), 1);
    }

    #[test]
    fn a_refused_run_alerts_and_a_timed_wait_does_not() {
        let start = sp("2026-12-18T09:00:00Z", Some(11), "run_started", json!({}));
        let refused = sp(
            "2026-12-18T09:30:00Z",
            Some(11),
            "run_finished",
            json!({"status": "failed", "blocked": "provider_refusal"}),
        );
        let events = detect(&[start.clone(), refused], &mut Watch::new());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, RUN_FAILED);
        let wait = sp("2026-12-18T09:30:00Z", Some(11), "quota_wait", json!({}));
        assert!(detect(&[start, wait], &mut Watch::new()).is_empty());
    }

    #[test]
    fn a_park_reports_with_the_span_s_own_words() {
        // Two real moves into Parked, the fold's order: the item must
        // leave Parked in between (a park while parked is no state
        // move, so it is no news). Each causing span's own words ride.
        let spans = [
            sp("2026-12-18T09:00:00Z", Some(11), "run_started", json!({})),
            sp(
                "2026-12-18T10:00:00Z",
                None,
                "parked",
                json!({"note": "budget exhausted"}),
            ),
            sp("2026-12-18T11:00:00Z", Some(12), "run_started", json!({})),
            sp(
                "2026-12-18T12:00:00Z",
                None,
                "run_denied",
                json!({"reason": "the owner's authority lapsed"}),
            ),
        ];
        let mut watch = Watch::new();
        let events = detect(&spans, &mut watch);
        assert_eq!(events.len(), 2, "both park moves report");
        assert_eq!(events[0].detail, "budget exhausted");
        assert_eq!(events[1].detail, "the owner's authority lapsed");
        assert_eq!(events[0].kind, ITEM_PARKED);
        assert!(events[0].title().contains("parked"));
    }

    #[test]
    fn a_park_without_a_note_falls_back_to_the_kind_s_words() {
        let spans = [sp("2026-12-18T10:00:00Z", None, "parked", json!({}))];
        let mut watch = Watch::new();
        let events = detect(&spans, &mut watch);
        assert_eq!(events[0].detail, "the item parked");
        assert_eq!(events[0].body(), format!("{ITEM}: the item parked"));
    }

    #[test]
    fn gate_holds_report_once_per_span() {
        let mut attrs = serde_json::Map::new();
        attrs.insert("sha".into(), json!("deadbeefcafe1234"));
        attrs.insert(
            "detail".into(),
            json!("the head holds until the merge gate clears"),
        );
        let span = Span::new(
            crate::span::span_id("gate", "merge_gate_held:deadbeef"),
            "2026-12-18T11:00:00Z".into(),
            Some(ITEM.parse::<ItemRef>().unwrap()),
            Some(9),
            crate::span::Stage::Verify,
            "merge_gate_held",
            "github",
            FACTORY,
            attrs,
        );
        let mut watch = Watch::new();
        let events = detect(
            &[
                sp("2026-12-18T11:01:00Z", Some(9), "queued", json!({})),
                span.clone(),
            ],
            &mut watch,
        );
        assert_eq!(events.len(), 1, "the hold reports, the queue move does not");
        assert_eq!(events[0].kind, MERGE_GATE_HELD);
        assert_eq!(events[0].title(), "Spiral - the merge gate held a head");
        assert!(detect(std::slice::from_ref(&span), &mut watch).is_empty());
    }

    #[test]
    fn fleet_level_spans_name_no_item_and_report_nothing() {
        let mut watch = Watch::new();
        assert!(detect(
            &[
                fleet_sp("2026-12-18T09:00:00Z", "run_started"),
                fleet_sp("2026-12-18T09:30:00Z", "action_failed",)
            ],
            &mut watch
        )
        .is_empty());
    }

    #[test]
    fn seed_keeps_a_restart_quiet() {
        let spans = [
            sp("2026-12-18T09:00:00Z", Some(11), "run_started", json!({})),
            sp(
                "2026-12-18T09:30:00Z",
                Some(11),
                "action_failed",
                json!({"status": "failed"}),
            ),
        ];
        let mut watch = Watch::new();
        seed(&spans, &mut watch);
        assert!(
            detect(&spans, &mut watch).is_empty(),
            "the seed swallowed it"
        );
        // The next tick's new failure still speaks.
        let more = [
            spans.as_slice(),
            &[
                sp("2026-12-18T15:00:00Z", Some(12), "run_started", json!({})),
                sp(
                    "2026-12-18T15:30:00Z",
                    Some(12),
                    "action_failed",
                    json!({"status": "failed"}),
                ),
            ],
        ]
        .concat();
        let events = detect(&more, &mut watch);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].run, Some(12));
    }

    #[test]
    fn the_registry_prunes_beyond_its_bound() {
        // A registry pushed past the mark drops its quarter exactly
        // once per call and reports the count. One item bouncing
        // between Building and Failed gives every failed span its own
        // transition - its own registry key - past the mark.
        let mut watch = Watch::new();
        let loops = PRUNE_MARK + 10;
        let mut spans = Vec::with_capacity(loops * 2);
        for i in 0..loops {
            let started = format!("2026-12-17T09:00:{:06}", i);
            spans.push(sp(&started, Some(11), "run_started", json!({})));
            let failed = format!("2026-12-17T10:00:{:06}", i);
            spans.push(sp(
                &failed,
                Some(11),
                "action_failed",
                json!({"status": "failed"}),
            ));
        }
        let reported = detect(&spans, &mut watch);
        assert_eq!(reported.len(), loops, "every failure move is one event");
        assert!(watch.len() > PRUNE_MARK);
        assert_eq!(watch.prune(), PRUNE_DROP);
        assert_eq!(watch.len(), loops - PRUNE_DROP);
        assert_eq!(watch.prune(), 0, "below the mark the prune is a no-op");
    }

    #[test]
    fn the_event_serialises_beyond_its_schema_field() {
        let span = sp(
            "2026-12-18T09:30:00Z",
            Some(11),
            "parked",
            json!({"reason": "budget"}),
        );
        let mut watch = Watch::new();
        let events = detect(std::slice::from_ref(&span), &mut watch);
        let text = serde_json::to_string(&events[0]).expect("the event serialises");
        assert!(text.contains("\"v\":1"), "{text}");
        assert!(text.contains("\"kind\":\"item_parked\""), "{text}");
        let back: AttentionEvent = serde_json::from_str(&text).expect("the event deserialises");
        assert_eq!(back, events[0]);
    }

    // -- issue #1517: merged and rolled back are attention too -------

    #[test]
    fn a_merge_reports_the_item_and_the_run() {
        let spans = [
            sp("2026-12-18T09:00:00Z", Some(11), "run_started", json!({})),
            sp("2026-12-18T10:00:00Z", Some(11), "pr_merged", json!({})),
        ];
        let mut watch = Watch::new();
        let events = detect(&spans, &mut watch);
        assert_eq!(events.len(), 1, "the merge move reports once");
        assert_eq!(events[0].kind, ITEM_MERGED);
        assert_eq!(events[0].item, ITEM);
        assert_eq!(events[0].run, Some(11));
        assert!(events[0].title().contains("merged"));
        assert!(detect(&spans, &mut watch).is_empty(), "reported once");
    }

    #[test]
    fn a_rollback_reports_the_item() {
        let spans = [
            sp("2026-12-18T09:00:00Z", Some(11), "run_started", json!({})),
            sp(
                "2026-12-18T10:00:00Z",
                Some(11),
                "rolled_back",
                json!({"reason": "the deploy failed its health check"}),
            ),
        ];
        let mut watch = Watch::new();
        let events = detect(&spans, &mut watch);
        assert_eq!(events.len(), 1, "the rollback move reports once");
        assert_eq!(events[0].kind, ITEM_ROLLED_BACK);
        assert_eq!(events[0].detail, "the deploy failed its health check");
        assert!(events[0].title().contains("rolled back"));
    }

    // -- issue #1517: the class enum and the route resolver ----------

    #[test]
    fn every_class_round_trips_its_kind_string() {
        for class in ALL_CLASSES {
            assert_eq!(
                NotificationClass::from_kind(class.kind()),
                *class,
                "{class:?} round-trips"
            );
        }
        assert_eq!(
            NotificationClass::from_kind("something_new"),
            NotificationClass::Unknown,
            "a kind this build does not know is Unknown, never a panic"
        );
    }

    #[test]
    fn every_class_resolves_to_a_route() {
        for class in ALL_CLASSES {
            let route = route_for(*class, "owner/repo#7");
            assert_ne!(route, Route::Fleet, "{class:?} resolves to a view");
            match route {
                Route::Item(item) => assert_eq!(item, "owner/repo#7"),
                _ => panic!("{class:?} resolved to the wrong route shape"),
            }
        }
    }

    #[test]
    fn a_stale_or_empty_payload_lands_on_the_fleet_list() {
        assert_eq!(
            route_for(NotificationClass::Unknown, "owner/repo#7"),
            Route::Fleet,
            "an unknown class never errors, it lands"
        );
        assert_eq!(
            route_for(NotificationClass::RunFailed, "  "),
            Route::Fleet,
            "a missing target lands on the fleet list"
        );
    }

    /// A pause as the runner records it, with the finish that led to it.
    fn paused(run: u64, question: &str) -> Vec<Span> {
        let asked = json!({"token": format!("cp-{run}"), "question": question,
            "provenance": AGENT_QUESTION});
        vec![
            sp("2026-12-18T09:00:00Z", Some(run), "run_started", json!({})),
            sp(
                "2026-12-18T09:01:00Z",
                Some(run),
                "run_finished",
                json!({"status": "checkpoint", "output": "tool noise", "message": "tool noise"}),
            ),
            sp("2026-12-18T09:02:00Z", Some(run), "checkpoint", asked),
        ]
    }

    #[test]
    fn a_pending_question_alerts_once_with_the_question_alone() {
        let spans = paused(11, "Postgres or SQLite?");
        let mut watch = Watch::new();
        let events = detect(&spans, &mut watch);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, NEEDS_INPUT);
        assert_eq!(events[0].run, Some(11));
        assert_eq!(events[0].body(), format!("{ITEM}: Postgres or SQLite?"));
        assert!(detect(&spans, &mut watch).is_empty(), "a refold is quiet");
    }

    #[test]
    fn a_long_question_is_cut() {
        let spans = paused(11, &"é".repeat(QUESTION_LIMIT + 20));
        let events = detect(&spans, &mut Watch::new());
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].detail, "é".repeat(QUESTION_LIMIT));
    }

    #[test]
    fn a_subagent_report_is_never_a_question() {
        let mut spans = paused(11, "I finished the audit");
        spans[2]
            .attrs
            .insert("provenance".into(), json!("subagent_report"));
        assert!(detect(&spans, &mut Watch::new()).is_empty());
    }

    #[test]
    fn an_ended_pause_is_silent_and_its_failure_carries_no_question() {
        let mut spans = paused(11, "Postgres or SQLite?");
        spans.push(sp(
            "2026-12-18T09:03:00Z",
            Some(11),
            "checkpoint_cancelled",
            json!({"token": "cp-11"}),
        ));
        let events = detect(&spans, &mut Watch::new());
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].kind, RUN_FAILED);
        assert_eq!(events[0].detail, "the run failed");
    }
}
