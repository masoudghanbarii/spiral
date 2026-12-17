//! spiral_core::trigger_engine — the integration-event trigger engine
//! (issue #131): user-defined automation rules that fire in response to
//! integration events (a pull request merged, a PR closed, an issue
//! labeled, a run finished), with merge handoff tracking and a stage
//! movement model.
//!
//! Layout of the subsystem (ADR-0001 D2):
//!
//!   - this module is the pure half: the [`TriggerRule`] schema and its
//!     validation, the [`EventKind`] vocabulary of integration events,
//!     rule evaluation ([`matching_rules`]), the merge handoff state
//!     ([`MergeHandoffTracker`]) and the stage-movement record;
//!   - `spiral_store::trigger_state` is the I/O half: the `triggers/`
//!     artifact of the store home (rules, handoff pointers, the stages
//!     and stage-transitions tables with their per-stage-key indexes),
//!     the event pass over ingested spans, and the up/down migration.
//!
//! The three known pitfalls of the issue are answered here, in contract:
//!
//!   1. **Stale handoffs.** A work item has one *current* handoff
//!      pointer ([`MergeHandoffTracker`]); every merge event replaces
//!      it whole (the store write is one file rename — atomic). A PR
//!      closure event only proceeds when it matches the current
//!      pointer, so an earlier merge's stale pointer can never block a
//!      later PR's closure (the regression test proves both directions).
//!   2. **The scope-scoped PR filter the editor must not have to enable
//!      by hand.** [`TriggerRule::validated`] — the one path every
//!      creation and update flows through — sets the rule's PR
//!      scope filter (enabled, repo-scoped) automatically for pull
//!      request events. A rule created through the API or the desktop
//!      UI never needs manual filter configuration.
//!   3. **Stage lookups must not scan every dispatch.** The store keeps
//!      per-stage-key index files (one open, linear read over just that
//!      stage's rows) — never a scan of all dispatches (the store's
//!      regression test proves it on a 10,000-record dataset).
//!
//! Rules are not retroactive: the store pass fires on the events that
//! arrive after the migration bootstrapped (the migration seeds the pass
//! cursors from the store's history, so nothing predating the migration
//! ever fires).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning;
//! `now`, where a timestamp is wanted, is passed in.

use crate::span::{ItemRef, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The schema version of the trigger artifact's records.
pub const TRIGGER_SCHEMA: u64 = 1;

// ------------------------------------------------------------------ events

/// The integration events a rule can fire on (issue #131): the kinds the
/// ingest paths actually produce. GitHub facts come from the `--github`
/// pass (`pr_merged`, `pr_opened`, `ci_completed`, `issue_closed`,
/// `issue_reopened`, `release_published`, and the two the issue adds,
/// `pr_closed` and `issue_labeled`); the daemon lifecycle kinds
/// (`queued`, `run_started`, `run_finished`) let automations key on the
/// run loop. An unknown kind is not a trigger event — evaluation skips
/// it, and validation refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventKind {
    /// The pull request was merged.
    PrMerged,
    /// The pull request was closed without a merge.
    PrClosed,
    /// The pull request was opened.
    PrOpened,
    /// Checks on the pull request completed.
    CiCompleted,
    /// The issue was labeled.
    IssueLabeled,
    /// The issue was closed.
    IssueClosed,
    /// The issue was opened again.
    IssueReopened,
    /// A release shipped the item.
    ReleasePublished,
    /// The run loop queued the item.
    Queued,
    /// An agent run started.
    RunStarted,
    /// An agent run finished.
    RunFinished,
    /// A stage-action catalog move landed (issue #188): the item's
    /// stage changed by the guarded move action, and every declarative
    /// automation keyed on the move may fire.
    StageMoved,
}

impl EventKind {
    /// Every event kind, in vocabulary order (the API's and the UI's
    /// event list).
    pub const ALL: [EventKind; 12] = [
        EventKind::PrMerged,
        EventKind::PrClosed,
        EventKind::PrOpened,
        EventKind::CiCompleted,
        EventKind::IssueLabeled,
        EventKind::IssueClosed,
        EventKind::IssueReopened,
        EventKind::ReleasePublished,
        EventKind::Queued,
        EventKind::RunStarted,
        EventKind::RunFinished,
        EventKind::StageMoved,
    ];

    /// The event kind's canonical name (its serialisation: the span
    /// kind that produces it).
    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::PrMerged => "pr_merged",
            EventKind::PrClosed => "pr_closed",
            EventKind::PrOpened => "pr_opened",
            EventKind::CiCompleted => "ci_completed",
            EventKind::IssueLabeled => "issue_labeled",
            EventKind::IssueClosed => "issue_closed",
            EventKind::IssueReopened => "issue_reopened",
            EventKind::ReleasePublished => "release_published",
            EventKind::Queued => "queued",
            EventKind::RunStarted => "run_started",
            EventKind::RunFinished => "run_finished",
            EventKind::StageMoved => "stage_moved",
        }
    }

    /// One event kind by canonical name; `None` for anything else (an
    /// unknown span kind is not a trigger event).
    pub fn parse(text: &str) -> Option<EventKind> {
        EventKind::ALL
            .iter()
            .copied()
            .find(|kind| kind.as_str() == text)
    }

    /// Pull-request events carry the merge handoff semantics (issue
    /// #131): a merge replaces the pointer, a closure is gated on it,
    /// and the rule's PR scope filter must be enabled for the event to
    /// fire.
    pub fn is_pull_request(self) -> bool {
        matches!(
            self,
            EventKind::PrMerged | EventKind::PrClosed | EventKind::PrOpened
        )
    }
}

impl std::fmt::Display for EventKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

impl serde::Serialize for EventKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for EventKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<EventKind, D::Error> {
        let text = String::deserialize(deserializer)?;
        EventKind::parse(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown trigger event `{text}`")))
    }
}

/// One integration event the engine evaluates (from a span the ingest
/// pass appended, or the API's evaluate call).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerEvent {
    /// The event kind (the span kind the ingest produced).
    pub kind: EventKind,
    /// The work item the event is about; `None` events (item-less
    /// facts, e.g. a repo-level `revert_merged`) never fire a rule —
    /// handoffs, stages and actions are all per item.
    pub item: Option<ItemRef>,
    /// The pull request number, for pull-request events.
    pub pr: Option<i64>,
    /// The label, for `issue_labeled` events.
    pub label: Option<String>,
    /// The event's timestamp (the span's).
    pub ts: String,
    /// The span identity that caused the event, when known — part of
    /// the dispatch id, so a re-read of the same span dispatches once.
    pub span_id: Option<String>,
}

impl TriggerEvent {
    /// One event from a span: the kind must be in the vocabulary, the
    /// `pr` and `label` attrs route from the span's attrs when present.
    /// `None` for a span whose kind is no trigger event at all.
    pub fn from_span(span: &crate::span::Span) -> Option<TriggerEvent> {
        let kind = EventKind::parse(&span.kind)?;
        Some(TriggerEvent {
            kind,
            item: span.item.clone(),
            pr: span.attrs.get("pr").and_then(Value::as_i64),
            label: span
                .attrs
                .get("label")
                .and_then(Value::as_str)
                .map(str::to_string),
            ts: span.ts.clone(),
            span_id: Some(span.id.clone()),
        })
    }
}

// ------------------------------------------------------------------- rules

/// The rule's PR scope filter, configured automatically (issue #131
/// pitfall 2): the editor never has to enable it by hand. A pull-request
/// event only fires the rule when the filter is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PrScopeFilter {
    /// Whether the filter is active. Set to `true` automatically on
    /// every validated rule whose event is a pull-request event.
    pub enabled: bool,
    /// The repo the filter scopes to (`owner/name`), from the rule's
    /// own scope; `None` scopes to any repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

/// What a rule does when it fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerAction {
    /// Move the work item to the rule's target stage (the stage
    /// movement of the trigger engine).
    #[serde(rename = "move_stage")]
    MoveStage,
    /// Record only the dispatch: the automation ran, nothing moved.
    #[serde(rename = "record_only")]
    RecordOnly,
}

impl TriggerAction {
    /// The action's canonical name (its serialisation).
    pub fn as_str(self) -> &'static str {
        match self {
            TriggerAction::MoveStage => "move_stage",
            TriggerAction::RecordOnly => "record_only",
        }
    }
}

fn default_enabled() -> bool {
    true
}

/// One user-defined trigger rule (issue #131): fire on an event, in a
/// scope, and move the item through the pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerRule {
    /// The rule's identity, unique per store. Kept in the slug
    /// alphabet (`a-z0-9._-`), 1–64 characters.
    pub id: String,
    /// The event the rule fires on.
    pub event: EventKind,
    /// The repo scope (`owner/name`); `None` = any repo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The exact item scope (`owner/repo#issue`); `None` = any item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// The label scope, for `issue_labeled` events; `None` = any label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The stage the rule's action moves the item to, when the action
    /// is [`TriggerAction::MoveStage`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_stage: Option<Stage>,
    /// The action the rule performs when it fires.
    pub action: TriggerAction,
    /// Whether the rule is active. Disabled rules never fire.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// The PR scope filter, configured automatically (issue #131's
    /// pitfall 2). Only pull-request events consult it.
    #[serde(default)]
    pub pr_filter: PrScopeFilter,
    /// The creating/patching request's opaque body extensions (issue
    /// #292): the POST keys outside the rule schema's named fields,
    /// verbatim — accepted and persisted, never stripped and never
    /// rejected. Empty (and not serialized) for rules a pre-#292
    /// client or another surface created.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extensions: Map<String, Value>,
}

/// Why a rule document was refused (`TriggerRule::validated`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleError {
    /// The id is empty, too long, or not in the slug alphabet.
    BadId(String),
    /// The repo scope is not `owner/name` (exactly one `/`).
    BadRepo(String),
    /// The item scope is not a work item ref.
    BadItem(String),
    /// `move_stage` without a target stage, or a target stage set on a
    /// `record_only` rule.
    BadAction(String),
}

impl std::fmt::Display for RuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuleError::BadId(text) => write!(
                f,
                "rule id {text:?} is not a 1-64 character slug of a-z, 0-9, '.', '_' or '-'"
            ),
            RuleError::BadRepo(text) => {
                let reason = match crate::repo_slug::parse(text) {
                    Err(e) => e.reason(),
                    Ok(_) => "not owner/name",
                };
                write!(f, "repo scope {text:?} is not owner/name: {reason}")
            }
            RuleError::BadItem(text) => write!(f, "item scope {text:?} is not owner/repo#issue"),
            RuleError::BadAction(reason) => write!(f, "{reason}"),
        }
    }
}

impl std::error::Error for RuleError {}

impl TriggerRule {
    /// The validated form of a user-supplied rule — the one path every
    /// creation and update flows through (the API, the CLI, the desktop
    /// UI). On a pull-request event this sets the PR scope filter
    /// automatically (enabled, scoped to the rule's own repo when it
    /// names one): the issue's pitfall 2 — the editor never has to
    /// enable the filter by hand (the regression test proves it).
    #[allow(clippy::too_many_arguments)]
    pub fn validated(
        id: impl Into<String>,
        event: EventKind,
        repo: Option<String>,
        item: Option<String>,
        label: Option<String>,
        target_stage: Option<Stage>,
        action: TriggerAction,
        enabled: bool,
    ) -> Result<TriggerRule, RuleError> {
        let id = id.into();
        let valid_id = !id.is_empty()
            && id.len() <= 64
            && id.chars().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-')
            });
        if !valid_id {
            return Err(RuleError::BadId(id));
        }
        if let Some(repo) = &repo {
            // The slug rules (issue #225): the scope is judged by the one
            // repository-slug validator, the dot-prefixed special
            // repositories included.
            if crate::repo_slug::parse(repo).is_err() {
                return Err(RuleError::BadRepo(repo.clone()));
            }
        }
        if let Some(item) = &item {
            if ItemRef::parse(item).is_err() {
                return Err(RuleError::BadItem(item.clone()));
            }
        }
        let action = match (action, target_stage) {
            (TriggerAction::MoveStage, None) => {
                return Err(RuleError::BadAction(
                    "move_stage needs the rule's target stage".into(),
                ))
            }
            (TriggerAction::RecordOnly, Some(_)) => {
                return Err(RuleError::BadAction(
                    "record_only carries no target stage".into(),
                ))
            }
            (action, _) => action,
        };
        // The PR scope filter of the issue (pitfall 2): configured here,
        // once, for every pull-request rule — enabled, and scoped to the
        // rule's own repo when the rule scopes to one.
        let pr_filter = if event.is_pull_request() {
            PrScopeFilter {
                enabled: true,
                repo: repo.clone(),
            }
        } else {
            PrScopeFilter::default()
        };
        Ok(TriggerRule {
            id,
            event,
            repo,
            item,
            label,
            target_stage,
            action,
            enabled,
            pr_filter,
            extensions: Map::new(),
        })
    }

    /// Whether the rule fires on an event (issue #131): enabled, the
    /// event kind matches, the scopes match, and — on pull-request
    /// events — the PR scope filter is enabled.
    fn matches(&self, event: &TriggerEvent) -> bool {
        if !self.enabled || self.event != event.kind {
            return false;
        }
        if self.event.is_pull_request() && !self.pr_filter.enabled {
            return false;
        }
        let item_text = event.item.as_ref().map(|item| item.to_string());
        let repo_text = event
            .item
            .as_ref()
            .map(|item| format!("{}/{}", item.owner, item.repo));
        // The exact item scope, when the rule names one.
        if let Some(want) = &self.item {
            if item_text.as_deref() != Some(want.as_str()) {
                return false;
            }
        }
        // The repo scope, when the rule names one.
        if let Some(want) = &self.repo {
            if repo_text.as_deref() != Some(want.as_str()) {
                return false;
            }
        }
        // The PR scope filter's own repo, when the filter set one (it
        // rides the rule's repo scope at validation, but it decides its
        // own match, so a hand-edited rule cannot descope a fire).
        if self.event.is_pull_request() {
            if let Some(want) = &self.pr_filter.repo {
                if repo_text.as_deref() != Some(want.as_str()) {
                    return false;
                }
            }
        }
        // The label scope only means something on labeled events.
        if self.event == EventKind::IssueLabeled {
            if let Some(want) = &self.label {
                if event.label.as_deref() != Some(want.as_str()) {
                    return false;
                }
            }
        }
        true
    }
}

/// The rules that fire on an event, in rule-document order (issue #131).
/// An event without an item fires nothing (stage movements and handoffs
/// are per item).
pub fn matching_rules(event: &TriggerEvent, rules: &[TriggerRule]) -> Vec<TriggerRule> {
    if event.item.is_none() {
        return Vec::new();
    }
    rules
        .iter()
        .filter(|rule| rule.matches(event))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------- handoffs

/// The current merge handoff of one work item (issue #131): the PR the
/// latest observed merge handed the item to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffPointer {
    /// The work item, canonical `owner/repo#issue`.
    pub item: String,
    /// The pull request the merge handed the item to.
    pub pr: i64,
    /// The merge's timestamp (the span's).
    pub ts: String,
}

/// The merge handoff state of the fleet (issue #131): one current
/// pointer per work item. Every merge event replaces the pointer whole —
/// the pure fold's `BTreeMap` insert is the atomic replacement, and the
/// store mirrors it with one file rename — so the most recent handoff is
/// always the only active one, and an earlier merge's stale pointer can
/// never interfere with a later PR's lifecycle event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeHandoffTracker {
    handoffs: BTreeMap<String, HandoffPointer>,
}

impl MergeHandoffTracker {
    /// Record one merge: the item's current-handoff pointer becomes this
    /// pull request (a replacement, not an append — a second merge
    /// overwrites the first in place).
    pub fn record_merge(&mut self, item: &ItemRef, pr: i64, ts: &str) -> HandoffPointer {
        let pointer = HandoffPointer {
            item: item.to_string(),
            pr,
            ts: ts.to_string(),
        };
        self.handoffs.insert(item.to_string(), pointer.clone());
        pointer
    }

    /// The item's current handoff pointer, if a merge was tracked.
    pub fn current(&self, item: &ItemRef) -> Option<&HandoffPointer> {
        self.handoffs.get(&item.to_string())
    }

    /// Whether a PR closure event on `item` may proceed with the
    /// automation action (issue #131): `true` when no handoff is
    /// tracked for the item (nothing to go stale), `true` when the
    /// closing PR is the current handoff's PR, and `false` only when an
    /// older handoff is still the pointer — the stale handoff must not
    /// block the current PR's closure, but it also must not run the
    /// closure action in the stale PR's name.
    pub fn closure_allowed(&self, item: &ItemRef, pr: i64) -> bool {
        match self.current(item) {
            None => true,
            Some(pointer) => pointer.pr == pr,
        }
    }

    /// Every tracked pointer, in item order (the fold's own reading of
    /// the state; the store mirrors it file by file).
    pub fn pointer_map(&self) -> &BTreeMap<String, HandoffPointer> {
        &self.handoffs
    }
}

// --------------------------------------------------------- stage movement

/// One movement of a work item through the pipeline (issue #131's stage
/// movement model): what moved, from where, to where — with the rule
/// that asked for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageMovement {
    /// The work item, canonical `owner/repo#issue`.
    pub item: String,
    /// The stage the item was on, when the store knew one (`None` when
    /// the fold answered before the store put a stage on the item).
    pub from: Option<Stage>,
    /// The stage the rule's target moved the item to.
    pub to: Stage,
    /// The rule that fired.
    pub rule_id: String,
    /// The event's timestamp.
    pub ts: String,
}

/// A dispatch record of the trigger engine (issue #131): one rule's
/// outcome on one event, appended to the dispatch tables. A `Skipped`
/// dispatch records an event a rule matched but the engine held back —
/// the stale-handoff gate — so the audit trail shows both the firing and
/// the skip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerDispatch {
    /// Dispatch identity ([`crate::span::span_id`]-derived), stable
    /// across re-reads, so idempotency holds exactly like ingest's.
    pub id: String,
    /// The rule that fired (or was skipped).
    pub rule_id: String,
    /// The event that fired it.
    pub event: EventKind,
    /// The work item, canonical.
    pub item: String,
    /// The pull request, for PR events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<i64>,
    /// The stage the rule moved the item to, when the action moves one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_stage: Option<Stage>,
    /// How the event ended for this rule.
    pub status: DispatchStatus,
    /// The event's timestamp.
    pub ts: String,
}

/// The outcome of one matched rule on one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DispatchStatus {
    /// The action ran.
    #[serde(rename = "fired")]
    Fired,
    /// The stale-handoff gate held the action: the event's PR is not the
    /// item's current handoff. Nothing moved; the dispatch records why.
    #[serde(rename = "skipped_stale_handoff")]
    SkippedStaleHandoff,
}

impl DispatchStatus {
    /// The status's canonical name.
    pub fn as_str(self) -> &'static str {
        match self {
            DispatchStatus::Fired => "fired",
            DispatchStatus::SkippedStaleHandoff => "skipped_stale_handoff",
        }
    }
}

/// The stable dispatch identity of a rule on an event (issue #131), so
/// the same span dispatches the same rule once: re-fires dedupe to the
/// same id, exactly like the span store's idempotent append. The event's
/// span id anchors it when known; the timestamp is the fallback.
pub fn dispatch_id(rule_id: &str, event: &TriggerEvent) -> String {
    crate::span::span_id(
        "spiral-triggers",
        &format!(
            "|{}|{}|{}",
            event.span_id.as_deref().unwrap_or(&event.ts),
            rule_id,
            event.kind.as_str(),
        ),
    )
}

/// The pure fold of one event against the rules and the current handoff
/// tracking (issue #131): a closure event only fires when its PR is the
/// item's current handoff (or no handoff is tracked); the dispatches to
/// record and the stage movements to perform come back in rule order.
///
/// The merge bookkeeping is not part of the answer: a `pr_merged` event
/// replaces the item's handoff pointer before its rules are decided (the
/// store's pass records it first), which is why a merge event cannot
/// itself be stale-gated.
pub fn evaluate_event(
    event: &TriggerEvent,
    rules: &[TriggerRule],
    handoffs: &MergeHandoffTracker,
) -> (Vec<TriggerDispatch>, Vec<StageMovement>) {
    let mut dispatches = Vec::new();
    let mut movements = Vec::new();
    for rule in matching_rules(event, rules) {
        let mut status = DispatchStatus::Fired;
        if event.kind == EventKind::PrClosed {
            let allowed = event
                .item
                .as_ref()
                .is_some_and(|item| handoffs.closure_allowed(item, event.pr.unwrap_or(-1)));
            if !allowed {
                status = DispatchStatus::SkippedStaleHandoff;
            }
        }
        if status == DispatchStatus::Fired {
            if let (TriggerAction::MoveStage, Some(item), Some(to)) =
                (rule.action, event.item.as_ref(), rule.target_stage)
            {
                movements.push(StageMovement {
                    item: item.to_string(),
                    from: None, // the store fills the current stage on apply
                    to,
                    rule_id: rule.id.clone(),
                    ts: event.ts.clone(),
                });
            }
        }
        dispatches.push(TriggerDispatch {
            id: dispatch_id(&rule.id, event),
            rule_id: rule.id.clone(),
            event: event.kind,
            item: event
                .item
                .as_ref()
                .map(|i| i.to_string())
                .unwrap_or_default(),
            pr: event.pr,
            to_stage: rule.target_stage,
            status,
            ts: event.ts.clone(),
        });
    }
    (dispatches, movements)
}

// ------------------------------------------------------------------ fold

/// The answer of [`fold_events`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HandoffFold {
    /// The merge pointers the fold set (in arrival order).
    pub merge_pointers: Vec<HandoffPointer>,
    /// Every dispatch the fold decided (fired and skipped), in arrival
    /// and rule order.
    pub dispatches: Vec<TriggerDispatch>,
    /// The stage movements to perform, with `from` filled from the
    /// caller's current-stage map; a movement whose `from` already
    /// equals its `to` is dropped (nothing to move).
    pub movements: Vec<StageMovement>,
}

/// A pure fold over several events, in arrival order (issue #131): the
/// handoff tracker advances on `pr_merged`, every event's rules decide
/// against the tracker as it stands at that arrival, and the answer
/// gathers the merge pointers that were set, the dispatches and the
/// stage movements. The caller's `current_stages` map (item → stage)
/// fills each movement's `from` and removes no-op moves.
pub fn fold_events<I: IntoIterator<Item = TriggerEvent>>(
    events: I,
    rules: &[TriggerRule],
    tracker: &mut MergeHandoffTracker,
    current_stages: &BTreeMap<String, Stage>,
) -> HandoffFold {
    let mut fold = HandoffFold::default();
    for event in events {
        if let (Some(item), EventKind::PrMerged) = (&event.item, event.kind) {
            let pointer = tracker.record_merge(item, event.pr.unwrap_or(-1), &event.ts);
            fold.merge_pointers.push(pointer);
        }
        if event.item.is_some() {
            let (dispatches, mut movements) = evaluate_event(&event, rules, tracker);
            for movement in &mut movements {
                movement.from = current_stages.get(&movement.item).copied();
            }
            movements.retain(|m| m.from != Some(m.to));
            fold.dispatches.extend(dispatches);
            fold.movements.extend(movements);
        }
    }
    fold
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::span_id;
    use std::str::FromStr;

    /// A rule that fires: `pr_merged`, repo-scoped, moves the stage.
    fn merge_rule(id: &str, repo: &str, stage: Stage) -> TriggerRule {
        TriggerRule::validated(
            id,
            EventKind::PrMerged,
            Some(repo.to_string()),
            None,
            None,
            Some(stage),
            TriggerAction::MoveStage,
            true,
        )
        .unwrap()
    }

    fn rule_with(id: &str, rule: &TriggerRule, enabled: bool) -> TriggerRule {
        let mut copy = rule.clone();
        copy.id = id.to_string();
        copy.enabled = enabled;
        copy
    }

    fn event(
        kind: EventKind,
        item: &str,
        pr: Option<i64>,
        label: Option<&str>,
        ts: &str,
    ) -> TriggerEvent {
        TriggerEvent {
            kind,
            item: Some(ItemRef::from_str(item).unwrap()),
            pr,
            label: label.map(str::to_string),
            ts: ts.to_string(),
            span_id: Some(span_id("test", item)),
        }
    }

    /// The issue's regression 6, in the pure fold: two sequential merges
    /// on one work item — the second handoff replaces the first, the
    /// stale pointer does not block the second PR's closure, and the
    /// stale closure is the one that gets held.
    #[test]
    fn a_second_merge_replaces_the_first_and_the_stale_pointer_gates_the_stale_pr() {
        let mut tracker = MergeHandoffTracker::default();
        let item = ItemRef::parse("masoudghanbarii/spiral#131").unwrap();

        // The first merge hands the item to PR 9001.
        let first = tracker.record_merge(&item, 9001, "2026-12-13T10:00:00Z");
        assert_eq!(first.pr, 9001);
        assert_eq!(tracker.current(&item), Some(&first));

        // The second merge replaces the pointer whole.
        let second = tracker.record_merge(&item, 9002, "2026-12-13T11:00:00Z");
        assert_eq!(tracker.pointer_map().len(), 1, "one item, one pointer");
        assert_eq!(tracker.current(&item), Some(&second));
        assert_eq!(second.pr, 9002, "the current handoff is now PR 9002");

        // The second PR's closure proceeds — the stale pointer from the
        // first merge does not block the second PR.
        assert!(tracker.closure_allowed(&item, 9002));
        // The first PR's closure is the stale one: the gate holds it.
        assert!(!tracker.closure_allowed(&item, 9001));
        // No handoff at all: nothing to go stale, closure proceeds.
        let other = ItemRef::parse("masoudghanbarii/spiral#9").unwrap();
        assert!(tracker.closure_allowed(&other, 9002));
    }

    /// Creating (validating) a rule configures the PR scope filter
    /// automatically — the editor never enables it by hand (issue #131,
    /// regression 7 in the pure half).
    #[test]
    fn a_validated_pull_request_rule_ships_with_its_pr_filter_enabled() {
        let rule = merge_rule("post-merge", "masoudghanbarii/spiral", Stage::Release);
        assert!(
            rule.pr_filter.enabled,
            "the PR scope filter is enabled without any manual step"
        );
        assert_eq!(
            rule.pr_filter.repo.as_deref(),
            Some("masoudghanbarii/spiral"),
            "the filter scopes to the rule's own repo"
        );

        // A repo-less scope still gets its filter, with no filter repo.
        let any_repo = TriggerRule::validated(
            "any-repo",
            EventKind::PrClosed,
            None,
            None,
            None,
            None,
            TriggerAction::RecordOnly,
            true,
        )
        .unwrap();
        assert!(any_repo.pr_filter.enabled);
        assert_eq!(any_repo.pr_filter.repo, None);
        // Non-PR events carry an inert filter.
        let labeled = TriggerRule::validated(
            "on-label",
            EventKind::IssueLabeled,
            None,
            None,
            Some("P2-normal".into()),
            None,
            TriggerAction::RecordOnly,
            true,
        )
        .unwrap();
        assert!(!labeled.pr_filter.enabled);
        assert_eq!(labeled.pr_filter, PrScopeFilter::default());

        // Round-trip through JSON: the filter persists as configured.
        let line = serde_json::to_string(&rule).unwrap();
        let back: TriggerRule = serde_json::from_str(&line).unwrap();
        assert_eq!(back, rule);
    }

    /// Matching rules: kind, enabled, item scope, repo scope, label
    /// scope and the PR filter decide; an event without an item fires
    /// nothing.
    #[test]
    fn matching_rules_filter_on_event_scope_and_the_pr_filter() {
        let repo_rule = merge_rule("r1", "masoudghanbarii/spiral", Stage::Release);
        let item_rule = TriggerRule::validated(
            "r2",
            EventKind::PrMerged,
            None,
            Some("masoudghanbarii/spiral#131".into()),
            None,
            Some(Stage::Release),
            TriggerAction::MoveStage,
            true,
        )
        .unwrap();
        let disabled = rule_with("r3", &repo_rule, false);
        let other_repo = merge_rule("r4", "other/repo", Stage::Release);
        let rules = vec![repo_rule.clone(), item_rule, disabled, other_repo];

        let hit = event(
            EventKind::PrMerged,
            "masoudghanbarii/spiral#131",
            Some(3),
            None,
            "2026-12-13T10:00:00Z",
        );
        assert_eq!(
            matching_rules(&hit, &rules)
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["r1", "r2"],
            "both scoped rules fire; the disabled and foreign-repo rules do not"
        );

        // A hand-built rule with the PR filter disabled never fires:
        // the engine's own contract on the filter.
        let mut unfiltered = repo_rule;
        unfiltered.pr_filter.enabled = false;
        assert!(
            matching_rules(&hit, &[unfiltered]).is_empty(),
            "no PR event fires without the filter"
        );

        // An event without an item is never a firable event.
        let none_item = TriggerEvent {
            item: None,
            ..event(
                EventKind::PrMerged,
                "masoudghanbarii/spiral#1",
                Some(1),
                None,
                "x",
            )
        };
        assert!(matching_rules(&none_item, &rules).is_empty());

        // The label scope decides on labeled events.
        let gold = TriggerRule::validated(
            "gold",
            EventKind::IssueLabeled,
            None,
            None,
            Some("gold".into()),
            None,
            TriggerAction::RecordOnly,
            true,
        )
        .unwrap();
        let gold_event = event(
            EventKind::IssueLabeled,
            "masoudghanbarii/spiral#1",
            None,
            Some("gold"),
            "x",
        );
        assert_eq!(
            matching_rules(&gold_event, std::slice::from_ref(&gold))[0].id,
            "gold"
        );
        let other_label = event(
            EventKind::IssueLabeled,
            "masoudghanbarii/spiral#1",
            None,
            Some("P2-normal"),
            "x",
        );
        assert!(matching_rules(&other_label, &[gold]).is_empty());
        // A label rule without its own label scope fires on any label.
        let any_label = TriggerRule::validated(
            "any-label",
            EventKind::IssueLabeled,
            None,
            None,
            None,
            None,
            TriggerAction::RecordOnly,
            true,
        )
        .unwrap();
        assert_eq!(
            matching_rules(&other_label, &[any_label])[0].id,
            "any-label"
        );
    }

    /// The full fold (issue #131, regression 6 end to end): merges
    /// advance the handoff and fire; the stale closure is dispatched
    /// with the skip status and moves nothing; the fresh closure fires
    /// and carries the movement with its from-stage.
    #[test]
    fn the_fold_records_merges_then_gates_closures_through_the_current_handoff() {
        let item_ref = ItemRef::parse("masoudghanbarii/spiral#7").unwrap();
        let rules = vec![
            merge_rule("on-merge", "masoudghanbarii/spiral", Stage::Release),
            TriggerRule::validated(
                "on-closed",
                EventKind::PrClosed,
                Some("masoudghanbarii/spiral".into()),
                None,
                None,
                Some(Stage::Improve),
                TriggerAction::MoveStage,
                true,
            )
            .unwrap(),
        ];
        let mut tracker = MergeHandoffTracker::default();
        let stages = BTreeMap::new();

        // The first merge: the pointer moves to PR 1 and its rules fire.
        let merge1 = event(
            EventKind::PrMerged,
            "masoudghanbarii/spiral#7",
            Some(1),
            None,
            "2026-12-13T10:00:00Z",
        );
        let fold1 = fold_events([merge1], &rules, &mut tracker, &stages);
        assert_eq!(fold1.merge_pointers.len(), 1);
        assert_eq!(fold1.merge_pointers[0].pr, 1);
        assert_eq!(
            tracker.current(&item_ref).map(|p| p.pr),
            Some(1),
            "the fold's tracker holds the pointer"
        );
        assert!(fold1
            .dispatches
            .iter()
            .all(|d| d.event == EventKind::PrMerged && d.status == DispatchStatus::Fired));

        // The second merge replaces the pointer (PR 2) and fires again.
        let merge2 = event(
            EventKind::PrMerged,
            "masoudghanbarii/spiral#7",
            Some(2),
            None,
            "2026-12-13T11:00:00Z",
        );
        let fold2 = fold_events([merge2], &rules, &mut tracker, &stages);
        assert_eq!(tracker.pointer_map().len(), 1, "one item, one pointer");
        assert_eq!(fold2.merge_pointers.len(), 1);
        assert_eq!(fold2.merge_pointers[0].pr, 2);
        assert_eq!(tracker.current(&item_ref).map(|p| p.pr), Some(2));

        // The stale closure (PR 1): the gate skips it; the audit trail
        // carries the skip, no closure action ran, no stage moved.
        let stale = event(
            EventKind::PrClosed,
            "masoudghanbarii/spiral#7",
            Some(1),
            None,
            "2026-12-13T11:30:00Z",
        );
        let fold3 = fold_events([stale], &rules, &mut tracker, &stages);
        assert!(fold3
            .dispatches
            .iter()
            .any(|d| d.status == DispatchStatus::SkippedStaleHandoff));
        assert!(!fold3
            .dispatches
            .iter()
            .any(|d| d.status == DispatchStatus::Fired && d.event == EventKind::PrClosed));
        assert!(fold3.movements.is_empty(), "no stage moved on the skip");

        // The fresh closure (PR 2): fires, moves the stage, and the
        // from-stage rides the caller's map.
        let fresh = event(
            EventKind::PrClosed,
            "masoudghanbarii/spiral#7",
            Some(2),
            None,
            "2026-12-13T12:00:00Z",
        );
        let mut stages = BTreeMap::new();
        stages.insert("masoudghanbarii/spiral#7".to_string(), Stage::Merge);
        let mut tracker = MergeHandoffTracker::default();
        tracker.record_merge(&item_ref, 2, "2026-12-13T11:00:00Z");
        let fold4 = fold_events([fresh], &rules, &mut tracker, &stages);
        assert_eq!(fold4.movements.len(), 1);
        assert_eq!(fold4.movements[0].from, Some(Stage::Merge));
        assert_eq!(fold4.movements[0].to, Stage::Improve);
        assert!(fold4
            .dispatches
            .iter()
            .all(|d| d.status == DispatchStatus::Fired));

        // No handoff tracked: a closure event fires regardless (there
        // is no stale handoff to protect).
        let unknown = event(
            EventKind::PrClosed,
            "masoudghanbarii/spiral#8",
            Some(9),
            None,
            "2026-12-13T12:10:00Z",
        );
        let fold5 = fold_events([unknown], &rules, &mut tracker, &stages);
        assert!(fold5
            .dispatches
            .iter()
            .all(|d| d.status == DispatchStatus::Fired));
    }

    /// Dispatch ids are stable per rule and event — a re-read of the
    /// same span yields the same id (the dedup anchor) — and differ per
    /// rule or span.
    #[test]
    fn dispatch_ids_are_stable_per_rule_and_event() {
        let a = event(
            EventKind::PrMerged,
            "masoudghanbarii/spiral#7",
            Some(1),
            None,
            "2026-12-13T10:00:00Z",
        );
        assert_eq!(dispatch_id("r", &a), dispatch_id("r", &a));
        let mut b = a.clone();
        b.span_id = Some("other-span".into());
        assert_ne!(dispatch_id("r", &a), dispatch_id("r", &b));
        assert_ne!(dispatch_id("r", &a), dispatch_id("s", &a));
        // The fallback anchor: without a span id, the timestamp decides.
        let bare = TriggerEvent {
            span_id: None,
            ..a.clone()
        };
        assert_ne!(dispatch_id("r", &a), dispatch_id("r", &bare));
        assert_eq!(dispatch_id("r", &bare), dispatch_id("r", &bare));
    }

    /// The event vocabulary round-trips, and unknown kinds are refused —
    /// a span whose kind is no trigger event never fires a rule.
    #[test]
    fn the_event_vocabulary_round_trips_and_unknown_kinds_are_refused() {
        for kind in EventKind::ALL {
            assert_eq!(EventKind::parse(kind.as_str()), Some(kind));
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
            assert_eq!(serde_json::from_str::<EventKind>(&json).unwrap(), kind);
        }
        assert_eq!(EventKind::parse("notify_only"), None);
        assert_eq!(EventKind::parse(""), None);
        assert!(serde_json::from_str::<EventKind>("\"wat\"").is_err());
        // The pull-request family is exactly the handoff-gated one.
        assert_eq!(
            EventKind::ALL
                .iter()
                .copied()
                .filter(|k| k.is_pull_request())
                .count(),
            3
        );
    }

    /// A span folds to its event only when its kind is in the
    /// vocabulary; the pr and label attrs route from the span's attrs.
    #[test]
    fn an_event_folds_from_a_span_with_its_attrs() {
        let mut attrs = serde_json::Map::new();
        attrs.insert("pr".into(), serde_json::json!(41));
        attrs.insert("label".into(), serde_json::json!("gold"));
        let span = crate::span::Span::new(
            span_id("github", "pr_merged:spiral:41"),
            "2026-12-13T10:00:00Z".into(),
            Some(ItemRef::from_str("masoudghanbarii/spiral#7").unwrap()),
            None,
            Stage::Merge,
            "pr_merged",
            "github",
            "test",
            attrs,
        );
        let event = TriggerEvent::from_span(&span).unwrap();
        assert_eq!(event.kind, EventKind::PrMerged);
        assert_eq!(event.pr, Some(41));
        assert_eq!(
            event.item.as_ref().unwrap().to_string(),
            "masoudghanbarii/spiral#7"
        );
        // A kind out of the vocabulary is no event at all.
        let daemon = crate::span::Span::new(
            span_id("daemon", "smee_stream_open"),
            "2026-12-13T10:00:00Z".into(),
            None,
            None,
            Stage::Intake,
            "smee_stream_open",
            "daemon",
            "test",
            serde_json::Map::new(),
        );
        assert_eq!(TriggerEvent::from_span(&daemon), None);
    }

    /// Rule validation: the id's slug alphabet and length, the repo and
    /// item formats, and the action/stage pairing.
    #[test]
    fn rule_validation_refuses_bad_ids_scopes_and_actions() {
        let make = |id: &str,
                    repo: Option<String>,
                    item: Option<String>,
                    stage: Option<Stage>,
                    action: TriggerAction| {
            TriggerRule::validated(
                id,
                EventKind::PrMerged,
                repo,
                item,
                None,
                stage,
                action,
                true,
            )
        };
        assert!(
            make("", None, None, None, TriggerAction::RecordOnly).is_err(),
            "empty id"
        );
        assert!(
            make("A B", None, None, None, TriggerAction::RecordOnly).is_err(),
            "uppercase and space are not slug alphabet"
        );
        assert!(
            make(&"x".repeat(65), None, None, None, TriggerAction::RecordOnly).is_err(),
            "over sixty-four characters"
        );
        assert!(
            make(
                "ok",
                Some("no-slash".into()),
                None,
                None,
                TriggerAction::RecordOnly
            )
            .is_err(),
            "repo scope needs owner/name"
        );
        assert!(
            make(
                "ok",
                Some("a//b".into()),
                None,
                None,
                TriggerAction::RecordOnly
            )
            .is_err(),
            "exactly one slash"
        );
        assert!(
            make(
                "ok",
                None,
                Some("a/b".into()),
                None,
                TriggerAction::RecordOnly
            )
            .is_err(),
            "item scope needs the issue number"
        );
        assert!(
            make("ok", None, None, None, TriggerAction::MoveStage).is_err(),
            "move_stage without a target stage"
        );
        assert!(
            make(
                "ok",
                None,
                None,
                Some(Stage::Run),
                TriggerAction::RecordOnly
            )
            .is_err(),
            "record_only with a target stage"
        );
        // The well-formed shapes validate, disabled included.
        assert!(make("ok", None, None, None, TriggerAction::RecordOnly).is_ok());
        assert!(make(
            "ok",
            None,
            None,
            Some(Stage::Verify),
            TriggerAction::MoveStage
        )
        .is_ok());
        assert!(TriggerRule::validated(
            "off",
            EventKind::IssueClosed,
            None,
            None,
            None,
            None,
            TriggerAction::RecordOnly,
            false
        )
        .is_ok());
    }
}
