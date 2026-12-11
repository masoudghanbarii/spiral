//! spiral-exec::executor — the acting half of the reactor loop (ADR-0001
//! D5's effects line, issue #26, V2). [`decide`](spiral_core::decide)
//! proposes [`Action`]s; [`execute`] performs one under the capability's
//! mode and writes the attempt to the trace store, so the next pass —
//! after a restart, too — never repeats it:
//!
//!   - mode Off decides nothing: no effect, no span.
//!   - mode Shadow is the D10 rehearsal: the decision is recorded as an
//!     `action_shadow` span, and no effect is performed.
//!   - mode On performs the effect; it lands as `action_done`, or as
//!     `action_failed` (with `attrs.error`) when it did not. A key that
//!     failed three times gets one `action_abandoned` span and is not
//!     tried again.
//!
//! Idempotency (ADR-0001 D5) lives on the action key: any span of kind
//! [`ACTION_DONE`](spiral_core::decide::ACTION_DONE),
//! [`ACTION_SHADOW`](spiral_core::decide::ACTION_SHADOW) or
//! [`ACTION_ABANDONED`](spiral_core::decide::ACTION_ABANDONED) whose
//! `attrs` carry the key) closes it, and the executor re-checks that
//! against the store whatever the caller decided.
//!
//! Every action span is stage `verify`, source `spiral`, carries the
//! factory version, belongs to the action's work item, and has `attrs` of
//! `key`, `capability` and the action's own fields. Its `id` is
//! `span_id("spiral", "<kind>:<key>:<attempt>")`.
//!
//! `spiral-core` stays free of I/O; the store and the GitHub writes are
//! this crate's job (ADR-0001 D2).

use crate::agent::{AgentError, AgentRunner, VERIFIER_TIMEOUT_SECS};
use crate::github::{Check, GhError, GitHub};
use serde_json::{json, Map, Value};
use spiral_core::decide::{
    is_settled_kind, Action, ACTION_ABANDONED, ACTION_DONE, ACTION_FAILED, ACTION_SHADOW,
};
use spiral_core::factory::Mode;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::verify::{
    parse_criteria, parse_verdict, render_verifier_prompt, verdict_span, Overall,
    VERIFIER_PROMPT_MAX_CHARS,
};
use spiral_store::trace::TraceStore;

/// How many `action_failed` spans a key may collect before the executor
/// abandons it (ADR-0001 D8's retry budget, one per action key for now;
/// issue #26).
pub const RETRY_LIMIT: u64 = 3;

/// What one [`execute`] call did. `Skipped` covers the quiet outcomes the
/// caller does not distinguish in the pass report: mode Off, and a key
/// that was already settled or abandoned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing happened: mode Off, or the key is already settled.
    Skipped,
    /// Mode Shadow: the decision is recorded, no effect was performed.
    Shadow,
    /// Mode On: the effect succeeded and `action_done` is written.
    Done,
    /// Mode On: the effect failed; `action_failed` (and, on the third
    /// failure, `action_abandoned`) is written.
    Failed,
}

/// Perform one action under `mode`, or record it, and return the outcome
/// (ADR-0001 D5, issue #26; issue #29 adds the agent). The store holds the
/// key's history: a settled key (`action_done`, `action_shadow` or
/// `action_abandoned` on it) is never executed or shadowed again, a key
/// with [`RETRY_LIMIT`] failures is abandoned once and put away. `now`,
/// passed in as the house rule goes (ADR-0001 D2), is the span timestamp;
/// `factory_version` stamps the span. The verifier's pieces — `agent`,
/// `template` (the factory's `prompts/verifier.md` text) and `models`
/// (the `models.chain`) — are only read for a
/// [`Action::RunVerifier`].
///
/// A span that cannot be appended is logged on stderr and the pass
/// carries on — the outcome reads as if it had been written; the next
/// pass re-checks the (unwritten) key. Such an I/O failure is a store
/// problem, not an action result, and one pass losing a span is the kind
/// of miss the idempotency design assumes.
#[allow(clippy::too_many_arguments)]
pub fn execute(
    action: &Action,
    mode: Mode,
    store: &TraceStore,
    gh: &dyn GitHub,
    agent: &dyn AgentRunner,
    template: &str,
    models: &[String],
    now: &str,
    factory_version: &str,
) -> Outcome {
    let state = key_state(store, action);
    match mode {
        // Off acts on nothing at all (ADR-0001 D10): no effect, no span.
        Mode::Off => Outcome::Skipped,

        // Shadow records the rehearsal decision and performs no effect
        // (ADR-0001 D10). The span is the promotion evidence of D10.
        Mode::Shadow => {
            if state.settled {
                return Outcome::Skipped;
            }
            append(
                store,
                action_span(
                    ACTION_SHADOW,
                    state.attempts() + 1,
                    action,
                    now,
                    factory_version,
                ),
            );
            Outcome::Shadow
        }

        Mode::On => {
            if state.settled || state.failures >= RETRY_LIMIT {
                return Outcome::Skipped;
            }
            let attempt = state.attempts() + 1;
            match perform(
                action,
                gh,
                agent,
                template,
                models,
                store,
                now,
                factory_version,
            ) {
                Ok(()) => {
                    append(
                        store,
                        action_span(ACTION_DONE, attempt, action, now, factory_version),
                    );
                    Outcome::Done
                }
                Err(e) => {
                    // The attempt number is the count before this
                    // failure, plus one; the third failure abandons the
                    // key, and the marker counts the attempt it closes.
                    let failures = state.failures + 1;
                    append(
                        store,
                        action_span_with_error(
                            ACTION_FAILED,
                            attempt,
                            action,
                            &e,
                            now,
                            factory_version,
                        ),
                    );
                    if failures >= RETRY_LIMIT {
                        append(
                            store,
                            action_span(ACTION_ABANDONED, failures, action, now, factory_version),
                        );
                    }
                    Outcome::Failed
                }
            }
        }
    }
}

/// Why one effect could not be performed (issue #29 wraps issue #26's):
/// a GitHub write failed, or the verifier's agent did not answer. Typed
/// so the executor records the `Display` form in `action_failed`'s
/// `attrs.error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectError {
    /// The GitHub call behind the effect failed.
    Gh(GhError),
    /// The verifier's agent run failed.
    Agent(AgentError),
}

impl std::fmt::Display for EffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EffectError::Gh(e) => write!(f, "github: {e}"),
            EffectError::Agent(e) => write!(f, "agent: {e}"),
        }
    }
}

impl std::error::Error for EffectError {}

/// Perform the effect of one action (issue #26's `set_status`; issue #29
/// adds the verifier's run, comment and park). The store, timestamp and
/// factory version ride along for [`Action::RunVerifier`] (it appends its
/// verdict span) and [`Action::Park`] (appending its span is the effect).
#[allow(clippy::too_many_arguments)]
fn perform(
    action: &Action,
    gh: &dyn GitHub,
    agent: &dyn AgentRunner,
    template: &str,
    models: &[String],
    store: &TraceStore,
    now: &str,
    factory_version: &str,
) -> Result<(), EffectError> {
    match action {
        Action::SetStatus {
            repo,
            sha,
            context,
            state,
            description,
            ..
        } => gh
            .set_status(repo, sha, context, state.name(), description)
            .map_err(EffectError::Gh),
        Action::PostComment {
            repo, issue, body, ..
        } => gh.comment(repo, *issue, body).map_err(EffectError::Gh),
        Action::Park { item, sha, note } => {
            append(store, parked_span(item, sha, note, now, factory_version));
            Ok(())
        }
        Action::RunVerifier {
            item,
            repo,
            pr,
            sha,
        } => run_verifier(
            item,
            repo,
            *pr,
            sha,
            gh,
            agent,
            template,
            models,
            store,
            now,
            factory_version,
        ),
        Action::PublishRelease {
            repo,
            tag,
            target_sha,
            notes,
            items,
        } => perform_release(
            repo,
            tag,
            target_sha,
            notes,
            items,
            gh,
            store,
            now,
            factory_version,
        ),
    }
}

/// Publish the release of one target (issue #33, ADR-0001 D7): the
/// `create_release` effect, then one `release_published` span per
/// shipped item, with source `spiral` — the fold flips each item to
/// [`spiral_core::state::ItemState::Released`] when it was `Merged`.
/// The tag is the effect's idempotency: in On mode the key guard has
/// made this a once-per-tag effect already.
#[allow(clippy::too_many_arguments)]
fn perform_release(
    repo: &str,
    tag: &str,
    target_sha: &str,
    notes: &str,
    items: &[spiral_core::span::ItemRef],
    gh: &dyn GitHub,
    store: &TraceStore,
    now: &str,
    factory_version: &str,
) -> Result<(), EffectError> {
    gh.create_release(repo, tag, target_sha, notes)
        .map_err(EffectError::Gh)?;
    for item in items {
        append(
            store,
            release_published_span(item, repo, tag, target_sha, now, factory_version),
        );
    }
    Ok(())
}

/// The item's `release_published` span (issue #33): stage `Release`,
/// source `spiral`, the tag and target commit in `attrs`. Its id is
/// unique per item and tag, so a repeated (guarded) attempt never
/// appends twice.
fn release_published_span(
    item: &spiral_core::span::ItemRef,
    repo: &str,
    tag: &str,
    target_sha: &str,
    now: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), json!(repo));
    attrs.insert("tag".into(), json!(tag));
    attrs.insert("sha".into(), json!(target_sha));
    let key = format!("release_published:{repo}:{tag}:{item}");
    Span::new(
        span_id("spiral", &key),
        now.to_string(),
        Some(item.clone()),
        None,
        Stage::Release,
        "release_published",
        "spiral",
        factory_version,
        attrs,
    )
}

/// The independent verifier's pass over one commit head (issue #29):
/// the issue's criteria, the diff, the CI evidence, the rendered prompt,
/// and the model chain — the first model answers, and on a runner error
/// or an `Error` verdict the next model is tried once. The final verdict
/// lands as a `verdict` span; a usable verdict completes the action, an
/// unusable one fails it (the retry then belongs to the action key: at
/// most [`RETRY_LIMIT`] per SHA before the executor abandons it).
#[allow(clippy::too_many_arguments)]
fn run_verifier(
    item: &ItemRef,
    repo: &str,
    pr: u64,
    sha: &str,
    gh: &dyn GitHub,
    agent: &dyn AgentRunner,
    template: &str,
    models: &[String],
    store: &TraceStore,
    now: &str,
    factory_version: &str,
) -> Result<(), EffectError> {
    // The issue material: title and criteria (issue #29).
    let issue = gh.issue(repo, item.issue).map_err(EffectError::Gh)?;
    let body = issue.body.unwrap_or_default();
    let criteria = parse_criteria(&body);

    // The PR material: the diff and the CI checks of the head SHA.
    let diff = gh.pr_diff(repo, pr).map_err(EffectError::Gh)?;
    let checks = gh.checks(repo, pr).map_err(EffectError::Gh)?;
    let ci = ci_summary(&checks);

    let prompt = render_verifier_prompt(
        template,
        &issue.title,
        &criteria,
        &diff,
        &ci,
        VERIFIER_PROMPT_MAX_CHARS,
    );

    // The model chain, first model first, one fallback after it. The
    // first usable verdict ends the chain: only an `error` verdict, like
    // an outright runner failure, hands over to the next model — and
    // then only its final answer's verdict lands.
    let chain: Vec<&String> = models.iter().take(2).collect();
    for (n, model) in chain.iter().enumerate() {
        let last = n + 1 == chain.len();
        let answer = match agent.complete(&prompt, model, VERIFIER_TIMEOUT_SECS) {
            // A model that failed outright gives the next one its
            // chance; nothing was appended for it.
            Ok(answer) => answer,
            Err(e) => {
                if last {
                    return Err(EffectError::Agent(e));
                }
                continue;
            }
        };
        let verdict = parse_verdict(&answer, &criteria, item, Some(pr), sha, model);
        // An `error` verdict of a model with a next model left counts
        // for nothing — the fallback's own answer says whether this
        // attempt produced a verdict at all.
        if verdict.overall == Overall::Error && !last {
            continue;
        }
        // `attempt` counts the verdicts that came before this one for
        // the SHA (0-based, issue #29) — the reader is me.
        let attempt = store
            .read_item(item)
            .spans
            .iter()
            .filter(|span| {
                spiral_core::verify::verdict_from_span(span).is_some()
                    && span.attrs.get("sha").and_then(Value::as_str) == Some(sha)
            })
            .count() as u64;
        append(
            store,
            verdict_span(&verdict, &criteria, attempt, now, factory_version),
        );
        return match verdict.overall {
            Overall::Error => Err(EffectError::Agent(AgentError::Output(verdict.note))),
            _ => Ok(()),
        };
    }
    if chain.is_empty() {
        return Err(EffectError::Agent(AgentError::Output(
            "models.chain is empty".into(),
        )));
    }
    // Unreachable in practice: the chain's last model always returns.
    Err(EffectError::Agent(AgentError::Output(
        "the model chain produced no answer".into(),
    )))
}

/// The CI evidence for the verifier's `{{ci}}` slot: one line per check,
/// `name: conclusion` for a completed one and `name: status` for one
/// still running (issue #29).
fn ci_summary(checks: &[Check]) -> String {
    checks
        .iter()
        .map(|check| {
            let what = check.conclusion.as_deref().unwrap_or(&check.status);
            format!("{}: {}", check.name, what)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `parked` span (issue #29, ADR-0001 D6.6): kind `parked`, stage
/// `verify`, the parked note and SHA in `attrs`, the item folding back to
/// `Parked`. The id rides on the parking action's key, so a repeat park —
/// a bug the key guard should prevent — deduplicates anyway.
fn parked_span(item: &ItemRef, sha: &str, note: &str, now: &str, factory_version: &str) -> Span {
    let key = format!("park:{item}");
    let mut attrs = Map::new();
    attrs.insert("item".into(), json!(item));
    attrs.insert("sha".into(), json!(sha));
    attrs.insert("note".into(), json!(note));
    Span::new(
        span_id("spiral", &format!("parked:{key}")),
        now.to_string(),
        Some(item.clone()),
        None,
        Stage::Verify,
        "parked",
        "spiral",
        factory_version,
        attrs,
    )
}

/// The store's word about one action key: which failures it has collected
/// and whether a settled kind already closed it.
struct KeyState {
    /// Count of `action_failed` spans on the key.
    failures: u64,
    /// True when `action_done`, `action_shadow` or `action_abandoned`
    /// already sits on the key.
    settled: bool,
}

impl KeyState {
    /// Failed attempts so far; a new span's id counts them plus one.
    fn attempts(&self) -> u64 {
        self.failures
    }
}

/// Read the key's history back from the action's own item trace — action
/// spans belong to their action's work item, which is where the idempotency
/// check (ADR-0001 D5) and the failure count live.
fn key_state(store: &TraceStore, action: &Action) -> KeyState {
    let mut state = KeyState {
        failures: 0,
        settled: false,
    };
    let Some(item) = action_item(action) else {
        return state;
    };
    let key = action.key();
    for span in store.read_item(&item).spans {
        if span.attrs.get("key").and_then(Value::as_str) != Some(key.as_str()) {
            continue;
        }
        if is_settled_kind(&span.kind) {
            state.settled = true;
        } else if span.kind == ACTION_FAILED {
            state.failures += 1;
        }
    }
    state
}

/// The action's work item, `Some` for every action of V2 and V3. A
/// [`Action::PublishRelease`] anchors on its first shipped item — the
/// decision sorts them, so the trace anchor is stable across passes —
/// and every shipped item gets its own `release_published` span.
fn action_item(action: &Action) -> Option<spiral_core::span::ItemRef> {
    match action {
        Action::SetStatus { item, .. }
        | Action::RunVerifier { item, .. }
        | Action::PostComment { item, .. }
        | Action::Park { item, .. } => Some(item.clone()),
        Action::PublishRelease { items, .. } => items.first().cloned(),
    }
}

/// One action span: stage `verify`, source `spiral`, the factory version,
/// the action's work item, and `attrs` of `key`, `capability` and the
/// action's fields (issue #26).
fn action_span(
    kind: &str,
    attempt: u64,
    action: &Action,
    now: &str,
    factory_version: &str,
) -> Span {
    let key = action.key();
    let mut attrs = Map::new();
    attrs.insert("key".into(), json!(key));
    attrs.insert("capability".into(), json!(action.capability().name()));
    match action {
        Action::SetStatus {
            item,
            repo,
            sha,
            context,
            state,
            description,
        } => {
            attrs.insert("item".into(), json!(item));
            attrs.insert("repo".into(), json!(repo));
            attrs.insert("sha".into(), json!(sha));
            attrs.insert("context".into(), json!(context));
            attrs.insert("state".into(), json!(state.name()));
            attrs.insert("description".into(), json!(description));
        }
        Action::RunVerifier {
            item,
            repo,
            pr,
            sha,
            ..
        } => {
            attrs.insert("item".into(), json!(item));
            attrs.insert("repo".into(), json!(repo));
            attrs.insert("pr".into(), json!(pr));
            attrs.insert("sha".into(), json!(sha));
        }
        Action::PostComment {
            item,
            repo,
            issue,
            sha,
            purpose,
            ..
        } => {
            attrs.insert("item".into(), json!(item));
            attrs.insert("repo".into(), json!(repo));
            attrs.insert("issue".into(), json!(issue));
            attrs.insert("sha".into(), json!(sha));
            // The purpose lands in `attrs`; the body itself does not —
            // the comment is rebuilt from the verdict span it reports
            // (issue #29), and the trace stays lean of quoted text.
            attrs.insert("purpose".into(), json!(purpose.name()));
        }
        Action::Park {
            item, sha, note, ..
        } => {
            attrs.insert("item".into(), json!(item));
            attrs.insert("sha".into(), json!(sha));
            attrs.insert("note".into(), json!(note));
        }
        Action::PublishRelease {
            repo,
            tag,
            target_sha,
            items,
            ..
        } => {
            // The release body rides in the action, not here — it is
            // rebuilt from the shipped items, one per line (issue #33),
            // and the trace stays lean of quoted text.
            attrs.insert("repo".into(), json!(repo));
            attrs.insert("tag".into(), json!(tag));
            attrs.insert("target_sha".into(), json!(target_sha));
            attrs.insert(
                "items".into(),
                json!(items.iter().map(ToString::to_string).collect::<Vec<_>>()),
            );
        }
    }
    // The release's action spans record in the release stage (issue
    // #33); everything before records in the verify stage.
    let stage = match action.capability() {
        spiral_core::decide::Capability::Release => Stage::Release,
        _ => Stage::Verify,
    };
    Span::new(
        span_id("spiral", &format!("{kind}:{key}:{attempt}")),
        now.to_string(),
        action_item(action),
        None,
        stage,
        kind,
        "spiral",
        factory_version,
        attrs,
    )
}

/// An `action_failed` span carries `attrs.error` — the effect's typed
/// error, read back as its `Display` form (issues #26, #29).
fn action_span_with_error(
    kind: &str,
    attempt: u64,
    action: &Action,
    error: &EffectError,
    now: &str,
    factory_version: &str,
) -> Span {
    let mut span = action_span(kind, attempt, action, now, factory_version);
    span.attrs.insert("error".into(), json!(error.to_string()));
    span
}

/// Append one span, or log the store error and carry on (see
/// [`execute`]): one pass losing a span is the miss idempotency assumes.
fn append(store: &TraceStore, span: Span) {
    if let Err(e) = store.append(&span) {
        eprintln!("spiral executor: could not append {} span: {e}", span.kind);
    }
}
