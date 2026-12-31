//! spiral-exec::executor - the acting half of the reactor loop (ADR-0001
//! D5's effects line, issue #26, V2). [`decide`](spiral_core::decide)
//! proposes [`Action`]s; [`execute`] performs one under the capability's
//! mode and writes the attempt to the trace store, so the next pass -
//! after a restart, too - never repeats it:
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
use crate::prober::{ProbeOutcome, Prober};
use serde_json::{json, Map, Value};
use spiral_core::action_catalog::{
    dispatch_name, ActionCatalog, ActionLog, Denial, InvocationPath, MergeGateToken, RunContext,
    ACTION_DENIED, ATTR_ACTION, ATTR_ACTION_CLASS, ATTR_DENIAL,
};
use spiral_core::decide::{
    is_settled_kind, Action, Capability, ACTION_ABANDONED, ACTION_DONE, ACTION_FAILED,
    ACTION_SHADOW, CONTRADICTION, VERIFY_CONTEXT, VERIFY_STATUS_UNPUBLISHED,
};
use spiral_core::evidence;
use spiral_core::merge_method::MergeDecision;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_core::verify::{
    frozen_criteria, parse_criteria, parse_verdict, render_verifier_prompt, verdict_span, Overall,
    VERIFIER_PROMPT_MAX_CHARS,
};
use spiral_core::watch::{PROBE, PROBE_FAILURE, PROBE_SUCCESS};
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

/// Perform one action under the run's dispatch context, or record it,
/// and return the outcome (ADR-0001 D5, issue #26; issue #29 adds the
/// agent). The catalog (issue #207) authorizes the dispatch first: the
/// run's mode, budget, tracker scope and merge gate are consulted
/// before any effect; a denied dispatch appends one
/// [`ACTION_DENIED`](spiral_core::action_catalog::ACTION_DENIED) span
/// and performs nothing. The store holds the key's history: a settled
/// key (`action_done`, `action_shadow` or `action_abandoned` on it) is
/// never executed or shadowed again, a key with [`RETRY_LIMIT`]
/// failures is abandoned once and put away. `now`, passed in as the
/// house rule goes (ADR-0001 D2), is the span timestamp;
/// `factory_version` stamps the span. `logger` is optional (issue
/// #207): a missing logger dispatches with a no-op recorder, never a
/// panic. The verifier's pieces - `agent`, `template` (the factory's
/// `prompts/verifier.md` text) and `models` (the `models.chain`) - are
/// only read for a [`Action::RunVerifier`]; `prober` is only read for a
/// [`Action::Probe`]. The watch actions (issue #34) belong to no work
/// item: their key history is read from the fleet file, where their
/// spans land.
///
/// A span that cannot be appended is logged on stderr and the pass
/// carries on - the outcome reads as if it had been written; the next
/// pass re-checks the (unwritten) key. Such an I/O failure is a store
/// problem, not an action result, and one pass losing a span is the kind
/// of miss the idempotency design assumes.
#[allow(clippy::too_many_arguments)]
pub fn execute(
    action: &Action,
    run: &RunContext,
    store: &TraceStore,
    gh: &dyn GitHub,
    agent: &dyn AgentRunner,
    prober: &dyn Prober,
    template: &str,
    models: &[String],
    now: &str,
    factory_version: &str,
    logger: Option<&dyn ActionLog>,
) -> Outcome {
    let catalog = ActionCatalog::shared();
    // The catalog's authorization (issue #207) decides before any
    // effect: mode, budget, tracker scope and the merge gate. A denial
    // is a record, never a mutation.
    let granted = match catalog.authorize(action, run, InvocationPath::GuardedMerge) {
        Ok(granted) => granted,
        Err(denial) => {
            append(store, denied_span(action, &denial, now, factory_version));
            if let Some(log) = logger {
                log.action_denied(dispatch_name(action), &denial);
            }
            return Outcome::Skipped;
        }
    };
    let state = key_state(store, action);
    if !granted.perform && !granted.record {
        // Off acts on nothing at all (ADR-0001 D10): no effect, no span.
        return Outcome::Skipped;
    }
    if !granted.perform {
        // Shadow records the rehearsal decision and performs no effect
        // (ADR-0001 D10). The span is the promotion evidence of D10.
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
        if let Some(log) = logger {
            log.action_dispatched(dispatch_name(action), "record");
        }
        return Outcome::Shadow;
    }
    if state.settled || state.failures >= RETRY_LIMIT {
        return Outcome::Skipped;
    }
    // A merge-class action's effect carries the catalog-issued merge
    // token (issue #207); every other action carries the observation
    // token the gate-protected arms refuse.
    let gate = catalog
        .open_merge_gate(action, run)
        .unwrap_or_else(|_| MergeGateToken::observation());
    let attempt = state.attempts() + 1;
    match perform(
        action,
        &gate,
        gh,
        agent,
        prober,
        template,
        models,
        run.verifier_models.as_deref(),
        store,
        now,
        factory_version,
    ) {
        Ok(()) => {
            append(
                store,
                action_span(ACTION_DONE, attempt, action, now, factory_version),
            );
            if let Some(log) = logger {
                log.action_dispatched(dispatch_name(action), "perform");
            }
            Outcome::Done
        }
        Err(e) => {
            // The attempt number is the count before this failure, plus
            // one; the third failure abandons the key, and the marker
            // counts the attempt it closes.
            let failures = state.failures + 1;
            append(
                store,
                action_span_with_error(ACTION_FAILED, attempt, action, &e, now, factory_version),
            );
            // The refused status write (issue #237): GitHub answered
            // 403/404 - the credentials cannot publish the commit
            // status, so retrying would park the loop without ever
            // succeeding, and a merge with no published verdict must
            // never happen. The item parks here (the side exit the
            // fold reads), with the note the merge gate reads back;
            // the parked state also stops the pass from re-deciding
            // the same write.
            if let (Action::SetStatus { item, sha, .. }, EffectError::Gh(error)) = (action, e) {
                if error.is_permissions_error() {
                    append(
                        store,
                        parked_span(item, sha, VERIFY_STATUS_UNPUBLISHED, now, factory_version),
                    );
                    eprintln!(
                        "spiral run: the {VERIFY_CONTEXT} status for {item} at {sha} \
                         could not be published ({error}); the item parks, the merge \
                         stays blocked",
                    );
                }
            }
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
    /// The gate-protected effect was reached without the merge token
    /// (issue #207): a raw call from an ordinary code path. The action
    /// ran nothing.
    GateSealed,
    /// The verification's check-run twin failed (issue #253): bounded
    /// permission retries exhausted, or a surfaced gh error (a dead
    /// repository, a parse miss) that never silently drops the write.
    CheckRun(crate::checkrun::PublishError),
}

impl std::fmt::Display for EffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EffectError::Gh(e) => write!(f, "github: {e}"),
            EffectError::Agent(e) => write!(f, "agent: {e}"),
            EffectError::GateSealed => {
                write!(
                    f,
                    "merge gate sealed: the effect ran without the gate token"
                )
            }
            EffectError::CheckRun(e) => write!(f, "check run: {e}"),
        }
    }
}

impl std::error::Error for EffectError {}

/// Perform the effect of one action (issue #26's `set_status`; issue #29
/// adds the verifier's run, comment and park). `gate` is the dispatch's
/// merge token (issue #207): the gate-protected arms - the release
/// publish and the rollback - refuse the observation token, so a raw
/// call from an ordinary code path cannot reach them. The store,
/// timestamp and factory version ride along for [`Action::RunVerifier`]
/// (it appends its verdict span) and [`Action::Park`] (appending its
/// span is the effect). The watch actions (issue #34) append their own
/// evidence spans the same way; `prober` is the [`Action::Probe`]'s
/// health check.
#[allow(clippy::too_many_arguments)]
fn perform(
    action: &Action,
    gate: &MergeGateToken,
    gh: &dyn GitHub,
    agent: &dyn AgentRunner,
    prober: &dyn Prober,
    template: &str,
    models: &[String],
    pinned: Option<&[String]>,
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
        } => {
            // The commit status stays the source of truth (issue #26).
            gh.set_status(repo, sha, context, state.name(), description)
                .map_err(EffectError::Gh)?;
            // The check-run twin (issue #253): the same fact in GitHub's
            // check-run shape - a spinner while the verification runs, a
            // terminal conclusion when it delivers. The write recovers
            // through its stable external id, so a retried action
            // (the executor's `action_failed` path) never duplicates the
            // run; the previous cycle's still-running spinner, when the
            // trail shows one, is completed `cancelled` first - a
            // superseded push leaves no stale pending check.
            publish_status_check_run(gh, store, action).map_err(EffectError::CheckRun)
        }
        Action::PostComment {
            repo, issue, body, ..
        } => gh.comment(repo, *issue, body).map_err(EffectError::Gh),
        Action::Park { item, sha, note } => {
            append(store, parked_span(item, sha, note, now, factory_version));
            Ok(())
        }
        // The standing merge authorization's effect (issue #229): the
        // merge of the pinned head. No merge fact is appended here -
        // the `action_done` bookkeeping is generic above, and the
        // `pr_merged` fact is the next ingest pass's read (the merge
        // gate allowed it; the fold, not the executor, owns the state).
        // The resolved method and why are recorded on the item (issue
        // #5027); a refusal lands in `action_failed` with its reason.
        Action::MergePR {
            item,
            repo,
            pr,
            sha,
            methods,
        } => {
            let decided = gh
                .merge_pr(repo, *pr, sha, methods)
                .map_err(EffectError::Gh)?;
            append(
                store,
                merge_method_span(item, *pr, sha, &decided, now, factory_version),
            );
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
            pinned,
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
        } => {
            // The gate-protected arm (issue #207): the effect runs only
            // under the catalog-issued merge token; the observation
            // token a raw call carries is refused here.
            if !gate.opens() {
                return Err(EffectError::GateSealed);
            }
            perform_release(
                repo,
                tag,
                target_sha,
                notes,
                items,
                gh,
                store,
                now,
                factory_version,
            )
        }
        // The watch's four actions (issue #34), all in the rollback
        // capability and traced to the fleet file.
        Action::Probe {
            repo,
            tag,
            slot,
            url,
        } => perform_probe(repo, tag, *slot, url, prober, store, now, factory_version),
        Action::Rollback {
            repo,
            from_tag,
            to_tag,
            workflow,
            input,
            items,
        } => perform_rollback(
            repo,
            from_tag,
            to_tag,
            workflow.as_deref(),
            input.as_deref(),
            items,
            gh,
            store,
            now,
            factory_version,
        ),
        Action::OpenIssue {
            repo, title, body, ..
        } => gh
            .create_issue(repo, title, body, &[])
            .map(|_number: u64| ())
            .map_err(EffectError::Gh),
        // The analysis's improvement issue (issue #37): labelled
        // `factory-improvement`, the label the analysis reads its open
        // issues back with.
        Action::OpenImprovementIssue {
            repo, title, body, ..
        } => gh
            .create_issue(repo, title, body, &[spiral_core::signatures::IMPROVE_LABEL])
            .map(|_number: u64| ())
            .map_err(EffectError::Gh),
        Action::ConfirmHealthy { repo, tag, items } => {
            for item in items {
                append(
                    store,
                    deploy_healthy_span(item, repo, tag, now, factory_version),
                );
            }
            Ok(())
        }
    }
}

/// Publish the release of one target (issue #33, ADR-0001 D7): the
/// `create_release` effect, then one `release_published` span per
/// shipped item, with source `spiral` - the fold flips each item to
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

// -- the post-release watch (issue #34, ADR-0001 D7) ------------------------
//
// The watch's actions belong to a release, not to a work item: their
// evidence spans land in the store's fleet file, the executor's key
// guard reads them from `spiral_store`'s fleet reader, and the health
// URL is never recorded - `attrs` carry repo, tag and the result only.

/// The probe effect (issue #34): call the health URL once and append one
/// `probe` span with the result. Infallible by contract - a probe that
/// cannot run is a failed probe whose span still lands, evidence either
/// way; the action's key keeps one probe per slot forever.
#[allow(clippy::too_many_arguments)]
fn perform_probe(
    repo: &str,
    tag: &str,
    slot: u64,
    url: &str,
    prober: &dyn Prober,
    store: &TraceStore,
    now: &str,
    factory_version: &str,
) -> Result<(), EffectError> {
    let outcome = prober.probe(url);
    append(
        store,
        probe_span(repo, tag, slot, &outcome, now, factory_version),
    );
    Ok(())
}

/// The `probe` span (issue #34): stage `deploy`, item-less - the fleet
/// file's shape - with `attrs.repo`, `attrs.tag`, `attrs.slot` and the
/// outcome's `result`, `status` and `latency_ms`. The health URL the
/// probe called never appears: it is configuration, not telemetry. The
/// id carries the slot (not the attempt), so a repeated - guarded, or
/// unguarded across a restart - probe of the same slot deduplicates.
fn probe_span(
    repo: &str,
    tag: &str,
    slot: u64,
    outcome: &ProbeOutcome,
    now: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), json!(repo));
    attrs.insert("tag".into(), json!(tag));
    attrs.insert("slot".into(), json!(slot));
    attrs.insert(
        "result".into(),
        json!(if outcome.ok {
            PROBE_SUCCESS
        } else {
            PROBE_FAILURE
        }),
    );
    attrs.insert("status".into(), json!(outcome.status));
    attrs.insert("latency_ms".into(), json!(outcome.latency_ms));
    let key = format!("probe:{repo}:{tag}:{slot}");
    Span::new(
        span_id("spiral", &key),
        now.to_string(),
        None,
        None,
        Stage::Deploy,
        PROBE,
        "spiral",
        factory_version,
        attrs,
    )
}

/// The rollback effect (issue #34): re-run the target's deploy workflow
/// with its rollback input set to the tag to deploy - when the target
/// carries both; otherwise no deploy can be triggered, and the executor
/// records one `rollback_unsupported` span instead (the issue the watch
/// decided still opens; the notification never depends on the fix).
/// Every shipped item then gets its `rolled_back` span - the fold drops
/// them to [`spiral_core::state::ItemState::RolledBack`] - and when the
/// release capability shipped those items, one `contradiction` span with
/// `attrs.capability="release"`: the demotion evidence of D10.
#[allow(clippy::too_many_arguments)]
fn perform_rollback(
    repo: &str,
    from_tag: &str,
    to_tag: &str,
    workflow: Option<&str>,
    input: Option<&str>,
    items: &[spiral_core::span::ItemRef],
    gh: &dyn GitHub,
    store: &TraceStore,
    now: &str,
    factory_version: &str,
) -> Result<(), EffectError> {
    let (Some(workflow), Some(input)) = (workflow, input) else {
        let reason = match (workflow, input) {
            (None, _) => "the target declares no deploy workflow",
            (_, None) => "the target declares no rollback input",
            _ => unreachable!("the match just showed one missing piece"),
        };
        append(
            store,
            rollback_unsupported_span(repo, from_tag, to_tag, reason, now, factory_version),
        );
        return Ok(());
    };
    gh.run_workflow(repo, workflow, input, to_tag)
        .map_err(EffectError::Gh)?;
    // One `rolled_back` per shipped item; a released item of a rolled
    // back release is the release capability's contradiction (D10).
    let mut contradicted = false;
    for item in items {
        append(
            store,
            rolled_back_span(item, repo, from_tag, to_tag, now, factory_version),
        );
        let published = store.read_item(item).spans.iter().any(|span| {
            span.kind == "release_published"
                && span.attrs.get("tag").and_then(Value::as_str) == Some(from_tag)
        });
        contradicted |= published;
    }
    if contradicted {
        append(
            store,
            contradiction_span(repo, from_tag, now, factory_version),
        );
    }
    Ok(())
}

/// The `rollback_unsupported` span (issue #34): item-less, stage
/// `deploy`, the reason in `attrs`. Its id carries the tags, so a
/// repeated decision of the same rollback deduplicates.
fn rollback_unsupported_span(
    repo: &str,
    from_tag: &str,
    to_tag: &str,
    reason: &str,
    now: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), json!(repo));
    attrs.insert("from_tag".into(), json!(from_tag));
    attrs.insert("to_tag".into(), json!(to_tag));
    attrs.insert("reason".into(), json!(reason));
    let key = format!("rollback_unsupported:{repo}:{from_tag}");
    Span::new(
        span_id("spiral", &key),
        now.to_string(),
        None,
        None,
        Stage::Deploy,
        "rollback_unsupported",
        "spiral",
        factory_version,
        attrs,
    )
}

/// The item's `rolled_back` span (issue #34): stage `deploy`, source
/// `spiral`, the rollback's tags in `attrs`. The fold drops the item to
/// [`spiral_core::state::ItemState::RolledBack`] and the release decision
/// holds for the quiet window afterwards (issue #33).
fn rolled_back_span(
    item: &spiral_core::span::ItemRef,
    repo: &str,
    from_tag: &str,
    to_tag: &str,
    now: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), json!(repo));
    attrs.insert("tag".into(), json!(from_tag));
    attrs.insert("to_tag".into(), json!(to_tag));
    let key = format!("rolled_back:{repo}:{from_tag}:{item}");
    Span::new(
        span_id("spiral", &key),
        now.to_string(),
        Some(item.clone()),
        None,
        Stage::Deploy,
        "rolled_back",
        "spiral",
        factory_version,
        attrs,
    )
}

/// The item's `deploy_healthy` span (issue #34): stage `deploy`, source
/// `spiral`; the fold raises the watched release's items to
/// [`spiral_core::state::ItemState::Live`].
fn deploy_healthy_span(
    item: &spiral_core::span::ItemRef,
    repo: &str,
    tag: &str,
    now: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), json!(repo));
    attrs.insert("tag".into(), json!(tag));
    let key = format!("deploy_healthy:{repo}:{tag}:{item}");
    Span::new(
        span_id("spiral", &key),
        now.to_string(),
        Some(item.clone()),
        None,
        Stage::Deploy,
        "deploy_healthy",
        "spiral",
        factory_version,
        attrs,
    )
}

/// The `contradiction` span (issue #34, ADR-0001 D10): item-less, stage
/// `deploy`, `attrs.capability="release"` - the evidence
/// [`spiral_core::decide::effective_mode`] demotes the release
/// capability on when a release it shipped had to be rolled back.
fn contradiction_span(repo: &str, tag: &str, now: &str, factory_version: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("repo".into(), json!(repo));
    attrs.insert("tag".into(), json!(tag));
    attrs.insert("capability".into(), json!("release"));
    let key = format!("contradiction:{repo}:{tag}");
    Span::new(
        span_id("spiral", &key),
        now.to_string(),
        None,
        None,
        Stage::Deploy,
        CONTRADICTION,
        "spiral",
        factory_version,
        attrs,
    )
}

/// Publish the check-run twin of a status write (issue #253): the
/// verification status's context is the check's name, its state maps
/// one-to-one onto the publisher's phases - `pending` a spinner
/// ([`Phase::Started`](crate::checkrun::Phase)), the verdict a
/// `success`/`failure` conclusion - and its description, with the
/// verdict's tally ([`spiral_core::verify::check_summary`]), the output
/// summary. The previous verification cycle (the item's trail of
/// settled actions and verdicts carries every shas it keyed to), when
/// it differs from this commit, rides the request as its stale cycle:
/// a still-running spinner of the superseded push is completed
/// `cancelled` before the new one opens.
fn publish_status_check_run(
    gh: &dyn GitHub,
    store: &TraceStore,
    action: &Action,
) -> Result<(), crate::checkrun::PublishError> {
    let Action::SetStatus {
        item,
        repo,
        sha,
        context,
        state,
        description,
        ..
    } = action
    else {
        // The twin rides only the verification status write (issue
        // #26's one effect); any other action has no check run.
        return Ok(());
    };
    let work_item = format!("{}/{}#{}", item.owner, item.repo, item.issue);
    // The previous verification cycle, when the trail shows one: its
    // commit and the external id the publisher supersedes it under.
    let prior = previous_cycle_sha(store, item, sha);
    let prior_id = prior
        .as_deref()
        .map(|prior| crate::checkrun::verification_external_id(&work_item, prior));
    let stale: Vec<crate::checkrun::Stale> = match (&prior, &prior_id) {
        (Some(prior), Some(id)) => vec![crate::checkrun::Stale {
            sha: prior,
            external_id: id,
        }],
        _ => Vec::new(),
    };
    let external_id = crate::checkrun::verification_external_id(&work_item, sha);
    let summary =
        spiral_core::verify::check_summary(description, &store.read_item(item).spans, item, sha);
    let request = crate::checkrun::Request {
        repo,
        name: context,
        external_id: &external_id,
        sha,
        phase: match state {
            spiral_core::decide::StatusState::Pending => crate::checkrun::Phase::Started,
            spiral_core::decide::StatusState::Success => crate::checkrun::Phase::Succeeded,
            spiral_core::decide::StatusState::Failure | spiral_core::decide::StatusState::Error => {
                crate::checkrun::Phase::Failed
            }
        },
        summary: &summary,
        stale: &stale,
        attempts: crate::checkrun::ATTEMPTS,
    };
    let published = crate::checkrun::publish(gh, &request)?;
    if let Err(reason) = published.written {
        // Skips are correct, not failures - one line each, for the
        // transcript the operator reads.
        eprintln!(
            "spiral executor: check run {}: skipped ({reason})",
            published.id
        );
    }
    Ok(())
}

/// The latest verification sha of the item's trail that is not the
/// current one (issue #253): the last span in store order whose
/// `attrs.sha` names a different commit - a settled action (`done`,
/// `shadow` or `abandoned`) or a `verdict`. `None` when this item has
/// never verified another commit, or only verified this one.
fn previous_cycle_sha(store: &TraceStore, item: &ItemRef, sha: &str) -> Option<String> {
    store
        .read_item(item)
        .spans
        .iter()
        .rfind(|span| {
            (spiral_core::decide::is_settled_kind(&span.kind) || span.kind == "verdict")
                && span
                    .attrs
                    .get("sha")
                    .and_then(serde_json::Value::as_str)
                    .map(|span_sha| !span_sha.is_empty() && span_sha != sha)
                    .unwrap_or(false)
        })
        .and_then(|span| {
            span.attrs
                .get("sha")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
}

/// The verifier's error verdict for a run that produced nothing (issue
/// #4690, pure): the overall is an error that fails closed, the
/// criteria are unanswered (an absence-based criterion over an empty
/// diff would pass vacuously), and the note names the missing output
/// and the empty-diff guard.
pub fn empty_output_verdict(item: &ItemRef, pr: u64, sha: &str) -> spiral_core::verify::Verdict {
    spiral_core::verify::Verdict {
        item: item.clone(),
        pr: Some(pr),
        sha: sha.into(),
        model: "none - the head carried no diff (issue #4690)".into(),
        overall: spiral_core::verify::Overall::Error,
        results: Vec::new(),
        note: "the head's diff is empty: the run produced no verifiable output".into(),
    }
}

/// The independent verifier's pass over one commit head (issue #29):
/// the issue's criteria, the diff, the CI evidence, the rendered prompt,
/// and the model chain - the first model answers, and on a runner error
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
    pinned: Option<&[String]>,
    store: &TraceStore,
    now: &str,
    factory_version: &str,
) -> Result<(), EffectError> {
    // The issue material: title and criteria (issue #29).
    let issue = gh.issue(repo, item.issue).map_err(EffectError::Gh)?;
    // The criteria frozen before the first run (issue #5071) outrank the
    // live body, which the executing agent can edit. An item no run froze
    // (opened by hand, or older than the freeze) reads the body.
    let (criteria, criteria_source) = match frozen_criteria(&store.read_item(item).spans) {
        Some(criteria) => (criteria, "frozen"),
        None => (
            parse_criteria(&issue.body.unwrap_or_default()),
            "issue_body",
        ),
    };

    // The PR material: the diff and the CI checks of the head SHA.
    let diff = gh.pr_diff(repo, pr).map_err(EffectError::Gh)?;
    let checks = gh.checks(repo, pr).map_err(EffectError::Gh)?;
    let ci = ci_summary(&checks);

    // The verifier's fail-closed mouth (issue #4690): a head carrying
    // no diff has no verifiable output - an absence-based criterion
    // ("the diff never touches X") would pass vacuously on nothing,
    // and the run's own result carries an error. The verdict is an
    // error with the guard named: no model call, no verification score.
    if diff.trim().is_empty() {
        let verdict = empty_output_verdict(item, pr, sha);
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
        return Err(EffectError::Agent(AgentError::Output(verdict.note)));
    }

    // The review-history snapshot (issue #204): before the verdict, the
    // pull request's review history is folded into one authoritative
    // reviewer decision and appended as a `review_snapshot` span for the
    // state fold. A failed lookup records `unknown` - it never fails the
    // verification, never blocks, never approves. The recorded
    // webhook-or-ledger review facts ride only as hints (the fold drops
    // what the history does not corroborate).
    crate::review_refresh::collect_snapshot(
        store,
        gh,
        &crate::review_refresh::SnapshotContext {
            item,
            repo,
            pr,
            run: None,
            now,
            factory_version,
        },
    );

    // The evidence material (issue #248): the changed paths and the PR
    // description - the visual-evidence gate and the failure-mode
    // coverage gate run beside the criteria and CI checks.
    let changed = gh.pr_files(repo, pr).map_err(EffectError::Gh)?;
    let paths: Vec<&str> = changed.iter().map(String::as_str).collect();
    let pr_view = gh.pr(repo, pr).map_err(EffectError::Gh)?;
    // A `None` read (the PR the host no longer carries) leaves the
    // evidence assessment without a description - the same empty-body
    // treatment, the gates answer on what is visible.
    let pr_body = pr_view
        .map(|view| view.body)
        .unwrap_or(None)
        .unwrap_or_default();
    let assessment = evidence::assess(&paths, &diff, &pr_body);

    let prompt = render_verifier_prompt(
        template,
        &issue.title,
        &criteria,
        &diff,
        &ci,
        VERIFIER_PROMPT_MAX_CHARS,
    );

    // The pinned verifier models in order (issue #4971), else the
    // chain's first model and one fallback after it. The
    // first usable verdict ends the chain: only an `error` verdict, like
    // an outright runner failure, hands over to the next model - and
    // then only its final answer's verdict lands.
    let (chain, source): (Vec<&String>, &str) = match pinned {
        Some(pinned) => (pinned.iter().collect(), "verify"),
        None => (models.iter().take(2).collect(), "chain"),
    };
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
        // The evidence gates beside the criteria (issue #248): a gate
        // failure holds the verdict with the missing evidence in the
        // note, whatever the criteria themselves said.
        let verdict = assessment.gate.enforce(verdict);
        // An `error` verdict of a model with a next model left counts
        // for nothing - the fallback's own answer says whether this
        // attempt produced a verdict at all.
        if verdict.overall == Overall::Error && !last {
            continue;
        }
        // `attempt` counts the verdicts that came before this one for
        // the SHA (0-based, issue #29) - the reader is me.
        let attempt = store
            .read_item(item)
            .spans
            .iter()
            .filter(|span| {
                spiral_core::verify::verdict_from_span(span).is_some()
                    && span.attrs.get("sha").and_then(Value::as_str) == Some(sha)
            })
            .count() as u64;
        append(store, {
            let mut span = verdict_span(&verdict, &criteria, attempt, now, factory_version);
            // The evidence checks ride the structured verdict
            // (issue #248): visual classification, visual-evidence
            // reading, missing failure-mode tests, the human-review
            // flag.
            for (key, value) in assessment.attrs() {
                span.attrs.insert(key, value);
            }
            // Where the model came from and its place there (issue
            // #4971).
            span.attrs.insert("model_source".into(), source.into());
            span.attrs.insert("model_position".into(), n.into());
            span.attrs
                .insert("criteria_source".into(), criteria_source.into());
            span
        });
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
/// `Parked`. The id rides on the parking action's key, so a repeat park -
/// a bug the key guard should prevent - deduplicates anyway. The ingest
/// pass parks through this same shape (issue #172: a publish-path
/// enforcement that cannot finish its write parks the item).
pub(crate) fn parked_span(
    item: &ItemRef,
    sha: &str,
    note: &str,
    now: &str,
    factory_version: &str,
) -> Span {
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

/// The audit record of one merge's method (issue #5027).
fn merge_method_span(
    item: &ItemRef,
    pr: u64,
    sha: &str,
    decided: &MergeDecision,
    now: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("pr".into(), json!(pr));
    attrs.insert("sha".into(), json!(sha));
    attrs.insert("method".into(), json!(decided.method.name()));
    attrs.insert("reason".into(), json!(decided.reason));
    Span::new(
        span_id("spiral", &format!("merge_method:{item}:{pr}:{sha}")),
        now.to_string(),
        Some(item.clone()),
        None,
        Stage::Verify,
        "merge_method_resolved",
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

/// Read the key's history back from the trace store - the idempotency
/// check (ADR-0001 D5) and the failure count live there. The action's
/// spans belong to its work item's trace - except the watch actions'
/// (issue #34): they belong to no item, so their history is the fleet
/// file's, where the executor writes their spans.
fn key_state(store: &TraceStore, action: &Action) -> KeyState {
    let mut state = KeyState {
        failures: 0,
        settled: false,
    };
    let key = action.key();
    let spans: Vec<Span> = match action.item() {
        Some(item) => store.read_item(item).spans,
        // The fleet file: item-less spans, including this action's own
        // key-guarding spans (issue #34).
        None => store.fleet_spans(),
    };
    for span in spans {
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
            // The purpose lands in `attrs`; the body itself does not -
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
        Action::MergePR {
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
        Action::PublishRelease {
            repo,
            tag,
            target_sha,
            items,
            ..
        } => {
            // The release body rides in the action, not here - it is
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
        Action::Probe {
            repo, tag, slot, ..
        } => {
            // The health URL rides in the action, never in a span
            // (issue #34).
            attrs.insert("repo".into(), json!(repo));
            attrs.insert("tag".into(), json!(tag));
            attrs.insert("slot".into(), json!(slot));
        }
        Action::Rollback {
            repo,
            from_tag,
            to_tag,
            items,
            ..
        } => {
            attrs.insert("repo".into(), json!(repo));
            attrs.insert("from_tag".into(), json!(from_tag));
            attrs.insert("to_tag".into(), json!(to_tag));
            attrs.insert(
                "items".into(),
                json!(items.iter().map(ToString::to_string).collect::<Vec<_>>()),
            );
        }
        Action::OpenIssue {
            repo,
            title,
            dedupe,
            ..
        } => {
            // The body rides in the action, not here - the trace stays
            // lean of quoted text, the comment's rule of issue #29.
            attrs.insert("repo".into(), json!(repo));
            attrs.insert("title".into(), json!(title));
            attrs.insert("dedupe".into(), json!(dedupe));
        }
        Action::OpenImprovementIssue {
            repo,
            title,
            dedupe,
            ..
        } => {
            // The same lean rule: the body (and its marker) rides in
            // the action, not here (issue #37).
            attrs.insert("repo".into(), json!(repo));
            attrs.insert("title".into(), json!(title));
            attrs.insert("dedupe".into(), json!(dedupe));
        }
        Action::ConfirmHealthy { repo, tag, items } => {
            attrs.insert("repo".into(), json!(repo));
            attrs.insert("tag".into(), json!(tag));
            attrs.insert(
                "items".into(),
                json!(items.iter().map(ToString::to_string).collect::<Vec<_>>()),
            );
        }
    }
    // The catalog stamp (issue #207): the executed action's catalog
    // name and permission class ride beside the `key`/`capability`, so
    // the fold can show which action classes a run used.
    let catalog = ActionCatalog::shared();
    let entry = catalog.entry_of(action);
    attrs.insert(ATTR_ACTION.into(), json!(entry.name));
    attrs.insert(ATTR_ACTION_CLASS.into(), json!(entry.class.as_str()));
    // The release's action spans record in the release stage (issue
    // #33); the watch's record in the deploy stage (issue #34); the
    // analysis's in the improve stage (issue #37); everything before
    // records in the verify stage.
    let stage = match action.capability() {
        Capability::Release => Stage::Release,
        Capability::Rollback => Stage::Deploy,
        Capability::Improve => Stage::Improve,
        Capability::Verify => Stage::Verify,
    };
    Span::new(
        span_id("spiral", &format!("{kind}:{key}:{attempt}")),
        now.to_string(),
        action.item().cloned(),
        None,
        stage,
        kind,
        "spiral",
        factory_version,
        attrs,
    )
}

/// The `action_denied` span (issue #207): the catalog refused the
/// dispatch - the reason (`attrs.denial`), the catalog name
/// (`attrs.action`) and the entry's permission class
/// (`attrs.action_class`) ride beside the usual `key`/`capability`.
/// The attempt is the count of denials the key already carries, so a
/// same-key denial in a later pass stamps its own span. The span
/// settles nothing: its kind is unknown to the fold's state, and a
/// later pass may still execute the action.
fn denied_span(action: &Action, denial: &Denial, now: &str, factory_version: &str) -> Span {
    let key = action.key();
    let catalog = ActionCatalog::shared();
    let entry = catalog.entry_of(action);
    let mut attrs = Map::new();
    attrs.insert("key".into(), json!(key));
    attrs.insert("capability".into(), json!(action.capability().name()));
    attrs.insert(ATTR_ACTION.into(), json!(entry.name));
    attrs.insert(ATTR_ACTION_CLASS.into(), json!(entry.class.as_str()));
    attrs.insert(ATTR_DENIAL.into(), json!(denial.reason()));
    if let Some(item) = action.item() {
        attrs.insert("item".into(), json!(item));
    }
    // The denial's stage follows the action's (the same stage the
    // action spans of the capability record in).
    let stage = match action.capability() {
        Capability::Release => Stage::Release,
        Capability::Rollback => Stage::Deploy,
        Capability::Improve => Stage::Improve,
        Capability::Verify => Stage::Verify,
    };
    // The span id is stable per (key, denial): a denial repeated across
    // passes (a budget that stays exhausted, a gate that stays sealed)
    // collapses onto the one record instead of spamming a span per
    // pass - the store rejects the duplicate id (`AppendStatus::
    // Duplicate`). A different reason, or a different action, stamps
    // its own record.
    Span::new(
        span_id(
            "spiral",
            &format!("{ACTION_DENIED}:{key}:{}", denial.reason()),
        ),
        now.to_string(),
        action.item().cloned(),
        None,
        stage,
        ACTION_DENIED,
        "spiral",
        factory_version,
        attrs,
    )
}

/// An `action_failed` span carries `attrs.error` - the effect's typed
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
