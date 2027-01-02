//! spiral_core::context - automatic context propagation for agent steps
//! (issue #136). Every agent invocation a run dispatches receives the
//! work item's context without any wiring: the run pipeline assembles a
//! [`ContextEnvelope`] - identity, the folded state, acceptance
//! criteria, the diff reference, CI results, the prior span history and
//! the relevant configuration - serialises it as a structured payload
//! for the agent invocation, and records a [`CONTEXT_ASSEMBLED_KIND`]
//! span for observability.
//!
//! A caller may override the default with an expression
//! ([`ContextOverrideSpec`]): a template over the default envelope's
//! fields in the prompt templates' `{{placeholder}}` language. It is
//! either added onto the default (`augment`) or substituted for the
//! default's derived context (`replace`). An override that renders to
//! nothing falls back to the full default envelope - the caller never
//! silently loses context - and the dispatch records a
//! [`CONTEXT_WARNING_KIND`] span with [`EMPTY_OVERRIDE_REASON`].
//!
//! Pure: assembly is data in, data out - no I/O, no clock. The same
//! trace state assembles the same envelope twice (spans are sorted by
//! timestamp then id before the history is cut), so retries produce
//! consistent context. The envelope carries no timestamp of its own;
//! when the runner assembled it is the spans' business, never the
//! payload's.

use crate::runner::{fit, BuilderJob};
use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::{ItemState, ItemView};
use crate::verify::parse_criteria;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// The context payload's schema version.
pub const CONTEXT_SCHEMA: u64 = 1;

/// The kind of the span that records what context was assembled and
/// injected at an agent dispatch point (issue #136). Unknown to the
/// fold: it changes no state.
pub const CONTEXT_ASSEMBLED_KIND: &str = "context_assembled";

/// The kind of the warning span the dispatch records when an override
/// evaluated to nothing and the default envelope rode instead (issue
/// #136). Unknown to the fold: it changes no state.
pub const CONTEXT_WARNING_KIND: &str = "context_warning";

/// The reason a fallback warning names: the override expression
/// rendered to nothing and the default envelope won (issue #136).
pub const EMPTY_OVERRIDE_REASON: &str = "empty_override";

/// How many span entries the envelope's history carries at most,
/// oldest first (issue #136): the recent-trail note, not the whole
/// item's life story. The fold's `runs` and the verdicts carry the
/// totals.
pub const SPAN_HISTORY_MAX: usize = 20;

// ------------------------------------------------------------- payload

/// The relevant configuration the envelope carries (issue #136): the
/// budgets, the model chain, the frozen paths and the capability modes
/// the factory declares. Serialized as-is so an agent reads it, not
/// reconstructs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextConfig {
    /// The builder prompt's character budget - the same value the
    /// prompt fit was cut to.
    pub prompt_budget_chars: usize,
    /// The whole run's soft budget: each attempt's enforced limit,
    /// in seconds.
    pub run_timeout_seconds: u64,
    /// The model chain the run walks (raw entries; `""` is the
    /// builder's default model).
    pub model_chain: Vec<String>,
    /// The factory version stamped on the run's spans.
    pub factory_version: String,
    /// The factory's frozen paths (ADR-0001 D11) - the paths the
    /// agents must not edit.
    pub frozen_paths: Vec<String>,
    /// The capability modes, capability → `off`/`shadow`/`on`
    /// (ADR-0001 D10), as the factory declares them.
    pub capability_modes: BTreeMap<String, String>,
    /// The `[runbook.scheduled]` recipe's constraints (issue #231) -
    /// the schedule, its breakers and the two distinct authorities -
    /// injected into every run's config. `None` when the factory has
    /// no `[runbook.scheduled]`: the envelope carries nothing new and
    /// agents read exactly the context they read before #231.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runbook_scheduled: Option<crate::runbook::ScheduledRunbookNote>,
}

/// One acceptance criterion as the body carries it (issue #136): the
/// item text and whether its checkbox was ticked, in body order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CriterionNote {
    /// The criterion's text (continuations joined, as
    /// [`crate::verify::parse_criteria`] produces).
    pub text: String,
    /// Whether the body's checkbox was ticked.
    pub checked: bool,
}

/// The selected skill's note (issue #153): what the router routed the
/// item to, carried into the agent's context. Injected only when the
/// decision was a real selection - a halt or a no-match injects
/// nothing (see [`crate::skills::inject`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillNote {
    /// The skill's name.
    pub name: String,
    /// The skill's version active at the selection.
    pub version: u64,
    /// What the skill is for.
    pub description: String,
    /// The matched selection condition's index, file order.
    pub condition: usize,
    /// The stop rules, named as their reasons - the agent watches
    /// these during the run and halts when one fires.
    pub stop_rules: Vec<String>,
}

/// One principle of the registry (issue #153): the declarative
/// statement the agent receives as context, never a procedure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipleNote {
    /// The principle's unique id.
    pub id: String,
    /// The principle's version.
    pub version: u64,
    /// The statement.
    pub statement: String,
}

/// One prior-span entry of the history (issue #136): the trail's
/// recent record for the item, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanNote {
    /// The span's timestamp, as recorded.
    pub ts: String,
    /// The span kind.
    pub kind: String,
    /// The span's stage, lowercase (`build`, `verify`, …).
    pub stage: String,
    /// The run the span belongs to, when it names one.
    pub run: Option<u64>,
}

/// One CI result attached to the item (issue #136), from a
/// `ci_completed` span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiNote {
    /// The span's timestamp, as recorded.
    pub ts: String,
    /// The CI status (the span's `attrs.status`), when recorded.
    pub status: Option<String>,
    /// The head SHA the CI recorded.
    pub sha: Option<String>,
    /// The run the span belongs to, when it names one.
    pub run: Option<u64>,
}

/// The diff reference the envelope carries (issue #136): what a prior
/// stage produced, as the fold sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffNote {
    /// The pull request the fold's newest `pr_opened` named.
    pub pr: Option<u64>,
    /// The head SHA the fold read off a `pr_opened` or
    /// `ci_completed` span.
    pub head_sha: Option<String>,
}

/// The context envelope (issue #136): the work-item state one agent
/// invocation receives automatically. Every field is derived from the
/// queued material, the trace state and the run's configuration -
/// never invented. Serialized and passed to the agent invocation as a
/// structured payload, not interpolated into a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextEnvelope {
    /// The payload's schema version.
    pub schema: u64,
    /// The work item, `owner/repo#issue`.
    pub item: String,
    /// The repo full name.
    pub repo: String,
    /// The issue number.
    pub issue: u64,
    /// The issue title.
    pub title: String,
    /// The issue body, as the queued material carried it.
    pub body: String,
    /// The event type that queued the run.
    pub event: String,
    /// The subscribed action.
    pub action: String,
    /// The event author's login.
    pub author: String,
    /// The issue's label names, as the queued event carried them.
    pub labels: Vec<String>,
    /// The external issue URL, when the queued event carried one.
    pub issue_url: Option<String>,
    /// The folded lifecycle state (`building`, `merged`, …), or none
    /// before the first state-setting span.
    pub state: Option<String>,
    /// The fold's distinct run numbers, first-appearance order.
    pub runs: Vec<u64>,
    /// The acceptance criteria, in body order.
    pub criteria: Vec<CriterionNote>,
    /// The diff reference a prior stage produced.
    pub diff: DiffNote,
    /// The CI results attached to the item, oldest first.
    pub ci: Vec<CiNote>,
    /// The structured recovery instructions (issue #169): the newest
    /// `agent_startup_failed` span's `attrs.recovery`, carried to the
    /// next attempt - an agent whose last invocation never started
    /// reads what to fix (the required dirs, the suggested env
    /// fixes) before it runs. Absent while the item never saw a
    /// startup failure, never an empty string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<String>,
    /// The recent span history for the item (at most
    /// [`SPAN_HISTORY_MAX`]), oldest first.
    pub span_history: Vec<SpanNote>,
    /// Redacted summary of tool invocations in that same recent window
    /// (issue #3341): only allowlisted tool names or `"unknown"`,
    /// argument-free titles and trace-store item IDs survive. Sanitized at
    /// assembly time before the envelope reaches a provider agent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trace_summary: Vec<crate::trace_redaction::RedactedSummaryEntry>,
    /// The relevant configuration.
    pub config: ContextConfig,
    /// The caller's context, when a valid override added or replaced
    /// content (issue #136).
    pub caller_context: Option<String>,
    /// The applied override's mode (`augment`/`replace`), when one
    /// rode; none when the default envelope passed untouched or the
    /// override fell back.
    pub override_mode: Option<String>,
    /// The selected skill (issue #153), when the router routed the item
    /// to one and no stop rule fired; absent otherwise. `assemble`
    /// never sets it - the runner injects the routing's outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<SkillNote>,
    /// The principle registry (issue #153), injected as context
    /// whenever the startup loaded principles; empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub principles: Vec<PrincipleNote>,
}

impl ContextEnvelope {
    /// The envelope's JSON, as the runner writes it for the agent's
    /// `SPIRAL_AGENT_CONTEXT_FILE`. A serialization failure yields the
    /// empty string (the caller must not then deliver a file).
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

// ------------------------------------------------------------ overrides

/// What a caller's override does to the default envelope (issue #136).
/// `augment` adds the rendered content to the default envelope
/// untouched; `replace` substitutes the rendered content for the
/// default's derived context (the identity block - schema, item,
/// repo, issue, title, body, event, action, author, labels, URL,
/// state - and the pipeline configuration always stay, so the
/// replacement can never leave the agent unable to name its work).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextOverrideMode {
    /// Add the rendered content; the default envelope stays.
    Augment,
    /// Substitute the rendered content for the default's derived
    /// context; the identity block and configuration stay.
    Replace,
}

impl ContextOverrideMode {
    /// The lowercase spelling the configuration and spans name.
    pub fn as_str(self) -> &'static str {
        match self {
            ContextOverrideMode::Augment => "augment",
            ContextOverrideMode::Replace => "replace",
        }
    }

    /// Parse a configuration spelling; `None` is not one of the two.
    pub fn parse(mode: &str) -> Option<ContextOverrideMode> {
        match mode.trim() {
            "augment" => Some(ContextOverrideMode::Augment),
            "replace" => Some(ContextOverrideMode::Replace),
            _ => None,
        }
    }
}

impl std::fmt::Display for ContextOverrideMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The caller's override specification (issue #136): the expression in
/// the prompt templates' `{{placeholder}}` language over the default
/// envelope's fields, and what the rendered content does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextOverrideSpec {
    /// What the rendered content does to the default envelope.
    pub mode: ContextOverrideMode,
    /// The expression's template, `{{placeholder}}` over the default
    /// envelope's fields (see [`render_override`]).
    pub expression: String,
}

/// The context-propagation wiring a run carries (issue #136): the
/// factory's frozen paths and capability modes the envelope's config
/// names, and the optional caller override. The default is the full
/// default envelope with no override - zero configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextPropagationConfig {
    /// The optional caller override; none is the default envelope.
    pub override_spec: Option<ContextOverrideSpec>,
    /// The frozen paths the envelope's config carries.
    pub frozen_paths: Vec<String>,
    /// The capability modes the envelope's config carries.
    pub capability_modes: BTreeMap<String, String>,
    /// The `[runbook.scheduled]` recipe's constraints the envelope's
    /// config carries (issue #231); `None` - no injection - when the
    /// factory has no scheduled recipe.
    pub runbook_scheduled: Option<crate::runbook::ScheduledRunbookNote>,
}

/// The default envelope's fields an override expression may name:
/// `{{item}}`, `{{repo}}`, `{{issue}}`, `{{title}}`, `{{body}}`,
/// `{{state}}`, `{{author}}`, `{{event}}`, `{{action}}`,
/// `{{labels}}`, `{{criteria}}`, `{{runs}}`, `{{pr}}`,
/// `{{head_sha}}`, `{{factory}}`, `{{frozen_paths}}` and
/// `{{capability_modes}}`. A placeholder for an unset detail turns
/// over empty; an unknown placeholder stays verbatim - the prompt
/// templates' way.
pub fn render_override(expression: &str, default: &ContextEnvelope, max_chars: usize) -> String {
    let list = |values: &[String]| {
        if values.is_empty() {
            String::new()
        } else {
            values.join(", ")
        }
    };
    let modes = default
        .config
        .capability_modes
        .iter()
        .map(|(capability, mode)| format!("{capability}={mode}"))
        .collect::<Vec<_>>()
        .join("|");
    let criteria = default
        .criteria
        .iter()
        .map(|note| note.text.as_str())
        .collect::<Vec<_>>()
        .join("; ");
    let runs = default
        .runs
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let pr = default.diff.pr.map(|pr| pr.to_string()).unwrap_or_default();
    let labels_joined = list(&default.labels);
    // Untrusted issue fields (issue #753) never enter a prompt override raw:
    // title/body/labels ride in nonce-tagged data fields, author is folded
    // to a single sanitised line.
    let nonce = crate::untrusted::nonce_for(&[
        &default.repo,
        &default.issue.to_string(),
        &default.title,
        &default.body,
    ]);
    let title = crate::untrusted::wrap_inline("untrusted_title", &default.title, &nonce);
    let body = crate::untrusted::wrap_block("untrusted_body", &default.body, &nonce);
    let author = crate::untrusted::sanitize_inline(&default.author, &nonce);
    let labels = if labels_joined.is_empty() {
        String::new()
    } else {
        crate::untrusted::wrap_inline("untrusted_labels", &labels_joined, &nonce)
    };
    let filled = expression
        .replace("{{item}}", &default.item)
        .replace("{{repo}}", &default.repo)
        .replace("{{issue}}", &default.issue.to_string())
        .replace("{{title}}", &title)
        .replace("{{body}}", &body)
        .replace("{{state}}", default.state.as_deref().unwrap_or(""))
        .replace("{{author}}", &author)
        .replace("{{event}}", &default.event)
        .replace("{{action}}", &default.action)
        .replace("{{labels}}", &labels)
        .replace("{{criteria}}", &criteria)
        .replace("{{runs}}", &runs)
        .replace("{{pr}}", &pr)
        .replace(
            "{{head_sha}}",
            default.diff.head_sha.as_deref().unwrap_or(""),
        )
        .replace("{{factory}}", &default.config.factory_version)
        .replace("{{frozen_paths}}", &list(&default.config.frozen_paths))
        .replace("{{capability_modes}}", &modes);
    fit(filled, max_chars)
}

/// Apply a caller's override to the default envelope (issue #136).
/// `None` is the empty fallback: the expression rendered to nothing,
/// so the default envelope must ride unchanged and the dispatch warns
/// (the caller never silently gets an empty context where the default
/// would have been non-empty). `Some` is the envelope as it rides -
/// augmented or substituted per the spec's mode.
pub fn apply_override(
    default: &ContextEnvelope,
    spec: &ContextOverrideSpec,
    max_chars: usize,
) -> Option<ContextEnvelope> {
    let rendered = render_override(&spec.expression, default, max_chars);
    if rendered.trim().is_empty() {
        return None;
    }
    let mut envelope = default.clone();
    envelope.caller_context = Some(rendered);
    envelope.override_mode = Some(spec.mode.as_str().to_string());
    if spec.mode == ContextOverrideMode::Replace {
        // The substitution: the derived context is the caller's - the
        // identity block and the configuration stay.
        envelope.runs = Vec::new();
        envelope.criteria = Vec::new();
        envelope.diff = DiffNote {
            pr: None,
            head_sha: None,
        };
        envelope.ci = Vec::new();
        envelope.span_history = Vec::new();
    }
    Some(envelope)
}

// ------------------------------------------------------------- assembly

/// Assemble one work item's context envelope (issue #136). `job` is
/// the queued material; `view` (the fold of `spans`; none before an
/// item's first spans) shapes the state, the run list, the diff
/// reference; `spans` is the item's trail in any order (assembled
/// sorted by timestamp then id, the store's order); `config` is the
/// run's relevant configuration. Deterministic: the same trace state
/// assembles the same envelope twice.
pub fn assemble(
    job: &BuilderJob,
    view: Option<&ItemView>,
    spans: &[Span],
    config: ContextConfig,
) -> ContextEnvelope {
    let item = format!("{}#{}", job.repo, job.number);
    let criteria = parse_criteria(&job.body)
        .into_iter()
        .map(|criterion| CriterionNote {
            text: criterion.text,
            checked: criterion.checked,
        })
        .collect::<Vec<_>>();
    // The trail, the store's order: timestamp then id - the same
    // order the fold reads, whatever order the caller read them in.
    let mut ordered = spans.to_vec();
    ordered.sort_by(|left, right| (left.ts_key(), &left.id).cmp(&(right.ts_key(), &right.id)));
    let span_history = ordered
        .iter()
        .rev()
        .take(SPAN_HISTORY_MAX)
        .rev()
        .map(|span| SpanNote {
            ts: span.ts.clone(),
            kind: span.kind.clone(),
            stage: stage_name(&span.stage),
            run: span.run,
        })
        .collect::<Vec<_>>();
    // The provider-bound tool summary runs through redaction on assembly
    // (issue #3341) over the same recent window, reading `ordered` immutably.
    let trace_summary = crate::trace_redaction::redact_span_summary(
        &ordered[ordered.len().saturating_sub(SPAN_HISTORY_MAX)..],
    );
    let ci = ordered
        .iter()
        .filter(|span| span.kind == "ci_completed")
        .map(|span| CiNote {
            ts: span.ts.clone(),
            status: span
                .attrs
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_string),
            sha: span
                .attrs
                .get("sha")
                .and_then(Value::as_str)
                .map(str::to_string),
            run: span.run,
        })
        .collect::<Vec<_>>();
    // The recovery instructions (issue #169): the newest
    // `agent_startup_failed` span's own words - the ordered trail's
    // last readable `recovery`, empty never carried. A retry assembles
    // this envelope per attempt, so the next invocation of a chain
    // whose earlier attempt never started reads the why and the fix.
    let recovery = ordered
        .iter()
        .filter(|span| span.kind == "agent_startup_failed")
        .filter_map(|span| span.attrs.get("recovery").and_then(Value::as_str))
        .next_back()
        .filter(|recovery| !recovery.is_empty())
        .map(str::to_string);
    ContextEnvelope {
        schema: CONTEXT_SCHEMA,
        item,
        repo: job.repo.clone(),
        issue: job.number,
        title: job.title.clone(),
        body: job.body.clone(),
        event: job.event.clone(),
        action: job.action.clone(),
        author: job.author.clone(),
        labels: job.labels.clone(),
        issue_url: job.issue_url.clone(),
        state: view.and_then(|view| view.state).map(item_state_name),
        runs: view.map(|view| view.runs.clone()).unwrap_or_default(),
        criteria,
        diff: DiffNote {
            pr: view.and_then(|view| view.pr),
            head_sha: view.and_then(|view| view.head_sha.clone()),
        },
        ci,
        recovery,
        span_history,
        trace_summary,
        config,
        caller_context: None,
        override_mode: None,
        skill: None,
        principles: Vec::new(),
    }
}

/// The lowercase spelling of a stage (the spans' serialized shape).
fn stage_name(stage: &Stage) -> String {
    match serde_json::to_value(stage) {
        Ok(Value::String(name)) => name,
        _ => "build".to_string(),
    }
}

/// The snake_case name of a lifecycle state (the spans' serialized
/// shape) - `building`, `merged`, ….
pub fn item_state_name(state: ItemState) -> String {
    match serde_json::to_value(state) {
        Ok(Value::String(name)) => name,
        _ => String::new(),
    }
}

/// The capability modes map from the factory's declaration
/// (issue #136): every capability the factory names, `off` included -
/// the envelope carries what the factory declares, no inference.
pub fn modes_map(modes: &crate::factory::Modes) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert("verify".into(), modes.verify.to_string());
    map.insert("release".into(), modes.release.to_string());
    map.insert("rollback".into(), modes.rollback.to_string());
    map.insert("improve".into(), modes.improve.to_string());
    map.insert("intake".into(), modes.intake.to_string());
    map.insert("delivery".into(), modes.delivery.to_string());
    map.insert("optimize".into(), modes.optimize.to_string());
    map.insert("result_delivery".into(), modes.result_delivery.to_string());
    map.insert("subagent".into(), modes.subagent.to_string());
    map
}

// ---------------------------------------------------------------- spans

/// The fields the envelope can carry, for the
/// [`CONTEXT_ASSEMBLED_KIND`] span's `fields` attribute: the serialized
/// envelope's keys, joined in the map's (sorted) order.
fn envelope_fields(envelope: &ContextEnvelope) -> String {
    match serde_json::to_value(envelope) {
        Ok(Value::Object(fields)) => fields.keys().cloned().collect::<Vec<_>>().join(","),
        _ => String::new(),
    }
}

/// The source label of the context spans - the runner's (ADR-0001 D3),
/// the same label [`crate::runner`] writes with, so an item file's
/// spans agree on their source.
const CONTEXT_SOURCE: &str = crate::runner::RUNNER_SOURCE;

/// `context_assembled` (issue #136): what the dispatch assembled and
/// injected - the schema, the serialized envelope's field names, the
/// override that rode (`none`, or the applied mode), the JSON's byte
/// size and its content hash (the same digest the span ids use). The
/// envelope's JSON itself travels in the payload file, never in the
/// span.
pub fn context_assembled_span(
    item: &ItemRef,
    run: u64,
    attempt: usize,
    envelope: &ContextEnvelope,
    ts: &str,
    factory_version: &str,
) -> Span {
    let json = envelope.to_json();
    let mut attrs = Map::new();
    attrs.insert("schema".into(), json!(CONTEXT_SCHEMA));
    attrs.insert("fields".into(), json!(envelope_fields(envelope)));
    attrs.insert(
        "override".into(),
        json!(envelope.override_mode.as_deref().unwrap_or("none")),
    );
    attrs.insert("bytes".into(), json!(json.len()));
    attrs.insert("sha".into(), json!(span_id(CONTEXT_SOURCE, &json)));
    runner_span(
        format!(
            "context_assembled:{item}:{run}:{attempt}",
            item = item_key(item),
        ),
        ts,
        Some(item.clone()),
        Some(run),
        CONTEXT_ASSEMBLED_KIND,
        attrs,
        factory_version,
    )
}

/// `context_warning` (issue #136): the dispatch's override evaluated
/// to nothing and the default envelope rode instead - the fallback
/// that keeps the agent's context non-empty.
pub fn context_fallback_span(
    item: &ItemRef,
    run: u64,
    attempt: usize,
    mode: ContextOverrideMode,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!(EMPTY_OVERRIDE_REASON));
    attrs.insert("override".into(), json!(mode.as_str()));
    runner_span(
        format!(
            "context_warning:{item}:{run}:{attempt}",
            item = item_key(item),
        ),
        ts,
        Some(item.clone()),
        Some(run),
        CONTEXT_WARNING_KIND,
        attrs,
        factory_version,
    )
}

/// The span constructor behind the context spans, built like
/// [`crate::runner::run_started_span`]: same source, same stage, same
/// attribution shape - the two span writers of an item file agree.
fn runner_span(
    key: String,
    ts: &str,
    item: Option<ItemRef>,
    run: Option<u64>,
    kind: &str,
    attrs: Map<String, Value>,
    factory_version: &str,
) -> Span {
    let mut span = Span::new(
        span_id(CONTEXT_SOURCE, &key),
        ts.to_string(),
        item.clone(),
        run,
        Stage::Build,
        kind,
        CONTEXT_SOURCE,
        factory_version,
        attrs,
    );
    if let Some(item) = span.item.clone() {
        span.origin_ticket = Some(item.to_string());
    }
    span
}

/// The `owner/repo#issue` an item displays as - the span-id key form
/// (the runner's own display).
fn item_key(item: &ItemRef) -> String {
    format!("{item}")
}
