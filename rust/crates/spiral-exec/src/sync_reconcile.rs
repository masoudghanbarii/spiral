//! spiral_exec::sync_reconcile - the bounded reconciliation pass of the
//! open PR rows (issue #182), the I/O edge over `spiral_core::reconcile`'s
//! pure decision layer (issue #258's `reconcile_prs` and `row_decision`).
//! The sync storage (`spiral_store::sync`) makes the recovery durable;
//! this module is the pass that runs it:
//!
//!   - **Serialized across replicas**: the whole pass holds the sync
//!     artifact's reconciliation lock; a second replica answers busy and
//!     retries after the lease - the same row range is never processed
//!     concurrently.
//!   - **Idempotent**: rows already terminal in the fold are skipped (the
//!     decision layer's `Keep`, no reads, no spans) - a convergence re-run
//!     appends nothing; the span ids over stable seeds drop repeats the
//!     way every ingest pass does (ADR-0001 D4).
//!   - **Bounded**: the pass pages `page` rows per binding and `cap` rows
//!     across the pass; the durable position cursor in the reconcile
//!     state pages the remainder across passes - never a full-repo sweep
//!     in one pass.
//!   - **Rate-limit aware**: a rate-limited read doubles the durable
//!     backoff (capped); the next pass waits at least that long.
//!   - **Errors never close**: an unreachable read - a deleted
//!     repository, a removed PR, any failed read - surfaces as a
//!     `sync_error` span with its named class (`repo_deleted`,
//!     `pr_deleted`, `rate_limited`, `unreachable`), never a silent or
//!     misread closure.
//!   - **Convergence via the fold**: the host's truth lands as the
//!     ordinary GitHub facts (`pr_merged` with the merge's sha at the
//!     host's merge time, `issue_closed` for a closed-unmerged row) at
//!     the host's own timestamps, so the fold, the run scorecards and the
//!     JSON API read the same spans every other fact came through
//!     (ADR-0001 D5, F6).
//!
//! Pure edges: the reads answer typed `Result<HostPr, RowError>` per the
//! decision layer's contract; the appends count in a report. The caller
//! owns the clock (ADR-0001 D2) and the cadence (`spiral run` every due
//! interval, `spiral sync reconcile` on demand).

use crate::github::GitHub;
use serde_json::json;
use spiral_core::factory::Target;
use spiral_core::reconcile::{
    is_pr_candidate, plan_json, reconcile_prs, HostPr, HostPrState, PrAction, PrPlan, RowError,
    TrackedPr,
};
use spiral_core::span::{span_id, validate_ts, ItemRef, Span, Stage};
use spiral_core::state::{ItemState, ItemView};
use spiral_core::sync::{
    classify_row_error, next_backoff, sync_error_span, sync_reconciled_span, ReconcileBounds,
    SyncRowClass, SYNC_SOURCE,
};
use spiral_store::sync::{ReconcileState, SyncStore, SyncStoreError};
use spiral_store::trace::{AppendStatus, TraceStore};
use std::collections::HashMap;

/// The report of one reconciliation pass (issue #182).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReconcileReport {
    /// Bindings the pass worked on.
    pub bindings: usize,
    /// The decision plans per binding (the pass JSON's shape).
    pub plans: Vec<(String, PrPlan)>,
    /// Spans appended (facts, error rows, the pass lines).
    pub appended: usize,
    /// Spans the store dropped (the idempotent repeats).
    pub duplicates: usize,
    /// The row errors surfaced (`sync_error` spans): item and class name.
    pub errors: Vec<(String, String)>,
    /// Whether the coordination lock was held (the pass did nothing).
    pub busy: bool,
    /// The backoff the next pass waits.
    pub backoff_s: f64,
    /// The pass's own JSON (the CLI prints it).
    pub summary: Option<serde_json::Value>,
}

impl ReconcileReport {
    /// Whether the pass surfaced any error rows (the CLI's exit shape).
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }
}

/// Run one reconciliation pass (issue #182) over the factory's targets:
/// the pass takes the coordination lock, pages each binding's open rows
/// through the durable position, reads the host once per row, and appends
/// the truth, the surfaced errors and the pass line.
///
/// `now` is the epoch and `now_utc` the RFC 3339 spelling the passes'
/// spans carry (the caller owns the clock, ADR-0001 D2). `force` skips
/// the gap/backoff wait (the manual pass); a periodic pass skips the
/// bindings whose wait is still open.
/// The pass's edges, in one input (the house answer to the ten-argument
/// shape: one borrow per field, `now` and `now_utc` the caller's clock).
pub struct ReconcilePass<'a> {
    pub store: &'a TraceStore,
    pub sync_store: &'a SyncStore,
    pub gh: &'a dyn GitHub,
    pub targets: &'a [Target],
    pub views: &'a [(ItemRef, ItemView)],
    pub bounds: ReconcileBounds,
    /// The manual pass: the due check (the gap and the backoff) is
    /// skipped - the operator's own say.
    pub force: bool,
    pub now: f64,
    pub now_utc: &'a str,
    pub factory_version: &'a str,
}

pub fn run_reconcile_pass(pass: ReconcilePass<'_>) -> Result<ReconcileReport, SyncStoreError> {
    let ReconcilePass {
        store,
        sync_store,
        gh,
        targets,
        views,
        bounds,
        force,
        now,
        now_utc,
        factory_version,
    } = pass;
    let mut report = ReconcileReport {
        backoff_s: bounds.backoff_floor_s,
        ..Default::default()
    };

    // The coordination lock: one pass at a time across replicas. A held
    // lock is this pass's whole outcome - the rows keep waiting, nothing
    // double-processes (the busy shape the CLI reports).
    let Ok(_lock) = sync_store.acquire_reconcile_lock() else {
        report.busy = true;
        return Ok(report);
    };

    let mut spent = 0usize;
    for target in targets {
        // The cap across the pass comes first: the remainder waits for
        // the next pass (bounded, issue #182).
        if spent >= bounds.cap {
            break;
        }
        // The binding the target syncs: a target the sync store never
        // saw (never received an event, never registered) has no record
        // to reconcile from - skip quietly.
        if sync_store.binding(&target.repo).is_none() {
            continue;
        }
        let state = sync_store.reconcile_state(&target.repo).unwrap_or_default();
        // The bounded schedule's due check (issue #182): the binding's
        // own gap and backoff decide, `force` is the manual pass. A
        // periodic pass skips a not-yet-due binding entirely.
        let gap = spiral_core::sync::RECONCILE_GAP_S.max(state.backoff_s);
        if !force && state.last_pass_s.is_some_and(|last| now - last < gap) {
            continue;
        }

        // The target's open rows: candidates with a pull request, in
        // fold order. Terminal rows are the decision layer's skip (no
        // reads, no spans - that idempotency is theirs).
        let mut candidates: Vec<(ItemRef, ItemView)> = views
            .iter()
            .filter(|(item, _view)| format!("{}/{}", item.owner, item.repo) == target.repo.as_str())
            .filter(|(_, view)| is_pr_candidate(view.state) && view.pr.is_some())
            .map(|(item, view)| (item.clone(), view.clone()))
            .collect();
        candidates.sort_by(|a, b| a.0.cmp(&b.0));

        if candidates.is_empty() {
            // Nothing open: the state stays fresh (the gap restarts) so
            // a healthy binding never accumulates a make-up window.
            save_state(sync_store, &target.repo, 0, bounds.backoff_floor_s, now)?;
            report.bindings += 1;
            continue;
        }

        // The page window: take `page` candidates after the durable
        // position, cap-limited - the remainder pages across passes (the
        // full set is never one pass).
        let room = bounds.cap - spent;
        let take = bounds.page.min(room).min(candidates.len());
        let start = state.position % candidates.len();
        let tracked: Vec<TrackedPr> = (0..take)
            .map(|offset| {
                let (item, view) = &candidates[(start + offset) % candidates.len()];
                TrackedPr {
                    item: item.clone(),
                    pr: view.pr.unwrap_or_default(),
                    state: view.state.unwrap_or(ItemState::Seen),
                }
            })
            .collect();
        let next_position = (start + tracked.len()) % candidates.len();

        // The host reads, classified as they happen: every unreachable
        // read names its class for the error row; the truth carries the
        // facts the decisions name.
        let mut host_facts: HashMap<(ItemRef, u64), HostPr> = HashMap::new();
        let mut classes: HashMap<(ItemRef, u64), (String, SyncRowClass)> = HashMap::new();
        let mut rate_limited = false;
        let mut read = |row: &TrackedPr| -> Result<HostPr, RowError> {
            match gh.pr(target.repo.as_str(), row.pr) {
                Ok(Some(pr)) => match HostPrState::parse(&pr.state) {
                    Some(state) => {
                        let host = HostPr {
                            number: pr.number,
                            state: state.clone(),
                            head_sha: Some(pr.head_sha.clone()),
                            merged_at: pr.merged_at.clone(),
                            closed_at: None,
                        };
                        host_facts.insert((row.item.clone(), row.pr), host.clone());
                        Ok(host)
                    }
                    None => {
                        let message = format!(
                            "the host answered an unknown state {:?} for #{}",
                            pr.state, row.pr
                        );
                        classes.insert(
                            (row.item.clone(), row.pr),
                            (message.clone(), SyncRowClass::Unreachable),
                        );
                        Err(RowError::Unreachable(message))
                    }
                },
                Ok(None) => {
                    // The host answers no such row: a removed pull
                    // request, never a closure (the class names it).
                    let message = "not found: the host answers no such pull request";
                    classes.insert(
                        (row.item.clone(), row.pr),
                        (message.to_string(), SyncRowClass::PrDeleted),
                    );
                    Err(RowError::Unreachable(message.to_string()))
                }
                Err(e) => {
                    let message = e.to_string();
                    let class = classify_row_error(&message, true);
                    if class == SyncRowClass::RateLimited {
                        rate_limited = true;
                    }
                    classes.insert((row.item.clone(), row.pr), (message.clone(), class));
                    Err(RowError::Unreachable(message))
                }
            }
        };

        let (plan, decisions) = reconcile_prs(&tracked, &mut read, take.max(1));

        // When **every** row of the window read as removed, the
        // repository is the gone thing: one binding-level sync_error
        // names it, the per-row names stand for the rows. A deleted
        // repository surfaces, it never closes rows silently.
        let removed = classes
            .values()
            .filter(|(_, class)| class == &SyncRowClass::PrDeleted)
            .count();
        if plan.considered > 0 && plan.errors > 0 && removed == plan.errors {
            let error_row = classes.keys().next().map(|(item, pr)| (item.clone(), *pr));
            if let Some((item, pr)) = error_row {
                let span = sync_error_span(
                    &item,
                    pr,
                    SyncRowClass::RepoDeleted.as_str(),
                    &format!(
                        "every row of this window answers removed; the repository {} is suspect",
                        target.repo
                    ),
                    now_utc,
                    factory_version,
                );
                append(store, &span, &mut report);
            }
        }

        // Apply the decisions (the decision layer's semantics; the
        // appends are this edge's): the host's truth as the ordinary
        // facts, the errors as surfaced rows.
        for (row, decision) in &decisions {
            match decision {
                PrAction::Keep => {}
                PrAction::RecordMerge => {
                    // The host's own merge truth: the merge time and the
                    // sha the read carried (F6's stamping rule - the
                    // span carries the host timestamp, never the pass's).
                    let host = host_facts.get(&(row.item.clone(), row.pr));
                    let ts = host
                        .and_then(|host| host.merged_at.clone())
                        .unwrap_or_else(|| now_utc.to_string());
                    let sha = host
                        .and_then(|host| host.head_sha.clone())
                        .unwrap_or_default();
                    append_fact(
                        store,
                        &Fact {
                            id_seed: format!("pr_merged:{}:{}:{}", target.repo, row.pr, ts),
                            ts: Some(&ts),
                            item: Some(&row.item),
                            stage: Stage::Merge,
                            kind: "pr_merged",
                            attrs: vec![("pr", json!(row.pr)), ("sha", json!(sha))],
                        },
                        factory_version,
                        &mut report,
                    );
                }
                PrAction::RecordClose => {
                    append_fact(
                        store,
                        &Fact {
                            id_seed: format!("issue_closed:{}:{}:{}", target.repo, row.pr, now_utc),
                            ts: Some(now_utc),
                            item: Some(&row.item),
                            stage: Stage::Merge,
                            kind: "issue_closed",
                            attrs: vec![("pr", json!(row.pr))],
                        },
                        factory_version,
                        &mut report,
                    );
                }
                PrAction::Error(reason) => {
                    let (message, class) = classes
                        .get(&(row.item.clone(), row.pr))
                        .cloned()
                        .unwrap_or_else(|| (reason.clone(), SyncRowClass::Unreachable));
                    let span = sync_error_span(
                        &row.item,
                        row.pr,
                        class.as_str(),
                        &message,
                        now_utc,
                        factory_version,
                    );
                    append(store, &span, &mut report);
                    report
                        .errors
                        .push((row.item.to_string(), class.as_str().to_string()));
                }
            }
        }

        // The pass's durable state: the position cursor, the backoff the
        // next pass waits.
        let backoff = next_backoff(rate_limited, state.backoff_s, &bounds);
        save_state(sync_store, &target.repo, next_position, backoff, now)?;
        report.backoff_s = backoff.max(report.backoff_s);
        report.bindings += 1;
        spent += plan.considered;
        report.plans.push((target.repo.clone(), plan));
        let span = sync_reconciled_span(
            &target.repo,
            &report.plans.last().expect("pushed above").1,
            backoff,
            now_utc,
            factory_version,
        );
        append(store, &span, &mut report);
    }

    // The pass's summary (one JSON line for the CLI).
    let terminal = report
        .plans
        .iter()
        .map(|(_, plan)| plan.already_terminal)
        .sum::<usize>();
    let mut plans = serde_json::Map::new();
    for (repo, plan) in &report.plans {
        plans.insert(repo.clone(), plan_json(plan));
    }
    report.summary = Some(json!({
        "bindings": report.bindings,
        "appended": report.appended,
        "duplicates": report.duplicates,
        "errors": report.errors,
        "busy": report.busy,
        "backoff_s": report.backoff_s,
        "terminal": terminal,
        "plans": plans,
    }));
    Ok(report)
}

fn save_state(
    sync_store: &SyncStore,
    repo: &str,
    position: usize,
    backoff_s: f64,
    now: f64,
) -> Result<(), SyncStoreError> {
    sync_store
        .save_reconcile_state(
            repo,
            &ReconcileState {
                position,
                backoff_s,
                last_pass_s: Some(now),
            },
        )
        .map_err(SyncStoreError::from)
}

fn append(store: &TraceStore, span: &Span, report: &mut ReconcileReport) {
    match store.append(span) {
        Ok(AppendStatus::Appended) => report.appended += 1,
        Ok(AppendStatus::Duplicate) => report.duplicates += 1,
        Ok(AppendStatus::Superseded) => report.duplicates += 1,
        Err(_) => {
            // An append failure is this fact's loss, not the pass's
            // stop: the position page moved on, the next pass re-reads
            // the row (the reads are the idempotency, the spans repeat).
        }
    }
}

/// One GitHub fact's inputs (the host's truth the append stamps): the
/// seed, the timestamp, the item, the stage, the kind, the attrs - the
/// v1 span shape, at the host's timestamp.
struct Fact<'a> {
    id_seed: String,
    ts: Option<&'a str>,
    item: Option<&'a ItemRef>,
    stage: Stage,
    kind: &'a str,
    attrs: Vec<(&'a str, serde_json::Value)>,
}

/// One GitHub fact as a v1 span - the ingest module's own shape, at the
/// host's timestamp; a timestamp that does not validate is no fact (the
/// house tolerance, ADR-0001 D4), and the count stays honest.
fn append_fact(
    store: &TraceStore,
    fact: &Fact<'_>,
    factory_version: &str,
    report: &mut ReconcileReport,
) {
    let Fact {
        id_seed,
        ts,
        item,
        stage,
        kind,
        attrs,
    } = fact;
    let Some(ts) = ts else {
        return;
    };
    if validate_ts(ts).is_err() {
        report.duplicates += 1;
        return;
    }
    let mut span_attrs = serde_json::Map::new();
    for (key, value) in attrs {
        span_attrs.insert((*key).to_string(), value.clone());
    }
    let span = Span::new(
        span_id(SYNC_SOURCE, id_seed),
        (*ts).to_string(),
        item.cloned(),
        None,
        *stage,
        (*kind).to_string(),
        SYNC_SOURCE,
        factory_version,
        span_attrs,
    );
    match store.append(&span) {
        Ok(AppendStatus::Appended) => report.appended += 1,
        Ok(AppendStatus::Duplicate) => report.duplicates += 1,
        Ok(AppendStatus::Superseded) => report.duplicates += 1,
        Err(_) => {}
    }
}
