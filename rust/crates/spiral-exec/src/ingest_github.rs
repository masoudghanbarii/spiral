//! spiral-exec::ingest_github - one pass of GitHub facts into the trace
//! store (ADR-0001 F6, issue #16). The daemon log shows that a run
//! happened; here the factory reads what came after it - the pull request,
//! the CI result, the merge, the closed issue, the release - and appends
//! each fact as a `github` span, stamping the span with the GitHub
//! timestamp of the fact, never with the ingest time (ADR-0001 D3/D4).
//!
//! Only items whose fold says `Building` or `Verifying` - or `Merged` with
//! `unreleased` - are considered (ADR-0001 D5: bounded polling, only for
//! items that can still move); the builder's branch is `agent/issue-<n>`.
//! An error for one item is counted in the report and does not stop the
//! pass, and the store drops repeats by span id, so an unchanged GitHub
//! state appends nothing on the next pass (ADR-0001 D4).
//!
//! I/O sits beside the fold: the views come in folded ([`views_from_store`]
//! or the caller's own fold), [`GitHub`] is the trait of
//! `spiral_exec::github`, and this module only reads through it and
//! appends.

use crate::executor::parked_span;
use crate::github::{Check, GitHub, PullRequest};
use serde_json::{json, Map, Value};
use spiral_core::confidence;
use spiral_core::confidence_gate;
use spiral_core::factory::Target;
use spiral_core::reconcile::{readiness_from_merge_state, PR_OBSERVED};
use spiral_core::review;
use spiral_core::span::{span_id, ts_key, validate_ts, ItemRef, Span, Stage};
use spiral_core::state::{fold_batch, ItemState, ItemView};
use spiral_core::watch::DEPLOY_COMPLETED;
use spiral_store::trace::{AppendStatus, TraceStore};

/// Source label of every GitHub-fact span (ADR-0001 D3).
pub const GH_SOURCE: &str = "github";

/// How many of a repo's newest releases one pass looks at when looking for
/// the release that shipped a merged item; the bound keeps the pass bounded
/// (ADR-0001 D5).
pub const RELEASE_SCAN_LIMIT: usize = 20;

/// How many of a target's newest deploy-workflow runs one pass looks at
/// when folding `deploy_completed` facts (issue #34); the bound keeps the
/// pass bounded (ADR-0001 D5).
pub const DEPLOY_SCAN_LIMIT: usize = 20;

/// The window, in seconds, an ingest pass looks back over for the
/// repo-level facts (issue #35): issues created within the last 30 days
/// become `issue_seen` facts, merged pull requests from the same window
/// can become `revert_merged` facts. The store drops repeats by span id,
/// so the window only bounds the reads, never the facts (ADR-0001 D5).
pub const RECENT_WINDOW_SECS: f64 = 30.0 * 24.0 * 3600.0;

/// The cut, in characters, of an `issue_seen` fact's title and body
/// (issue #35): an issue's text can be long; the fact only needs its
/// references and its shape.
pub const RECENT_TEXT_CHARS: usize = 2000;

/// The outcome of one GitHub ingest pass, in item and span counts (ADR-0001
/// F6). An `errors` count is per failing item, never per failing call, and
/// a nonzero count does not stop the pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestReport {
    /// Items whose fold state made them GitHub candidates (`Building`,
    /// `Verifying`, or `Merged` with `unreleased`).
    pub considered: usize,
    /// Spans appended to the store.
    pub appended: usize,
    /// Spans the store dropped because an equal id was already there.
    pub duplicates: usize,
    /// Items whose GitHub reads did not all succeed.
    pub errors: usize,
}

/// Fold every work item of the store into its [`ItemView`] - the ingest
/// side of the fold (the server has its own reading in `spiral-cli`): the
/// items of `store` in the reader's canonical order, each folded from its
/// spans by the pure `fold` - through the batch fetch's one pass (issue
/// #179): one store query, never one per item.
pub fn views_from_store(store: &TraceStore) -> std::io::Result<Vec<(ItemRef, ItemView)>> {
    let batch = store.read_all_items()?;
    let (mut spans_by_item, _) = batch.into_spans();
    // Operator holds (issue #5965): the daemon/runner fold reads merge the
    // durable operator-hold store over the span fold on every pass, so
    // held items survive restarts, stay listed and stay out of scheduling
    // until the hold is cleared or its snooze expires. Lock-free read that
    // never creates directories; homes without holds are byte-identical
    // to the plain fold.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    let holds = spiral_store::operator_hold_store::load_active_lossy(store.home(), now_ms);
    if !holds.is_empty() {
        for key in holds.keys() {
            if let Ok(item) = ItemRef::parse(key) {
                spans_by_item.entry(item).or_default();
            }
        }
    }
    let folded = fold_batch(&spans_by_item);
    let mut views: Vec<(ItemRef, ItemView)> = folded.into_iter().collect();
    if !holds.is_empty() {
        spiral_core::operator_hold::merge_holds_over_pairs(&mut views, &holds, now_ms);
        views.sort_by(|a, b| a.0.cmp(&b.0));
    }
    Ok(views)
}

/// Run one GitHub ingest pass over `views` (ADR-0001 F6). The `now` stamp
/// is the ingest time, passed in as the house rule goes (ADR-0001 D2); it
/// upper-bounds the release window only - every span is stamped with the
/// GitHub timestamp of its fact (F6), never with `now`. `targets` are the
/// factory's release targets: the ones with a configured deploy workflow
/// get their deploy runs folded into `deploy_completed` facts (issue #34).
/// `trusted_authors` are the factory's write-access users - the review
/// gate's (issue #129) reviewer validation reads them; a gate that is off
/// for the item's target reads nothing here.
#[allow(clippy::too_many_arguments)]
pub fn ingest_github(
    store: &TraceStore,
    gh: &dyn GitHub,
    targets: &[Target],
    trusted_authors: &[String],
    views: &[(ItemRef, ItemView)],
    factory_version: &str,
    flags: Option<&spiral_core::flags::FlagPolicy>,
    confidence_gate: Option<&confidence_gate::ConfidenceGatePolicy>,
    now: &str,
) -> IngestReport {
    let mut report = IngestReport::default();
    for (item, view) in views {
        // Building or Verifying, or ReviewPending behind the human review
        // gate (issue #129), or Merged with unreleased - anything else
        // causes no GitHub calls (issue #16).
        let considered = matches!(
            view.state,
            Some(ItemState::Building) | Some(ItemState::Verifying) | Some(ItemState::ReviewPending)
        ) || view.unreleased;
        if !considered {
            continue;
        }
        report.considered += 1;
        if let Err(e) = ingest_item(
            store,
            gh,
            item,
            view,
            trusted_authors,
            targets,
            factory_version,
            flags,
            confidence_gate,
            now,
            &mut report,
        ) {
            eprintln!("spiral ingest github: {}: {e}", item);
            report.errors += 1;
        }
    }
    for target in targets {
        // The repo-level facts (issue #35): `issue_seen` and `revert_merged`
        // for the repos the factory has work in - a store without items of
        // the repo reads nothing, the same bounded-polling rule the items
        // follow (ADR-0001 D5).
        if watched_repo(&target.repo, views) {
            if let Err(e) = ingest_repo_facts(store, gh, target, factory_version, now, &mut report)
            {
                eprintln!("spiral ingest github: {}: {e}", target.repo);
                report.errors += 1;
            }
        }
        if let Err(e) = ingest_deploys(store, gh, target, factory_version, &mut report) {
            eprintln!("spiral ingest github: {}: {e}", target.repo);
            report.errors += 1;
        }
    }
    report
}

/// True when the store has at least one item of `repo` (the
/// `owner/name` string a target carries) - the gate of the repo-level
/// reads (issue #35).
fn watched_repo(repo_owner_name: &str, views: &[(ItemRef, ItemView)]) -> bool {
    views
        .iter()
        .any(|(item, _)| format!("{}/{}", item.owner, item.repo) == repo_owner_name)
}

/// The repo-level facts of one target (issue #35), in pipeline order -
/// the new issues on the target's own items (`issue_seen`), the items
/// that are open again (`issue_reopened`), and the merged `Revert`-titled
/// pull requests (`revert_merged`, item-less). One target's read error is
/// one counted error, not a stopped pass; the store drops repeats by
/// span id, so a settled fact re-read on the next pass appends nothing.
fn ingest_repo_facts(
    store: &TraceStore,
    gh: &dyn GitHub,
    target: &Target,
    factory_version: &str,
    now: &str,
    report: &mut IngestReport,
) -> Result<(), String> {
    let since = since_of(now);
    let since_key = ordered(&since);
    let issues = gh
        .recent_issues(&target.repo, &since)
        .map_err(|e| format!("recent_issues {}: {e}", target.repo))?;
    let (owner, repo) = match target.repo.split_once('/') {
        Some((owner, repo)) => (owner.to_string(), repo.to_string()),
        None => (String::new(), target.repo.clone()),
    };
    for issue in issues {
        let item = ItemRef {
            owner: owner.clone(),
            repo: repo.clone(),
            issue: issue.number,
        };
        // The new issue's own item (issue #35): created inside the
        // window, its title and body cut to the text budget.
        let new_issue = ordered(&issue.created_at)
            .zip(since_key)
            .is_none_or(|(created, since)| created > since);
        if new_issue {
            emit(
                store,
                report,
                fact_span(
                    &format!(
                        "issue_seen:{}:{}:{}",
                        target.repo, issue.number, issue.created_at
                    ),
                    Some(&issue.created_at),
                    Some(&item),
                    Stage::Intake,
                    "issue_seen",
                    factory_version,
                    vec![
                        ("title", json!(clip_chars(&issue.title, RECENT_TEXT_CHARS))),
                        (
                            "body",
                            json!(clip_chars(
                                issue.body.as_deref().unwrap_or(""),
                                RECENT_TEXT_CHARS
                            )),
                        ),
                    ],
                ),
            )?;
        }
        // An item that has an `issue_closed` span and whose issue reads
        // open again (issue #35): the reopen fact, stamped with the
        // issue's last touch (the close fact behind the reopen). A
        // never-closed item's issue is not a reopen.
        if issue.state == "open"
            && store
                .read_item(&item)
                .spans
                .iter()
                .any(|span| span.kind == "issue_closed")
        {
            let touched = issue.updated_at.clone();
            emit(
                store,
                report,
                fact_span(
                    &format!(
                        "issue_reopened:{}:{}:{}",
                        target.repo, issue.number, touched
                    ),
                    Some(&touched),
                    Some(&item),
                    Stage::Intake,
                    "issue_reopened",
                    factory_version,
                    Vec::new(),
                ),
            )?;
        }
    }
    let prs = gh
        .recent_merged_prs(&target.repo, &since)
        .map_err(|e| format!("recent_merged_prs {}: {e}", target.repo))?;
    for pr in prs {
        // A merged pull request whose title starts with `Revert` folds
        // into the item-less `revert_merged` fact (issue #35).
        let Some(merged_at) = &pr.merged_at else {
            continue;
        };
        if !pr.title.starts_with("Revert") {
            continue;
        }
        emit(
            store,
            report,
            fact_span(
                &format!("revert_merged:{}:{}:{}", target.repo, pr.number, merged_at),
                Some(merged_at),
                None,
                Stage::Merge,
                "revert_merged",
                factory_version,
                vec![
                    ("repo", json!(target.repo)),
                    ("pr", json!(pr.number)),
                    ("title", json!(clip_chars(&pr.title, RECENT_TEXT_CHARS))),
                    (
                        "body",
                        json!(clip_chars(
                            pr.body.as_deref().unwrap_or(""),
                            RECENT_TEXT_CHARS
                        )),
                    ),
                ],
            ),
        )?;
    }
    Ok(())
}

/// Record the pull request's head and mergeability when they differ from
/// the last record (issue #5135). A read without either field records
/// nothing, and so does the host still working out the same head.
fn observe_pr(
    store: &TraceStore,
    report: &mut IngestReport,
    item: &ItemRef,
    repo: &str,
    pr: &PullRequest,
    factory_version: &str,
    now: &str,
) -> Result<(), String> {
    if pr.mergeable.is_none() && pr.merge_state.is_none() {
        return Ok(());
    }
    let open = pr.state == "open";
    let word = match open {
        true => readiness_from_merge_state(pr.mergeable, pr.merge_state.as_deref(), false).word(),
        false => "unknown",
    };
    let spans = store.read_item(item).spans;
    let last = spans
        .iter()
        .rev()
        .find(|span| span.kind == PR_OBSERVED && span.attrs.get("pr") == Some(&json!(pr.number)));
    let settled = match last {
        Some(last) => {
            last.attrs.get("sha") == Some(&json!(pr.head_sha))
                && (last.attrs.get("mergeability") == Some(&json!(word))
                    || (open && word == "unknown"))
        }
        None => !open,
    };
    if settled {
        return Ok(());
    }
    emit(
        store,
        report,
        fact_span(
            &format!(
                "{PR_OBSERVED}:{repo}:{}:{}:{word}:{now}",
                pr.number, pr.head_sha
            ),
            Some(now),
            Some(item),
            Stage::Verify,
            PR_OBSERVED,
            factory_version,
            vec![
                ("pr", json!(pr.number)),
                ("sha", json!(pr.head_sha)),
                ("mergeability", json!(word)),
            ],
        ),
    )
}

/// The first `limit` characters of `text` (issue #35: the cut is
/// characters, not bytes, so a multi-byte text stays well-formed).
fn clip_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// The lower bound of one pass's repo-level reads (issue #35): `now`
/// minus [`RECENT_WINDOW_SECS`], as an RFC 3339 UTC timestamp; empty
/// (the reads stay unfiltered) when `now` itself is not one.
fn since_of(now: &str) -> String {
    spiral_core::scorecard::rfc3339_utc_to_epoch(now)
        .map(|epoch| epoch - RECENT_WINDOW_SECS)
        .and_then(|since| spiral_core::lifecycle::iso(Some(since)))
        .unwrap_or_default()
}

/// The completed deploy runs of one target's workflow (issue #34), folded
/// into `deploy_completed` facts: item-less spans, the tag taken from the
/// run's ref (`refs/tags/<tag>`, or the ref verbatim when it is the tag
/// itself - branches never open a watch window; they carry no
/// `release_published`). A run still going carries no conclusion or
/// completion time and makes no fact. One target's read error is one
/// counted error, not a stopped pass.
fn ingest_deploys(
    store: &TraceStore,
    gh: &dyn GitHub,
    target: &Target,
    factory_version: &str,
    report: &mut IngestReport,
) -> Result<(), String> {
    let Some(workflow) = &target.deploy_workflow else {
        return Ok(());
    };
    let runs = gh
        .workflow_runs(&target.repo, workflow, DEPLOY_SCAN_LIMIT)
        .map_err(|e| format!("workflow_runs {}: {e}", target.repo))?;
    for run in runs {
        // A run that has not finished has no fact yet.
        let (Some(conclusion), Some(completed_at)) = (&run.conclusion, &run.completed_at) else {
            continue;
        };
        let tag = run
            .head_branch
            .strip_prefix("refs/tags/")
            .unwrap_or(&run.head_branch);
        emit(
            store,
            report,
            fact_span(
                &format!(
                    "{}:{}:{}:{}:{conclusion}",
                    DEPLOY_COMPLETED, target.repo, tag, run.head_sha
                ),
                Some(completed_at),
                None,
                Stage::Deploy,
                DEPLOY_COMPLETED,
                factory_version,
                vec![
                    ("repo", json!(target.repo)),
                    ("tag", json!(tag)),
                    ("conclusion", json!(conclusion)),
                ],
            ),
        )?;
    }
    Ok(())
}

/// The facts of one considered item, in pipeline order. Every GitHub read
/// error (and every append failure) turns into the item's one counted
/// error; nothing stops the pass, and the other items still process.
#[allow(clippy::too_many_arguments)]
fn ingest_item(
    store: &TraceStore,
    gh: &dyn GitHub,
    item: &ItemRef,
    view: &ItemView,
    trusted_authors: &[String],
    targets: &[Target],
    factory_version: &str,
    flags: Option<&spiral_core::flags::FlagPolicy>,
    gate_default: Option<&confidence_gate::ConfidenceGatePolicy>,
    now: &str,
    report: &mut IngestReport,
) -> Result<(), String> {
    let repo = format!("{}/{}", item.owner, item.repo);
    let branch = format!("agent/issue-{}", item.issue);

    // -- the source issue, hoisted (issue #172) -----------------------------
    // One read, before any pull-request work: the linkage gate below
    // anchors a closing reference to this very issue, so an unreadable
    // one (deleted, or the read failing the pass's budget) must fail the
    // item with its counted error BEFORE anything is written - the pass
    // never anchors a reference to an issue it could not name. The
    // closed-issue fact later consumes this same read, exactly as before.
    let issue = match gh.issue(&repo, item.issue) {
        Ok(issue) => issue,
        Err(e) => return Err(format!("issue {}: {e}", item.issue)),
    };

    // -- the pull request of the builder's branch --------------------------
    let pr = match gh.pr_for_branch(&repo, &branch) {
        Ok(pr) => pr,
        Err(e) => return Err(format!("pr_for_branch {repo}: {e}")),
    };
    if let Some(pr) = &pr {
        // `pr_opened`: a pull request exists for the branch.
        emit(
            store,
            report,
            fact_span(
                &format!("pr_opened:{repo}:{}", pr.number),
                Some(&pr.created_at),
                Some(item),
                Stage::Verify,
                "pr_opened",
                factory_version,
                vec![("pr", json!(pr.number)), ("sha", json!(pr.head_sha))],
            ),
        )?;

        // What the listing shows of the pull request (issue #5135).
        observe_pr(store, report, item, &repo, pr, factory_version, now)?;

        // -- the linkage enforcement (issue #172) ---------------------------
        // The publish path's gate: what gets merged must close its issue.
        // The gate writes the missing reference itself (`appended`),
        // corrects a misdirected one in place (`corrected`), and lets an
        // already-correct body through untouched (`found`); the audit
        // span records the action and the two body digests, never the
        // bodies. A reference to the work item is written even when the
        // issue already stands closed (handoff 6 - the platform cannot
        // auto-close it twice); the span's `issue_state` carries the
        // closed state as the warning.
        let linkage = spiral_core::linkage::enforce_pr_linkage(
            pr.body.as_deref().unwrap_or_default(),
            item.issue,
        );
        emit(
            store,
            report,
            Some(pr_linkage_span(
                now,
                item,
                factory_version,
                &repo,
                pr.number,
                &issue.state,
                &linkage,
            )),
        )?;
        if linkage.action != spiral_core::linkage::LinkageAction::Found {
            // The bounded retry (issue #172): `LINKAGE_EDIT_ATTEMPTS`
            // real write attempts, no sleep between them - then the item
            // parks with its diagnostic and the error is counted, never
            // silent. Nothing past the gate is read for the item this
            // pass: an unlinked pull request publishes nothing.
            let mut last: Option<String> = None;
            for _ in 0..spiral_core::linkage::LINKAGE_EDIT_ATTEMPTS {
                match gh.edit_pull_request(&repo, pr.number, &linkage.body) {
                    Ok(()) => {
                        last = None;
                        break;
                    }
                    Err(e) => last = Some(e.to_string()),
                }
            }
            if let Some(e) = last {
                let note = format!(
                    "pr-linkage edit for pr {} failed after {} attempts: {e}",
                    pr.number,
                    spiral_core::linkage::LINKAGE_EDIT_ATTEMPTS
                );
                emit(
                    store,
                    report,
                    Some(parked_span(item, &pr.head_sha, &note, now, factory_version)),
                )?;
                return Err(format!("pr_linkage {repo} pr {}: {e}", pr.number));
            }
        }

        // `ci_completed`: every check on the head SHA is completed -
        // `success` when all of them succeeded, `failure` otherwise.
        let checks = match gh.checks(&repo, pr.number) {
            Ok(checks) => checks,
            Err(e) => return Err(format!("checks for pr {}: {e}", pr.number)),
        };
        if let Some(completed_at) = all_checks_completed_at(&checks) {
            let conclusion = overall_conclusion(&checks);
            // The names of the completed checks ride the rollup (issue
            // #211): the evidence the confidence gate's required-check
            // refusal later reads against. The id seed is untouched.
            let names: Vec<String> = checks.iter().map(|check| check.name.clone()).collect();
            emit(
                store,
                report,
                fact_span(
                    &format!("ci_completed:{repo}:{}:{conclusion}", pr.head_sha),
                    Some(&completed_at),
                    Some(item),
                    Stage::Verify,
                    "ci_completed",
                    factory_version,
                    vec![
                        ("pr", json!(pr.number)),
                        ("sha", json!(pr.head_sha)),
                        ("conclusion", json!(conclusion)),
                        ("checks", json!(names)),
                    ],
                ),
            )?;
        }

        // -- the merge-confidence check (issue #211) -------------------------
        // A target (or the factory) that turns the capability past `off`
        // gets one check run per assessed head while the item sits in
        // Verifying: the confidence score, level and component signals of
        // the exact commit (`assess_for_head`, so a green rollup from an
        // abandoned commit never vouches for the pushed head). Once the
        // fold leaves Verifying the pending spinner is left alone (the
        // pitfall: a late write never reopens a settled item). The
        // verdict record rides the trace BEFORE the check-run write, so a
        // crashed or suppressed write still has its handle - and a
        // suppressed write lands as its own `check_write_failed` span,
        // never a silent failure.
        if view.state == Some(ItemState::Verifying) {
            let target_policy = targets
                .iter()
                .find(|target| target.repo == repo)
                .and_then(|target| target.confidence_gate.as_ref());
            let policy =
                confidence_gate::ConfidenceGatePolicy::for_target(target_policy, gate_default)
                    .filter(|policy| policy.mode != confidence_gate::Mode::Off);
            if let Some(policy) = policy {
                // The spans of the pass so far (this pass's appends
                // included): the freshest readings the head has.
                let spans = store.read_item(item).spans;
                let assessment = confidence::assess_for_head(&spans, Some(&pr.head_sha));
                let work_item = format!("{}/{}#{}", item.owner, item.repo, item.issue);
                let external_id = crate::checkrun::confidence_external_id(&work_item, &pr.head_sha);
                emit(
                    store,
                    report,
                    Some(confidence::span_merge_confidence(
                        now,
                        item,
                        factory_version,
                        &pr.head_sha,
                        &assessment,
                        &external_id,
                    )),
                )?;
                // The phase maps the level onto GitHub's vocabulary:
                // high rides, low refuses, medium holds its `neutral`
                // middle, and a trace where neither verifiable signal
                // has spoken yet is neutral too - no spinner held open,
                // no fake red, no fake green.
                let phase = checkrun_phase(&assessment);
                let summary = confidence_summary(&assessment);
                let request = crate::checkrun::Request {
                    repo: &repo,
                    name: policy.check_run_name(),
                    external_id: &external_id,
                    sha: &pr.head_sha,
                    phase,
                    summary: &summary,
                    stale: &[],
                    attempts: crate::checkrun::ATTEMPTS,
                };
                if let Err(e) = crate::checkrun::publish(gh, &request) {
                    // The write was refused or failed: the span is the
                    // visibility (pitfall g - a suppressed check write
                    // is a fact, not a shrug).
                    emit(
                        store,
                        report,
                        Some(confidence::span_check_write_failed(
                            now,
                            item,
                            factory_version,
                            &external_id,
                            request.phase.conclusion().unwrap_or("in_progress"),
                            &e.to_string(),
                        )),
                    )?;
                }
            }
        }

        // -- the feature-flag gate (issue #238) -----------------------------
        // A factory that declares `[flags]` holds its user-facing work
        // behind named flags that default to off. The gate reads the
        // changed paths off the pull request's diff and the declared
        // flags off its body (`Flags: …`); a user-facing diff with no
        // valid declaration parks the run - a `flag_gate_parked` span
        // records it, no `pr_merged` fact follows, and the item never
        // reaches the release (the issue stays open). A gated merge
        // records one `flag_evaluated` companion: the change shipped
        // dark while the flag evaluates off, so merge is not release -
        // the flip is the policy's `enabled` list, the deliberate,
        // auditable edit.
        let flag_answer = flag_gate(gh, item, &repo, pr, flags, factory_version, now)?;
        // The park stands as soon as the gate holds, merged or not: an
        // open, ungated pull request shows its hold before the merge
        // ever lands (the store drops a repeated span, id-stable).
        let (flag_verdict, flag_park) = match flag_answer {
            Some(FlagGateAnswer { outcome, park }) => (Some(outcome), park),
            None => (None, None),
        };
        emit(store, report, flag_park)?;
        // `pr_merged`: the pull request is merged - through the human
        // review gate (issue #129) when the target turns it on, and
        // through the feature-flag gate (issue #238) when the factory
        // declares one. Either gate's refusal changes nothing on
        // GitHub: a hold span (`merge_blocked` / `flag_gate_parked`)
        // records the real merge as held, and a later pass with the
        // gate satisfied records the `pr_merged` fact.
        if let Some(merged_at) = &pr.merged_at {
            // The flag gate speaks first: an ungated user-facing merge
            // is parked (the span above) and never recorded; with no
            // hold the merge folds exactly as before.
            let flag_holds = matches!(&flag_verdict, Some(FlagGateOutcome::Hold));
            if !flag_holds {
                let rules = targets
                    .iter()
                    .find(|target| target.repo == repo)
                    .and_then(|target| review::ReviewRules::for_target(target, trusted_authors));
                // The spans of the pass so far (the gate reads the freshest
                // review state, this pass's appends included). The
                // recorded review facts ride as hints first (issue #204):
                // a negative record (`review_rejected` / `review_dismissed`)
                // a fresher fetched history does not corroborate is stale -
                // reconciled out here, never a veto of an approval the
                // history supports. No snapshot on the trace (or a failed
                // lookup's unknown one) leaves the spans whole.
                let raw_spans = store.read_item(item).spans;
                let (spans, _) = spiral_core::review_history::reconcile_spans(&raw_spans);
                // Issue #146 (merge confidence) + #237 (the merge gate):
                // the gate judges the exact commit - the PR's head must
                // match the SHA the verifier *reviewed* (the newest
                // `verdict` span's SHA; the #146 CI fallback when no
                // verdict exists yet), and the item must not sit parked
                // on an unpublished status write. A diverged head or an
                // unpublished verdict parks the run; the pass re-verifies
                // the new head on a later cycle.
                let merge_sha = Some(pr.head_sha.as_str());
                match review::merge_gate(&spans, item, rules.as_ref(), merge_sha) {
                    review::Verdict::Allow => {
                        // The confidence gate (issue #211) is the last
                        // voice before the merge rides - and only the
                        // `on` mode speaks: a `shadow` or absent gate
                        // folds exactly as before, every pre-#211 merge
                        // untouched. The signals read the exact head
                        // being merged (the head-scoped assessment, the
                        // head's check rollup and the live check names);
                        // the reasons come back in the gate's own stable
                        // order, so a repeated refusal dedupes to one
                        // span. A refusal records NO `pr_merged` fact -
                        // `merge_refused` is the item's record, the fold
                        // parks the item, and a later pass repeats the
                        // record until the signals improve. Never a
                        // blanket merge-on-green: CI alone (weak or
                        // absent) refuses too.
                        let target_policy = targets
                            .iter()
                            .find(|target| target.repo == repo)
                            .and_then(|target| target.confidence_gate.as_ref());
                        let gate_live = confidence_gate::ConfidenceGatePolicy::for_target(
                            target_policy,
                            gate_default,
                        )
                        .filter(|policy| policy.mode == confidence_gate::Mode::On);
                        let refusal = gate_live.map(|policy| {
                            let assessment =
                                confidence::assess_for_head(&spans, Some(&pr.head_sha));
                            let signals = confidence_gate::GateSignals {
                                confidence: &assessment,
                                ci_rollup: assessment.ci.as_deref(),
                                check_names: &check_names(&checks),
                                verifier_pass: assessment
                                    .verifier
                                    .as_deref()
                                    .map(|verdict| verdict == "pass"),
                            };
                            confidence_gate::evaluate(&policy, &signals)
                        });
                        match refusal {
                            Some(confidence_gate::Verdict::Refuse(reasons)) => {
                                emit(
                                    store,
                                    report,
                                    Some(confidence::span_merge_refused(
                                        merged_at,
                                        item,
                                        factory_version,
                                        pr.number,
                                        &pr.head_sha,
                                        &reasons,
                                    )),
                                )?;
                            }
                            _ => {
                                emit(
                                    store,
                                    report,
                                    fact_span(
                                        &format!("pr_merged:{repo}:{}", pr.number),
                                        Some(merged_at),
                                        Some(item),
                                        Stage::Merge,
                                        "pr_merged",
                                        factory_version,
                                        vec![("pr", json!(pr.number)), ("sha", json!(pr.head_sha))],
                                    ),
                                )?;
                                // The gated merge's audit (issue #238): the flag
                                // and the darkness it evaluated at - the record a
                                // deliberate flip later reads against.
                                if let Some(FlagGateOutcome::Audit(
                                    spiral_core::flags::Verdict::Gated { flag, dark },
                                )) = &flag_verdict
                                {
                                    emit(
                                        store,
                                        report,
                                        Some(spiral_core::flags::span_flag_evaluated(
                                            merged_at,
                                            item,
                                            factory_version,
                                            &spiral_core::flags::FlagAudit {
                                                pr: pr.number,
                                                sha: pr.head_sha.clone(),
                                                flag: flag.clone(),
                                                dark: *dark,
                                                auto_flip_minutes: flags
                                                    .and_then(|policy| policy.auto_flip)
                                                    .map(|rule| rule.after_release_minutes),
                                            },
                                        )),
                                    )?;
                                }
                            }
                        }
                    }
                    review::Verdict::Block(reason) => {
                        emit(
                            store,
                            report,
                            Some(review::span_merge_blocked(
                                now,
                                item,
                                factory_version,
                                pr.number,
                                &pr.head_sha,
                                reason,
                            )),
                        )?;
                    }
                }
            }
        }
    }

    // -- the human review gate (issue #129) ----------------------------------
    // A gated target's item whose verification passed opens one review
    // round per head SHA: exactly when no round is open for the SHA yet.
    // The round sits between the passed verification and the merge, and
    // the merge gate above refuses the merge until the assigned reviewer
    // approves the round's token - a merge of a round-less item can never
    // satisfy an approval that does not exist yet.
    if pr.is_some() {
        if let Some(target) = targets.iter().find(|target| target.repo == repo) {
            if let Some(rules) = review::ReviewRules::for_target(target, trusted_authors)
                .filter(|rules| !rules.reviewers.is_empty())
            {
                if let Some(sha) = view.head_sha.as_deref().filter(|sha| !sha.is_empty()) {
                    if view.state == Some(ItemState::Verifying) {
                        // The pass's spans, this pass's appends included.
                        let spans = store.read_item(item).spans;
                        if review::verification_passed(&spans, sha)
                            && !review::round_open_for(&spans, sha)
                        {
                            if let Some(reviewer) = rules.assign_reviewer() {
                                let token = review::round_token(&spans, sha);
                                emit(
                                    store,
                                    report,
                                    Some(review::span_review_requested(
                                        now,
                                        item,
                                        factory_version,
                                        sha,
                                        &reviewer,
                                        &token,
                                    )),
                                )?;
                            }
                        }
                    }
                }
            }
        }
    }

    // -- the closed issue (an independent GitHub fact) ----------------------
    // The read was hoisted to the top (issue #172): an unreadable issue
    // fails the item before any pull-request work; a readable closed one
    // lands its `issue_closed` fact exactly as before.
    if issue.state == "closed" {
        if let Some(closed_at) = &issue.closed_at {
            emit(
                store,
                report,
                fact_span(
                    &format!("issue_closed:{repo}:{}:{closed_at}", item.issue),
                    Some(closed_at),
                    Some(item),
                    Stage::Merge,
                    "issue_closed",
                    factory_version,
                    Vec::<(&str, Value)>::new(),
                ),
            )?;
        }
    }

    // -- the release that shipped the item (Merged and unreleased only) -----
    if view.unreleased {
        if let Some(merge_ts) = latest_pr_merged_ts(store, item) {
            match gh.releases(&repo, RELEASE_SCAN_LIMIT) {
                Ok(releases) => {
                    // The earliest release published in the window (merge,
                    // now] is the one that shipped this item; releases
                    // beyond it belong to the items merged later.
                    let shipped = releases
                        .iter()
                        .filter(|release| in_release_window(&release.published_at, &merge_ts, now))
                        .min_by_key(|release| ordered(&release.published_at));
                    if let Some(release) = shipped {
                        emit(
                            store,
                            report,
                            fact_span(
                                &format!("release_published:{repo}:{}:{}", release.tag, item.issue),
                                Some(&release.published_at),
                                Some(item),
                                Stage::Release,
                                "release_published",
                                factory_version,
                                vec![("tag", json!(release.tag))],
                            ),
                        )?;
                    }
                }
                Err(e) => return Err(format!("releases {repo}: {e}")),
            }
        }
    }

    Ok(())
}

/// The linkage gate's audit span (issue #172): the pass's own action, so
/// the source is `spiral` (`review::SOURCE`) - never `github`, the label
/// of the *facts* this pass reads; a gate decision is not a GitHub fact,
/// and the `github`-source filters must not see it. The timestamp is the
/// ingest time (the write is the pass's own, ADR-0001 D3), the id stable
/// per PR so a later pass with the enforced body appends nothing
/// (ADR-0001 D4 - the first-observed outcome is what the store keeps).
/// The attrs carry the pr, the source issue's state as it stood (a closed
/// issue still gets its reference; the state rides as the warning), the
/// action name and the two body digests - hashes, never the bodies.
fn pr_linkage_span(
    now: &str,
    item: &ItemRef,
    factory_version: &str,
    repo: &str,
    pr: u64,
    issue_state: &str,
    linkage: &spiral_core::linkage::Linkage,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("pr".into(), json!(pr));
    attrs.insert("issue_state".into(), json!(issue_state));
    attrs.insert("action".into(), json!(linkage.action.name()));
    attrs.insert("sha_before".into(), json!(linkage.sha_before));
    attrs.insert("sha_after".into(), json!(linkage.sha_after));
    Span::new(
        span_id(review::SOURCE, &format!("pr_linkage:{repo}:{pr}")),
        now.to_string(),
        Some(item.clone()),
        None,
        Stage::Verify,
        "pr_linkage",
        review::SOURCE,
        factory_version,
        attrs,
    )
}

/// What the flag gate told the merge block (issue #238): `Hold` (the
/// ungated user-facing merge - record no `pr_merged` fact, the park
/// span stands) or `Audit` (the verdict to read at the merge - a
/// `Gated` one appends the darkness record). No policy answers none -
/// the gate is absent, the merge folds as before.
enum FlagGateOutcome {
    Hold,
    Audit(spiral_core::flags::Verdict),
}

/// The gate's answer to one pass (issue #238): what the merge block may
/// do, plus the park span to append - kept beside the outcome so the
/// park stands for an open pull request too, merged or not.
struct FlagGateAnswer {
    outcome: FlagGateOutcome,
    park: Option<Span>,
}

/// The feature-flag gate of one item's pull request (issue #238). With
/// no policy (`flags: None`) the gate is absent - every merge folds
/// exactly as before, the pre-#238 behavior. With a policy the pull
/// request's diff is read (`gh pr diff`'s unified text, the verifier's
/// material), its paths classified against the policy's user paths, and
/// the declared flags read off the pull-request body. An ungated
/// verdict under `require` parks the run - the `flag_gate_parked` span
/// rides back, the caller records no `pr_merged` fact against it - and
/// an ungated verdict under a lax policy only audits (observe before
/// enforce, the ladder the deterministic gates follow). A `Gated`
/// verdict always audits: the merge records with its `flag_evaluated`
/// companion, the darkness record the deliberate flip later reads
/// against.
fn flag_gate(
    gh: &dyn GitHub,
    item: &ItemRef,
    repo: &str,
    pr: &PullRequest,
    flags: Option<&spiral_core::flags::FlagPolicy>,
    factory_version: &str,
    now: &str,
) -> Result<Option<FlagGateAnswer>, String> {
    let Some(policy) = flags else {
        return Ok(None);
    };
    let diff = gh
        .pr_diff(repo, pr.number)
        .map_err(|e| format!("pr_diff {repo}#{}: {e}", pr.number))?;
    let paths = spiral_core::flags::paths_from_diff(&diff);
    let declared = pr
        .body
        .as_deref()
        .map(spiral_core::flags::parse_declared_flags)
        .unwrap_or_default();
    let registry = spiral_core::flags::FlagRegistry::from_policy(policy);
    let verdict = spiral_core::flags::gating_verdict(policy, &registry, &paths, &declared);
    if let spiral_core::flags::Verdict::Ungated { reason, paths } = &verdict {
        if policy.require {
            // One parked span per item, PR and reason (the id is
            // seeded from exactly those, never the time): a re-parked
            // pass appends nothing (the store drops the repeat).
            return Ok(Some(FlagGateAnswer {
                outcome: FlagGateOutcome::Hold,
                park: Some(spiral_core::flags::span_flag_gate_parked(
                    now,
                    item,
                    factory_version,
                    pr.number,
                    &pr.head_sha,
                    *reason,
                    paths,
                )),
            }));
        }
    }
    Ok(Some(FlagGateAnswer {
        outcome: FlagGateOutcome::Audit(verdict),
        park: None,
    }))
}

fn emit(store: &TraceStore, report: &mut IngestReport, span: Option<Span>) -> Result<(), String> {
    let Some(span) = span else {
        return Ok(()); // no usable timestamp: no fact to append
    };
    match store.append(&span) {
        Ok(AppendStatus::Appended) => {
            report.appended += 1;
            Ok(())
        }
        Ok(AppendStatus::Duplicate) => {
            report.duplicates += 1;
            Ok(())
        }
        // The ownership fence (issue #2030): a superseded execution's
        // span is neither appended nor duplicated.
        Ok(AppendStatus::Superseded) => {
            report.duplicates += 1;
            Ok(())
        }
        Err(e) => Err(format!("append span {}: {e}", span.id)),
    }
}

/// One GitHub fact as a v1 span: source `github`, the GitHub timestamp of
/// the fact, the id from `span_id("github", id_seed)` so an unchanged fact
/// is a duplicate on the next pass (ADR-0001 D4). `None` when the
/// timestamp is missing or does not validate - one unusable fact is
/// skipped, never a rejected line in the store.
fn fact_span(
    id_seed: &str,
    ts: Option<&str>,
    item: Option<&ItemRef>,
    stage: Stage,
    kind: &str,
    factory_version: &str,
    attrs: Vec<(&str, Value)>,
) -> Option<Span> {
    let ts = ts?;
    if validate_ts(ts).is_err() {
        return None;
    }
    let mut span_attrs = Map::new();
    for (key, value) in attrs {
        span_attrs.insert(key.to_string(), value);
    }
    Some(Span::new(
        span_id(GH_SOURCE, id_seed),
        ts.to_string(),
        item.cloned(),
        None,
        stage,
        kind,
        GH_SOURCE,
        factory_version,
        span_attrs,
    ))
}

/// The completion timestamp of a pull request's checks: the newest
/// `completed_at` of the checks - but only when the rollup is non-empty,
/// every check is completed, and at least one completion timestamp
/// validates (an empty rollup is a CI that has not spoken yet).
fn all_checks_completed_at(checks: &[Check]) -> Option<String> {
    if checks.is_empty() || !checks.iter().all(|check| check.status == "completed") {
        return None;
    }
    checks
        .iter()
        .filter_map(|check| check.completed_at.as_deref())
        .filter(|ts| ordered(ts).is_some())
        .max_by_key(|ts| ordered(ts).unwrap_or_default())
        .map(str::to_string)
}

/// `success` when every check concluded success, else `failure` (issue #16:
/// `ci_completed` carries the overall conclusion).
fn overall_conclusion(checks: &[Check]) -> &'static str {
    if checks
        .iter()
        .all(|check| check.conclusion.as_deref() == Some("success"))
    {
        "success"
    } else {
        "failure"
    }
}

/// The names of the checks on one head, in rollup order (issue #211) -
/// the signal the confidence gate reads for its required checks.
fn check_names(checks: &[Check]) -> Vec<String> {
    checks.iter().map(|check| check.name.clone()).collect()
}

/// The summary line the merge-confidence check run carries (issue
/// #211): the score, the level and the two verifiable signals it read
/// the CI rollup and the verifier verdict, each honestly `n/a` when
/// it never spoke.
fn confidence_summary(assessment: &confidence::Assessment) -> String {
    let ci = assessment.ci.as_deref().unwrap_or("n/a");
    let verifier = assessment.verifier.as_deref().unwrap_or("n/a");
    if let Some(error) = assessment.error.as_deref() {
        // The null rule (issue #4690): an errored run has no verification
        // score — the summary names the no-data verdict and the error.
        return format!(
            "verification score unavailable - run error: {error} (no data; CI {ci}, verifier {verifier})"
        );
    }
    let score = assessment
        .score
        .map(|value| value.to_string())
        .unwrap_or_else(|| "n/a".to_string());
    format!(
        "merge confidence {score}/100 ({}) - CI {}, verifier {}",
        assessment.level.as_str(),
        ci,
        verifier
    )
}

/// The check-run phase one assessment maps to (issue #211 and the null
/// rule, issue #4690): an errored run's score is no data — the phase is
/// `Neutral`, never a fake green, never a fake red; a trace whose
/// verifiable signals never spoke reads `Neutral` too.
fn checkrun_phase(assessment: &confidence::Assessment) -> crate::checkrun::Phase {
    if assessment.error.is_some() || (assessment.ci.is_none() && assessment.verifier.is_none()) {
        crate::checkrun::Phase::Neutral
    } else {
        match assessment.level {
            confidence::Level::High => crate::checkrun::Phase::Succeeded,
            confidence::Level::Medium => crate::checkrun::Phase::Neutral,
            confidence::Level::Low => crate::checkrun::Phase::Failed,
        }
    }
}

/// The timestamp of the item's newest `pr_merged` span - the item's merge,
/// which the shipping release must be published after. The span exists
/// whenever a fold says `Merged` (the fold only gets there over it).
fn latest_pr_merged_ts(store: &TraceStore, item: &ItemRef) -> Option<String> {
    let trace = store.read_item(item);
    trace
        .spans
        .iter()
        .filter(|span| span.kind == "pr_merged")
        .filter_map(|span| ordered(&span.ts).map(|key| (key, span.ts.clone())))
        .max_by_key(|(key, _)| *key)
        .map(|(_, ts)| ts)
}

/// `published_at` is in the release window: after (or at) the item's merge
/// and, when `now` itself parses, before the ingest time.
fn in_release_window(published_at: &str, merge_ts: &str, now: &str) -> bool {
    let Some(published) = ordered(published_at) else {
        return false;
    };
    let after_merge = ordered(merge_ts).is_none_or(|merge| published >= merge);
    let before_now = ordered(now).is_none_or(|now| published <= now);
    after_merge && before_now
}

/// Chronological sort key of an RFC 3339 UTC timestamp (spiral-core
/// `ts_key`), the comparison every ordering here is built on.
fn ordered(ts: &str) -> Option<(u64, u64, u64, u64, u64, u64, u64)> {
    ts_key(ts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{Check, FakeGitHub, GhError, Issue, PullRequest, Release, Run};
    use spiral_core::span::ItemRef;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Ingest time of the test passes - deliberately far away from every
    /// GitHub timestamp, so any span stamped with it would be obvious.
    const NOW: &str = "2027-01-01T00:00:00Z";
    const FACTORY: &str = "testfactory";

    /// A temporary store home, unique per construction (process id +
    /// counter), removed on drop - even when the test body panics.
    struct TempHome {
        path: PathBuf,
    }

    impl TempHome {
        fn new(label: &str) -> TempHome {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "spiral-ingest-github-test-{}-{}-{label}-{id}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0),
            ));
            TempHome { path }
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// A fresh store in a fresh home.
    fn open_store(home: &TempHome) -> TraceStore {
        TraceStore::open(home.path.clone()).expect("the store opens")
    }

    /// A work item reference from its canonical string.
    fn item(text: &str) -> ItemRef {
        ItemRef::parse(text).expect("a valid item ref")
    }

    /// One synthetic span appended straight to the store, so a test can
    /// place an item in any fold state before the GitHub pass runs. The
    /// stage is irrelevant to the fold; `Run` keeps the seed neutral.
    fn seed(store: &TraceStore, item: &ItemRef, kind: &str, ts: &str, attrs: &[(&str, Value)]) {
        let mut map = Map::new();
        for (key, value) in attrs {
            map.insert((*key).to_string(), value.clone());
        }
        let span = Span::new(
            span_id("test", &format!("{item}/{kind}/{ts}")),
            ts.to_string(),
            Some(item.clone()),
            None,
            Stage::Run,
            kind,
            "daemon",
            FACTORY,
            map,
        );
        store.append(&span).expect("the seed appends");
    }

    /// The pass's input: every item of the store, freshly folded.
    fn views(store: &TraceStore) -> Vec<(ItemRef, ItemView)> {
        views_from_store(store).expect("the items fold")
    }

    /// The `github`-source spans of one item currently in the store.
    fn github_spans(store: &TraceStore, item: &ItemRef) -> Vec<Span> {
        store
            .read_item(item)
            .spans
            .into_iter()
            .filter(|span| span.source == GH_SOURCE)
            .collect()
    }

    fn attr<'a>(span: &'a Span, key: &str) -> Option<&'a Value> {
        span.attrs.get(key)
    }

    #[test]
    fn a_pull_request_is_observed_again_only_when_it_reads_differently() -> Result<(), String> {
        let home = TempHome::new("observed");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        let mut report = IngestReport::default();
        let mut pr = PullRequest::open(5, "a1", "2026-12-10T10:00:00Z");
        let mut read = |pr: &PullRequest, now: &str| {
            observe_pr(&store, &mut report, &it, "octo/sp", pr, FACTORY, now)
        };
        // A read that says nothing about mergeability records nothing.
        read(&pr, "2026-12-11T00:00:00Z")?;
        assert!(store.read_item(&it).spans.is_empty());
        (pr.mergeable, pr.merge_state) = (Some(true), Some("clean".into()));
        read(&pr, "2026-12-11T01:00:00Z")?;
        read(&pr, "2026-12-11T02:00:00Z")?;
        // The host still working out the same head is not news.
        (pr.mergeable, pr.merge_state) = (None, Some("unknown".into()));
        read(&pr, "2026-12-11T03:00:00Z")?;
        // A new head it has not judged is: the old answer does not carry.
        pr.head_sha = "b2".into();
        read(&pr, "2026-12-11T04:00:00Z")?;
        (pr.mergeable, pr.merge_state) = (Some(true), Some("behind".into()));
        read(&pr, "2026-12-11T05:00:00Z")?;
        pr.state = "closed".into();
        read(&pr, "2026-12-11T06:00:00Z")?;
        let seen: Vec<String> = store
            .read_item(&it)
            .spans
            .iter()
            .map(|span| format!("{} {}", span.attrs["sha"], span.attrs["mergeability"]))
            .collect();
        assert_eq!(
            seen,
            [
                r#""a1" "ready""#,
                r#""b2" "unknown""#,
                r#""b2" "behind""#,
                r#""b2" "unknown""#
            ]
        );
        Ok(())
    }

    #[test]
    fn a_building_item_ingests_the_verify_facts() {
        let home = TempHome::new("building");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);

        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-7",
                PullRequest::open(5, "abc123", "2026-12-10T10:00:00Z"),
            )
            .with_checks(
                "octo/sp",
                5,
                vec![
                    Check::completed("checks (full)", "success", "2026-12-10T10:30:00Z"),
                    Check::completed("guard", "success", "2026-12-10T10:31:40Z"),
                ],
            );
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(report.considered, 1);
        assert_eq!(
            report.appended, 3,
            "pr_opened, the linkage audit, ci_completed (issue #172)"
        );
        assert_eq!(report.duplicates, 0);
        assert_eq!(report.errors, 0);

        let spans = github_spans(&store, &it);
        assert_eq!(spans.len(), 2);
        // `pr_opened`: the spec id, the GitHub timestamp (not `NOW`), the
        // verify stage, the pr/sha attrs.
        let opened = &spans[0];
        assert_eq!(opened.id, span_id("github", "pr_opened:octo/sp:5"));
        assert_eq!(opened.ts, "2026-12-10T10:00:00Z");
        assert_eq!(opened.stage, Stage::Verify);
        assert_eq!(opened.kind, "pr_opened");
        assert_eq!(opened.item.as_ref(), Some(&it));
        assert_eq!(attr(opened, "pr"), Some(&json!(5)));
        assert_eq!(attr(opened, "sha"), Some(&json!("abc123")));
        // `ci_completed`: stamped with the newest completion timestamp.
        let ci = &spans[1];
        assert_eq!(
            ci.id,
            span_id("github", "ci_completed:octo/sp:abc123:success")
        );
        assert_eq!(ci.ts, "2026-12-10T10:31:40Z");
        assert_eq!(ci.stage, Stage::Verify);
        assert_eq!(attr(ci, "pr"), Some(&json!(5)));
        assert_eq!(attr(ci, "sha"), Some(&json!("abc123")));
        assert_eq!(attr(ci, "conclusion"), Some(&json!("success")));
        // No span is stamped with the ingest time.
        assert!(spans.iter().all(|span| span.ts != NOW));
    }

    #[test]
    fn a_second_pass_re_appends_nothing() {
        let home = TempHome::new("second-pass");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);

        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-7",
                PullRequest::open(5, "abc123", "2026-12-10T10:00:00Z"),
            )
            .with_checks(
                "octo/sp",
                5,
                vec![Check::completed("ci", "success", "2026-12-10T10:30:00Z")],
            );

        let first = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(
            first.appended, 3,
            "pr_opened, the linkage audit, ci_completed"
        );

        // The first pass's `pr_opened` fold moved the item to `Verifying`
        // - still considered, and every fact is now a store duplicate.
        let second = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(second.considered, 1);
        assert_eq!(second.appended, 0);
        assert_eq!(
            second.duplicates, 3,
            "the facts and the linkage audit (a fixed body) dedupe"
        );
        assert_eq!(second.errors, 0);
        assert_eq!(github_spans(&store, &it).len(), 2, "no lines added");
        assert_eq!(linkage_spans(&store, &it).len(), 1, "the audit sits once");
    }

    // ------------------------------------------------------- the publish
    // ------------------------------------------------- path's link (#172)

    /// A PR reference for the linkage tests: the agent's body rides `titled`
    /// on top of the open-PR shape the other tests use.
    fn pr_open_with_body(number: u64, body: &str) -> PullRequest {
        PullRequest::open(number, "abc123", "2026-12-10T10:00:00Z")
            .titled("[issue] the change", body)
    }

    /// Regression test for pitfall 1 (the agent omits the reference): the
    /// gate writes the missing `Closes #N` itself, records `appended`,
    /// and the audit span carries the two body digests - never the bodies.
    #[test]
    fn the_gate_appends_the_reference_the_agent_left_out() {
        let home = TempHome::new("linkage-append");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);

        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-7",
            pr_open_with_body(5, "Ship the ingest gate.\n\n- adds the span"),
        );
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(report.errors, 0);
        let edits = gh.pr_edits();
        assert_eq!(edits.len(), 1, "the gate wrote the body once");
        assert_eq!(
            edits[0].body,
            "Ship the ingest gate.\n\n- adds the span\n\nCloses #7"
        );
        assert_eq!(edits[0].repo, "octo/sp");
        assert_eq!(edits[0].pr, 5);
        // The stored truth reads back enforced, exactly as GitHub would.
        let reread = gh.pr("octo/sp", 5).expect("the reread").expect("present");
        assert_eq!(
            reread.body.as_deref(),
            Some("Ship the ingest gate.\n\n- adds the span\n\nCloses #7"),
        );
        let linkage = &linkage_spans(&store, &it)[0];
        assert_eq!(linkage.id, span_id("spiral", "pr_linkage:octo/sp:5"));
        assert_eq!(linkage.ts, NOW, "the gate's action is pass-stamped");
        assert_eq!(linkage.stage, Stage::Verify);
        assert_eq!(
            attr(linkage, "action"),
            Some(&json!("appended")),
            "the body arrived without its reference"
        );
        assert_eq!(
            attr(linkage, "issue_state"),
            Some(&json!("open")),
            "the issue the pass could name is open"
        );
        assert_ne!(
            attr(linkage, "sha_before"),
            attr(linkage, "sha_after"),
            "the digests moved with the write"
        );
    }

    /// Regression test for pitfall 2 (duplicate reference): a body that
    /// already carries the correct closing reference is never rewritten -
    /// no write goes out, and the audit span records `found`.
    #[test]
    fn the_gate_never_duplicates_a_correct_reference() {
        let home = TempHome::new("linkage-found");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);

        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-7",
            pr_open_with_body(5, "Ship the ingest gate.\n\nCloses #7"),
        );
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(report.errors, 0);
        assert!(
            gh.pr_edits().is_empty(),
            "a linked body needs no write at all"
        );
        assert_eq!(gh.calls(), 3, "the issue, the branch's PR, the checks");
        let linkage = &linkage_spans(&store, &it)[0];
        assert_eq!(attr(linkage, "action"), Some(&json!("found")));
        assert_eq!(
            attr(linkage, "sha_before"),
            attr(linkage, "sha_after"),
            "the agent's body was already right"
        );
    }

    /// Regression test for pitfall 3 (wrong issue number): a reference
    /// naming another issue is corrected in place - the keyword and the
    /// rest of the body stand, only the number changes - and the audit
    /// records `corrected`.
    #[test]
    fn the_gate_corrects_a_reference_to_the_wrong_issue() {
        let home = TempHome::new("linkage-correct");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);

        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-7",
            pr_open_with_body(5, "Ship the ingest gate.\n\nfixes #99, refs #7"),
        );
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(report.errors, 0);
        let edits = gh.pr_edits();
        assert_eq!(edits.len(), 1, "the gate rewrote the misdirected body");
        assert_eq!(edits[0].body, "Ship the ingest gate.\n\nfixes #7, refs #7");
        let linkage = &linkage_spans(&store, &it)[0];
        assert_eq!(attr(linkage, "action"), Some(&json!("corrected")));
    }

    /// Regression test for pitfall 4 (silent failure): a body write that
    /// fails through the whole bounded retry parks the item with the
    /// diagnostic `parked` span and the counted error - and nothing past
    /// the gate is read for it (no ci fact, never a merge).
    #[test]
    fn a_linkage_write_failure_parks_the_item_with_its_diagnostic() {
        let home = TempHome::new("linkage-park");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);

        let flaw = GhError::Failed {
            stderr: "API rate limit exceeded".into(),
        };
        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-7",
                pr_open_with_body(5, "Ship the ingest gate."),
            )
            .with_checks(
                "octo/sp",
                5,
                vec![Check::completed("ci", "success", "2026-12-10T10:30:00Z")],
            )
            .with_pr_edit_failures(
                "octo/sp",
                5,
                vec![Some(flaw.clone()), Some(flaw.clone()), Some(flaw)],
            );
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(report.errors, 1, "the failed item is counted, not silent");
        assert_eq!(
            report.appended, 3,
            "pr_opened, the linkage audit, the park span"
        );
        // The diagnostic: the `parked` span, with what failed in the note.
        let parked = store
            .read_item(&it)
            .spans
            .into_iter()
            .find(|span| span.kind == "parked")
            .expect("the diagnostic park exists");
        assert_eq!(parked.stage, Stage::Verify);
        assert_eq!(
            parked.id,
            span_id("spiral", "parked:park:octo/sp#7"),
            "the executor park's own id, so a repeat pass dedupes"
        );
        let note = attr(&parked, "note").and_then(Value::as_str).expect("note");
        assert!(
            note.contains("pr-linkage edit for pr 5 failed after 3 attempts"),
            "{note}"
        );
        assert!(note.contains("API rate limit exceeded"), "{note}");
        // Nothing past the gate: the ci fact waits for a linked body.
        assert!(
            store
                .read_item(&it)
                .spans
                .iter()
                .all(|span| span.kind != "ci_completed"),
            "the unlinked pull request publishes nothing"
        );

        // A failure the bounded retry gets through: two failing answers
        // and the third attempt lands - no error, no park, one write.
        let home2 = TempHome::new("linkage-retry");
        let st = open_store(&home2);
        let other = item("octo/sp#8");
        seed(&st, &other, "run_started", "2026-12-10T09:00:00Z", &[]);
        let retry = GhError::Failed {
            stderr: "flaky".into(),
        };
        let gh = FakeGitHub::new()
            .with_pr("octo/sp", "agent/issue-8", pr_open_with_body(6, "Ship it."))
            .with_pr_edit_failures("octo/sp", 6, vec![Some(retry.clone()), Some(retry)]);
        let report = ingest_github(&st, &gh, &[], &[], &views(&st), FACTORY, None, None, NOW);
        assert_eq!(report.errors, 0, "the bounded retry got through");
        assert_eq!(gh.pr_edits().len(), 1, "the write landed once, not per try");
        assert!(
            st.read_item(&other)
                .spans
                .iter()
                .all(|span| span.kind != "parked"),
            "a retried-through write never parks"
        );
    }

    /// Regression test for pitfall 5 (issue already closed): the gate
    /// still writes the reference and records no error - the platform
    /// simply does not auto-close a closed issue - and the span carries
    /// the closed state as the warning.
    #[test]
    fn a_closed_issue_still_gets_its_reference_without_an_error() {
        let home = TempHome::new("linkage-closed");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);

        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-7",
                pr_open_with_body(5, "Ship the ingest gate."),
            )
            .with_issue(
                "octo/sp",
                7,
                Issue::closed("the work", "octo", "2026-12-10T09:30:00Z"),
            );
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(report.errors, 0, "a closed issue is no failure");
        let edits = gh.pr_edits();
        assert_eq!(
            edits.len(),
            1,
            "the reference is still appended (the handoff's read)"
        );
        assert!(edits[0].body.ends_with("\n\nCloses #7"));
        let linkage = &linkage_spans(&store, &it)[0];
        assert_eq!(
            attr(linkage, "issue_state"),
            Some(&json!("closed")),
            "the closed state rides the span as the warning"
        );
        // The closed issue's own fact keeps its place in the fold.
        assert!(
            github_spans(&store, &it)
                .iter()
                .any(|span| span.kind == "issue_closed"),
            "the issue_closed fact is recorded as before"
        );
    }

    #[test]
    fn a_merged_unreleased_item_ingests_merge_and_release_facts() {
        let home = TempHome::new("merged");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        // The item's fold state: Merged (with the merge timestamp), and
        // nothing released after - `unreleased`.
        seed(&store, &it, "pr_merged", "2026-12-10T11:00:00Z", &[]);

        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-16",
                PullRequest::merged(21, "dd01", "2026-12-10T10:55:00Z", "2026-12-10T11:00:00Z"),
            )
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            )
            .with_issue(
                "octo/sp",
                16,
                Issue::closed(
                    "[ADR-0001 F6] title",
                    "masoudghanbarii",
                    "2026-12-10T11:20:00Z",
                ),
            )
            .with_releases(
                "octo/sp",
                vec![
                    Release::new("v0.1.1", "2026-12-10T12:00:00Z", Some("dd01".into())),
                    // Published before the merge: not this item's release.
                    Release::new("v0.1.0", "2026-12-09T09:00:00Z", None),
                ],
            );
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(report.considered, 1);
        assert_eq!(
            report.appended, 6,
            "pr_opened, the linkage audit, ci_completed, pr_merged, issue_closed, release_published"
        );
        assert_eq!(report.errors, 0);

        let spans = github_spans(&store, &it);
        assert_eq!(spans.len(), 5);
        // `pr_merged`: merge stage, pr/sha attrs, the merge timestamp.
        let merged = &spans[2];
        assert_eq!(merged.id, span_id("github", "pr_merged:octo/sp:21"));
        assert_eq!(merged.stage, Stage::Merge);
        assert_eq!(merged.ts, "2026-12-10T11:00:00Z");
        assert_eq!(attr(merged, "pr"), Some(&json!(21)));
        assert_eq!(attr(merged, "sha"), Some(&json!("dd01")));
        // `issue_closed`: merge stage, no attrs, the closed timestamp.
        let closed = &spans[3];
        assert_eq!(
            closed.id,
            span_id("github", "issue_closed:octo/sp:16:2026-12-10T11:20:00Z")
        );
        assert_eq!(closed.stage, Stage::Merge);
        assert_eq!(closed.ts, "2026-12-10T11:20:00Z");
        assert!(closed.attrs.is_empty(), "issue_closed carries no attrs");
        // `release_published`: release stage, the tag attr, the shipping
        // release of the window (merge, now].
        let release = &spans[4];
        assert_eq!(
            release.id,
            span_id("github", "release_published:octo/sp:v0.1.1:16")
        );
        assert_eq!(release.stage, Stage::Release);
        assert_eq!(release.ts, "2026-12-10T12:00:00Z");
        assert_eq!(attr(release, "tag"), Some(&json!("v0.1.1")));
    }

    // ---------------------------------------- the merge-confidence check

    /// The confidence-gate target: the policy handed in, the rest of
    /// the target defaults (issue #211).
    fn confidence_target(policy: confidence_gate::ConfidenceGatePolicy) -> Target {
        Target {
            attachment_policy: None,
            plugins: Vec::new(),
            identity: None,
            agent: None,
            repo: String::from("octo/sp"),
            default_branch: String::from("master"),
            max_diff_lines: None,
            release: String::from("tag"),
            cd: false,
            soak_paths: Vec::new(),
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            human_review: false,
            reviewers: vec![],
            confidence_gate: Some(policy),
            runner: None,
            line_automation_id: None,
        }
    }

    /// The shadow gate: report the confidence, never block a merge.
    fn shadow_gate() -> confidence_gate::ConfidenceGatePolicy {
        confidence_gate::ConfidenceGatePolicy {
            mode: confidence_gate::Mode::Shadow,
            ..Default::default()
        }
    }

    /// The item's confidence spans (issue #211) - the three `spiral`-sourced
    /// kinds the confidence pass writes, by kind (the source alone is
    /// shared with every `spiral` span now: the review rounds, the flag
    /// kinds, the linkage audit of issue #172).
    fn confidence_spans(store: &TraceStore, item: &ItemRef) -> Vec<Span> {
        use confidence::{CHECK_WRITE_FAILED, MERGE_CONFIDENCE, MERGE_REFUSED, SOURCE};
        store
            .read_item(item)
            .spans
            .into_iter()
            .filter(|span| {
                span.source == SOURCE
                    && matches!(
                        span.kind.as_str(),
                        MERGE_CONFIDENCE | MERGE_REFUSED | CHECK_WRITE_FAILED
                    )
            })
            .collect()
    }

    #[test]
    fn a_verifying_item_publishes_its_confidence_check() {
        let home = TempHome::new("confidence-verifying");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        // Verifying: the pull request is open, CI has spoken green, the
        // verifier has not yet.
        seed(
            &store,
            &it,
            "pr_opened",
            "2026-12-10T11:00:00Z",
            &[("pr", json!(21)), ("sha", json!("dd01"))],
        );
        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-16",
                PullRequest::open(21, "dd01", "2026-12-10T10:55:00Z"),
            )
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            );
        let report = ingest_github(
            &store,
            &gh,
            &[confidence_target(shadow_gate())],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);

        // The `ci_completed` rollup now carries the check names (issue
        // #211: the evidence the gate's required-check refusal reads).
        let ci = github_spans(&store, &it)
            .into_iter()
            .find(|span| span.kind == "ci_completed")
            .expect("the rollup");
        assert_eq!(attr(&ci, "checks"), Some(&json!(["checks"])));

        // The verdict record rode the trace before the check-run write:
        // score 70 (green CI 45 + clean history 25), level `high`, risk
        // 10 for the still-silent verifier - one span, source `spiral`,
        // merge stage, sha/stamped to the exact head.
        let verdicts = confidence_spans(&store, &it);
        assert_eq!(verdicts.len(), 1);
        let verdict = &verdicts[0];
        assert_eq!(verdict.kind, confidence::MERGE_CONFIDENCE);
        assert_eq!(verdict.stage, Stage::Merge);
        assert_eq!(
            verdict.id,
            span_id(confidence::SOURCE, "merge_confidence:octo/sp#16:dd01:70:10")
        );
        assert_eq!(verdict.ts, NOW, "our own record stamps the ingest time");
        assert_eq!(attr(verdict, "sha"), Some(&json!("dd01")));
        assert_eq!(attr(verdict, "score"), Some(&json!(70)));
        assert_eq!(attr(verdict, "level"), Some(&json!("high")));
        assert_eq!(attr(verdict, "risk"), Some(&json!(10)));
        assert_eq!(
            attr(verdict, "external_id"),
            Some(&json!("spiral:octo/sp#16:merge:dd01"))
        );

        // The check run: the default name, the stable per-commit
        // external id, and the phase the level maps to - `success`.
        let calls = gh.check_run_calls();
        let create = calls
            .iter()
            .find(|call| call.call == "create")
            .expect("the create lands");
        assert_eq!(create.name, "spiral/merge-confidence");
        assert_eq!(create.external_id, "spiral:octo/sp#16:merge:dd01");
        assert_eq!(create.sha, "dd01");
        assert_eq!(create.result, "success", "high confidence rides");
    }

    #[test]
    fn a_head_with_no_signals_yet_is_reported_neutral() {
        let home = TempHome::new("confidence-neutral");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        // Verifying with an empty check rollup: neither verifiable
        // signal has spoken. The check concludes `neutral` - no fake
        // red, no spinner held open over the head.
        seed(
            &store,
            &it,
            "pr_opened",
            "2026-12-10T11:00:00Z",
            &[("pr", json!(21)), ("sha", json!("dd01"))],
        );
        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-16",
            PullRequest::open(21, "dd01", "2026-12-10T10:55:00Z"),
        );
        ingest_github(
            &store,
            &gh,
            &[confidence_target(shadow_gate())],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        let create = gh
            .check_run_calls()
            .into_iter()
            .find(|call| call.call == "create")
            .expect("the create lands");
        assert_eq!(create.result, "neutral", "no signal is not a failure");
        // The span is honest about the level: without readings the
        // score folds low - the phase, not it, holds the middle.
        let verdicts = confidence_spans(&store, &it);
        assert_eq!(verdicts.len(), 1);
        assert_eq!(attr(&verdicts[0], "level"), Some(&json!("low")));
    }

    #[test]
    fn once_the_item_leaves_verifying_no_check_write_happens() {
        let home = TempHome::new("confidence-late");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        // `pr_opened` then a run record: the fold reads Building - a
        // re-build mid-flight. The confidence reporting is a
        // Verifying-phase capability (pitfall h): the pass writes no
        // check run and records no verdict, and a late pending never
        // reopens a settled item.
        seed(
            &store,
            &it,
            "pr_opened",
            "2026-12-10T11:00:00Z",
            &[("pr", json!(21)), ("sha", json!("dd01"))],
        );
        seed(&store, &it, "run_started", "2026-12-10T11:30:00Z", &[]);
        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-16",
            PullRequest::open(21, "dd01", "2026-12-10T10:55:00Z"),
        );
        let report = ingest_github(
            &store,
            &gh,
            &[confidence_target(shadow_gate())],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        assert!(
            confidence_spans(&store, &it).is_empty(),
            "no verdict while Building"
        );
        assert!(
            gh.check_run_calls().is_empty(),
            "no check-run call while Building"
        );
    }

    #[test]
    fn a_suppressed_confidence_write_is_a_visible_fact() {
        let home = TempHome::new("confidence-suppressed");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        seed(
            &store,
            &it,
            "pr_opened",
            "2026-12-10T11:00:00Z",
            &[("pr", json!(21)), ("sha", json!("dd01"))],
        );
        // The verifier's token holds no check-run permission: every
        // write is refused. The publisher's bounded retries exhaust and
        // the error surfaces - as the item's own `check_write_failed`
        // span (pitfall g), never as a silent shrug.
        let flaw = || crate::github::GhError::Failed {
            stderr: String::from("HTTP 403: Resource not accessible by integration"),
        };
        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-16",
                PullRequest::open(21, "dd01", "2026-12-10T10:55:00Z"),
            )
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            )
            .with_check_run_failures(vec![flaw(), flaw(), flaw(), flaw(), flaw()]);
        let report = ingest_github(
            &store,
            &gh,
            &[confidence_target(shadow_gate())],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(
            report.errors, 0,
            "the suppression is recorded, not an error"
        );
        let spans = confidence_spans(&store, &it);
        let failures: Vec<&Span> = spans
            .iter()
            .filter(|span| span.kind == confidence::CHECK_WRITE_FAILED)
            .collect();
        assert_eq!(failures.len(), 1);
        let failure = failures[0];
        assert_eq!(
            attr(failure, "external_id"),
            Some(&json!("spiral:octo/sp#16:merge:dd01"))
        );
        assert_eq!(attr(failure, "phase"), Some(&json!("success")));
        assert!(
            attr(failure, "reason")
                .and_then(Value::as_str)
                .is_some_and(|reason| reason.contains("403")),
            "the reason names the refusal"
        );
    }

    /// The merged pull request of a confident item: CI green on the
    /// head, the verifier's pass verdict recorded on it. The item's
    /// fold rests on `pr_opened` (Verifying) - the `pr_merged` fact is
    /// the pass's own emission, the thing under test.
    fn confident_merged(store: &TraceStore, it: &ItemRef) -> FakeGitHub {
        seed(
            store,
            it,
            "pr_opened",
            "2026-12-10T11:00:00Z",
            &[("pr", json!(21)), ("sha", json!("dd01"))],
        );
        seed(
            store,
            it,
            "verdict",
            "2026-12-10T10:52:00Z",
            &[("overall", json!("pass")), ("sha", json!("dd01"))],
        );
        FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-16",
                PullRequest::merged(21, "dd01", "2026-12-10T10:55:00Z", "2026-12-10T11:00:00Z"),
            )
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            )
    }

    #[test]
    fn the_live_gate_allows_a_strong_merge() {
        let home = TempHome::new("gate-on-allow");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        let gh = confident_merged(&store, &it);
        // Every signal on: score 100 (green CI 45 + verifier 30 +
        // history 25), risk 0. The gate folds `pr_merged` as any other
        // merge did.
        let policy = confidence_gate::ConfidenceGatePolicy {
            mode: confidence_gate::Mode::On,
            min_confidence: Some(70),
            required_checks: vec![String::from("checks")],
            require_verifier: true,
            risk_ceiling: Some(20),
            ..Default::default()
        };
        let report = ingest_github(
            &store,
            &gh,
            &[confidence_target(policy)],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        let spans = github_spans(&store, &it);
        assert!(
            spans.iter().any(|span| span.kind == "pr_merged"),
            "a strong merge records the fact"
        );
        assert!(
            !confidence_spans(&store, &it)
                .iter()
                .any(|span| span.kind == confidence::MERGE_REFUSED),
            "no refusal stands"
        );
    }

    #[test]
    fn the_live_gate_refuses_a_weak_merge_as_a_fact() {
        let home = TempHome::new("gate-on-refuse");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        // Merged on GitHub, weak on the trace: the verifier's verdict
        // is a fail (a spent retry), CI green, the item's fold rests on
        // `pr_opened` (Verifying) - the pass must judge the fresh
        // merged_at and refuse.
        seed(
            &store,
            &it,
            "pr_opened",
            "2026-12-10T11:00:00Z",
            &[("pr", json!(21)), ("sha", json!("dd01"))],
        );
        seed(
            &store,
            &it,
            "verdict",
            "2026-12-10T10:52:00Z",
            &[("overall", json!("fail")), ("sha", json!("dd01"))],
        );
        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-16",
                PullRequest::merged(21, "dd01", "2026-12-10T10:55:00Z", "2026-12-10T11:00:00Z"),
            )
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            );
        let policy = confidence_gate::ConfidenceGatePolicy {
            mode: confidence_gate::Mode::On,
            min_confidence: Some(70),
            ..Default::default()
        };
        let report = ingest_github(
            &store,
            &gh,
            &[confidence_target(policy)],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);

        // No `pr_merged` fact - the refusal is the item's record: the
        // reasons in the gate's own order, the id stable over the same
        // verdict, so a repeated pass dedupes.
        assert!(
            !github_spans(&store, &it)
                .iter()
                .any(|span| span.kind == "pr_merged"),
            "a refused merge records no merge fact"
        );
        let refusal_store = confidence_spans(&store, &it);
        let refusals: Vec<&Span> = refusal_store
            .iter()
            .filter(|span| span.kind == confidence::MERGE_REFUSED)
            .collect();
        assert_eq!(refusals.len(), 1);
        let refusal = refusals[0];
        assert_eq!(
            refusal.id,
            span_id(
                confidence::SOURCE,
                "merge_refused:octo/sp#16:21:confidence_below_threshold"
            )
        );
        assert_eq!(refusal.stage, Stage::Merge);
        assert_eq!(refusal.ts, "2026-12-10T11:00:00Z", "GitHub's merge time");
        assert_eq!(
            attr(refusal, "reasons"),
            Some(&json!(["confidence_below_threshold"]))
        );

        // And the fold parks the item: the refusal view holds it out of
        // the merged ride until the signals improve.
        let (_, view) = views(&store)
            .into_iter()
            .find(|(item, _)| item == &it)
            .expect("the item folds");
        assert_eq!(view.state, Some(ItemState::Parked));
        assert_eq!(
            view.merge_refusal_reasons,
            vec!["confidence_below_threshold"]
        );
    }

    #[test]
    fn a_shadow_gate_reports_but_never_refuses() {
        let home = TempHome::new("gate-shadow");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        let gh = confident_merged(&store, &it);
        // The identical weak verdict under `shadow`: the merge folds
        // exactly as before - the promotion window never blocks.
        let report = ingest_github(
            &store,
            &gh,
            &[confidence_target(shadow_gate())],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        let spans = github_spans(&store, &it);
        assert!(
            spans.iter().any(|span| span.kind == "pr_merged"),
            "shadow reports, never gates"
        );
        assert!(
            !confidence_spans(&store, &it)
                .iter()
                .any(|span| span.kind == confidence::MERGE_REFUSED),
            "shadow refuses nothing"
        );
    }

    #[test]
    fn an_off_or_absent_gate_changes_nothing() {
        let home = TempHome::new("gate-off");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        // `off` (a policy present but off) and no policy at all: no
        // confidence span, no check-run call, the merge as before.
        let gh = confident_merged(&store, &it);
        let off = confidence_gate::ConfidenceGatePolicy {
            mode: confidence_gate::Mode::Off,
            ..Default::default()
        };
        let report = ingest_github(
            &store,
            &gh,
            &[confidence_target(off)],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        assert!(confidence_spans(&store, &it).is_empty());
        assert!(gh.check_run_calls().is_empty());
        assert!(
            github_spans(&store, &it)
                .iter()
                .any(|span| span.kind == "pr_merged"),
            "the merge folds untouched"
        );

        // No policy on the target, none factory-wide: pre-#211 folds.
        let home = TempHome::new("gate-absent");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        let gh = confident_merged(&store, &it);
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        assert!(confidence_spans(&store, &it).is_empty());
        assert!(github_spans(&store, &it)
            .iter()
            .any(|span| span.kind == "pr_merged"));
    }

    // -------------------------------------------- the feature-flag gate

    /// The merged pull request of a user-facing change plus the diff
    /// that names it: `rust/**` under the test policy.
    fn flag_diff() -> String {
        "diff --git a/rust/crates/spiral-core/src/app.rs \
         b/rust/crates/spiral-core/src/app.rs\n--- a/rust/app.rs\n+++ \
         b/rust/app.rs\n@@ -1 +1 @@\n-old\n+new\n"
            .to_string()
    }

    /// A merged user-facing pull request whose body carries one
    /// `Flags:` line (the declaration contract) - body `None` when the
    /// text is empty.
    fn merged_flag_pr(number: u64, body: &str) -> PullRequest {
        PullRequest::merged(
            number,
            "dd01",
            "2026-12-10T10:55:00Z",
            "2026-12-10T11:00:00Z",
        )
        .titled("[issue] the change", body)
    }

    /// The flag gate's spans of one item currently in the store (the
    /// `spiral`-source kinds the gate appends).
    fn flag_spans(store: &TraceStore, item: &ItemRef) -> Vec<Span> {
        store
            .read_item(item)
            .spans
            .into_iter()
            .filter(spiral_core::flags::is_flag_span)
            .collect()
    }

    /// The test policy: rust/** is user-facing, the naming convention is
    /// `spiral.*`, nothing is enabled, the gate requires.
    fn flag_policy() -> spiral_core::flags::FlagPolicy {
        spiral_core::flags::FlagPolicy {
            user_paths: vec!["rust/**".to_string()],
            exempt_paths: vec!["docs/**".to_string()],
            naming: Some("spiral.*".to_string()),
            enabled: Vec::new(),
            require: true,
            auto_flip: None,
        }
    }

    #[test]
    fn an_ungated_user_facing_merge_is_parked_and_never_recorded() {
        let home = TempHome::new("flag-park");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        seed(&store, &it, "pr_opened", "2026-12-10T10:55:00Z", &[]);
        // The pull request declares no flag: the `Ungated` verdict.
        let gh = FakeGitHub::new()
            .with_pr("octo/sp", "agent/issue-16", merged_flag_pr(21, "Fixes #16"))
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            )
            .with_diff("octo/sp", 21, &flag_diff());
        let policy = flag_policy();
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            Some(&policy),
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);

        let spans = github_spans(&store, &it);
        // `ci_completed` recorded as usual - the verification is not the
        // gate's business - but no `pr_merged` fact: the merge is held
        // out of the trace, so the item never reaches the release.
        assert_eq!(
            report.appended, 4,
            "pr_opened, the linkage audit, ci_completed, parked"
        );
        assert_eq!(spans.len(), 2, "no pr_merged behind a park");
        assert!(spans.iter().any(|span| span.kind == "pr_opened"));
        assert!(spans.iter().any(|span| span.kind == "ci_completed"));

        let parked = flag_spans(&store, &it);
        assert_eq!(parked.len(), 1);
        let park = &parked[0];
        assert_eq!(park.kind, spiral_core::flags::FLAG_GATE_PARKED);
        assert_eq!(park.stage, Stage::Merge);
        assert_eq!(park.source, spiral_core::flags::SOURCE);
        assert_eq!(park.ts, NOW);
        assert_eq!(attr(park, "pr"), Some(&json!(21)));
        assert_eq!(attr(park, "sha"), Some(&json!("dd01")));
        assert_eq!(attr(park, "reason"), Some(&json!("missing_flag")));
        assert_eq!(attr(park, "paths"), Some(&json!("rust/app.rs")));
        // The park span is id-stable: the key the store dedupes on
        // carries the item, the pr and the reason, never the time.
        let id_seed = format!("flag_gate_parked:{it}:21:missing_flag");
        assert_eq!(park.id, span_id(spiral_core::flags::SOURCE, &id_seed));
    }

    #[test]
    fn a_parked_merge_dedupes_on_the_next_pass() {
        let home = TempHome::new("flag-park-dedupe");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        seed(&store, &it, "pr_opened", "2026-12-10T10:55:00Z", &[]);
        let gh = FakeGitHub::new()
            .with_pr("octo/sp", "agent/issue-16", merged_flag_pr(21, "Fixes #16"))
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            )
            .with_diff("octo/sp", 21, &flag_diff());
        let policy = flag_policy();
        let first = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            Some(&policy),
            None,
            NOW,
        );
        assert_eq!(
            first.appended, 4,
            "pr_opened, the linkage audit, ci_completed, the park span"
        );
        let second = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            Some(&policy),
            None,
            NOW,
        );
        assert_eq!(second.appended, 0, "the park span never repeats");
        assert_eq!(
            second.duplicates, 4,
            "pr_opened, ci_completed, parked, and the linkage audit"
        );
        assert_eq!(flag_spans(&store, &it).len(), 1);
    }

    #[test]
    fn a_gated_merge_records_the_pr_and_the_darkness_record() {
        let home = TempHome::new("flag-dark");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        seed(&store, &it, "pr_opened", "2026-12-10T10:55:00Z", &[]);
        // The declaration names a flag; the policy's `enabled` list is
        // empty, so the flag evaluates off - dark.
        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-16",
                merged_flag_pr(21, "Fixes #16\n\nFlags: spiral.onboarding"),
            )
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            )
            .with_diff("octo/sp", 21, &flag_diff());
        let policy = flag_policy();
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            Some(&policy),
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        assert_eq!(
            report.appended, 5,
            "pr_opened, the linkage audit, ci_completed, pr_merged, evaluated"
        );

        let spans = github_spans(&store, &it);
        let merged = spans.iter().find(|span| span.kind == "pr_merged");
        assert_eq!(
            merged.map(|span| &span.id),
            Some(&span_id("github", "pr_merged:octo/sp:21")),
            "a gated merge records the merge"
        );

        let evaluated = flag_spans(&store, &it);
        assert_eq!(evaluated.len(), 1);
        let audit = &evaluated[0];
        assert_eq!(audit.kind, spiral_core::flags::FLAG_EVALUATED);
        assert_eq!(audit.stage, Stage::Merge);
        assert_eq!(audit.ts, "2026-12-10T11:00:00Z", "the merge timestamp");
        assert_eq!(attr(audit, "flag"), Some(&json!("spiral.onboarding")));
        assert_eq!(attr(audit, "dark"), Some(&json!(true)));
        assert_eq!(attr(audit, "enabled"), Some(&json!(false)));
        assert!(audit.attrs.get("auto_flip_minutes").is_none());
    }

    #[test]
    fn a_gated_merge_with_the_flag_enabled_evaluates_lit() {
        let home = TempHome::new("flag-lit");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        seed(&store, &it, "pr_opened", "2026-12-10T10:55:00Z", &[]);
        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-16",
                merged_flag_pr(21, "Fixes #16\n\nFlags: spiral.onboarding"),
            )
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            )
            .with_diff("octo/sp", 21, &flag_diff());
        // The flip is the policy's `enabled` list: the deliberate,
        // auditable edit, one entry at a time.
        let policy = spiral_core::flags::FlagPolicy {
            enabled: vec!["spiral.onboarding".to_string()],
            ..flag_policy()
        };
        let lit_report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            Some(&policy),
            None,
            NOW,
        );
        assert_eq!(lit_report.errors, 0);
        let evaluated = flag_spans(&store, &it);
        assert_eq!(evaluated.len(), 1);
        assert_eq!(attr(&evaluated[0], "dark"), Some(&json!(false)));
    }

    #[test]
    fn a_declaration_off_convention_parks_with_the_naming_reason() {
        let home = TempHome::new("flag-naming");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        seed(&store, &it, "pr_opened", "2026-12-10T10:55:00Z", &[]);
        // A declaration that satisfies nothing: the reason says which.
        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-16",
                merged_flag_pr(21, "Fixes #16\n\nFlags: ship_fast_lol"),
            )
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            )
            .with_diff("octo/sp", 21, &flag_diff());
        let policy = flag_policy();
        ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            Some(&policy),
            None,
            NOW,
        );
        assert!(github_spans(&store, &it)
            .iter()
            .all(|s| s.kind != "pr_merged"));
        let parked = flag_spans(&store, &it);
        assert_eq!(parked.len(), 1);
        assert_eq!(attr(&parked[0], "reason"), Some(&json!("naming_violation")));
    }

    #[test]
    fn a_not_user_facing_change_folds_exactly_as_before() {
        let home = TempHome::new("flag-docs");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        seed(&store, &it, "pr_opened", "2026-12-10T10:55:00Z", &[]);
        // The diff only touches docs: no gate applies, the merge records
        // with no flag span - the pre-#238 behavior, policy or not.
        let diff = "diff --git a/docs/features/238-x.md b/docs/features/238-x.md\n\
                    --- a/docs/features/238-x.md\n+++ b/docs/features/238-x.md\n\
                    @@ -1 +1 @@\n-old\n+new\n";
        let gh = FakeGitHub::new()
            .with_pr("octo/sp", "agent/issue-16", merged_flag_pr(21, "Fixes #16"))
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            )
            .with_diff("octo/sp", 21, diff);
        let policy = flag_policy();
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            Some(&policy),
            None,
            NOW,
        );
        assert_eq!(
            report.appended, 4,
            "pr_opened, the linkage audit, ci_completed, pr_merged"
        );
        assert!(flag_spans(&store, &it).is_empty());
        let spans = github_spans(&store, &it);
        assert!(spans.iter().any(|span| span.kind == "pr_merged"));
    }

    #[test]
    fn a_lax_policy_audits_without_parking() {
        let home = TempHome::new("flag-lax");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        seed(&store, &it, "pr_opened", "2026-12-10T10:55:00Z", &[]);
        let gh = FakeGitHub::new()
            .with_pr("octo/sp", "agent/issue-16", merged_flag_pr(21, "Fixes #16"))
            .with_checks(
                "octo/sp",
                21,
                vec![Check::completed(
                    "checks",
                    "success",
                    "2026-12-10T10:58:00Z",
                )],
            )
            .with_diff("octo/sp", 21, &flag_diff());
        // Observe before enforce: `require = false` computes the
        // verdict but holds nothing - the merge records as before, and
        // no park span stands.
        let policy = spiral_core::flags::FlagPolicy {
            require: false,
            ..flag_policy()
        };
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            Some(&policy),
            None,
            NOW,
        );
        assert_eq!(
            report.appended, 4,
            "pr_opened, the linkage audit, ci_completed, pr_merged"
        );
        assert!(flag_spans(&store, &it).is_empty());
    }

    #[test]
    fn a_release_outside_the_window_is_not_the_shipping_one() {
        let home = TempHome::new("release-window");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        seed(&store, &it, "pr_merged", "2026-12-10T11:00:00Z", &[]);
        // The only release predates the merge; the item stays unreleased.
        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-16",
                PullRequest::merged(21, "dd01", "2026-12-10T10:55:00Z", "2026-12-10T11:00:00Z"),
            )
            .with_releases(
                "octo/sp",
                vec![Release::new("v0.0.9", "2026-12-10T10:00:00Z", None)],
            );
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(
            report.appended, 3,
            "pr_opened, the linkage audit, pr_merged - no ci (no checks), no release"
        );
        assert!(!github_spans(&store, &it)
            .iter()
            .any(|span| span.kind == "release_published"));

        // The item is still Merged and unreleased: the next pass considers
        // it again and re-reads GitHub, appending nothing new.
        let second = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(second.considered, 1);
        assert_eq!(second.appended, 0);
        assert_eq!(
            second.duplicates, 3,
            "the merge fact and the linkage audit (body now linked) dedupe"
        );
    }

    #[test]
    fn side_exit_states_cause_no_github_calls() {
        let home = TempHome::new("side-exits");
        let store = open_store(&home);
        let queued = item("octo/sp#1");
        seed(&store, &queued, "queued", "2026-12-10T09:00:00Z", &[]);
        let answered = item("octo/sp#2");
        seed(
            &store,
            &answered,
            "run_finished",
            "2026-12-10T09:10:00Z",
            &[("status", json!("success"))],
        );
        let parked = item("octo/sp#3");
        seed(&store, &parked, "parked", "2026-12-10T09:20:00Z", &[]);
        let closed = item("octo/sp#4");
        seed(&store, &closed, "issue_closed", "2026-12-10T09:30:00Z", &[]);

        let gh = FakeGitHub::new(); // unconfigured: any call would show up
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(report.considered, 0);
        assert_eq!(report.appended, 0);
        assert_eq!(report.errors, 0);
        assert_eq!(gh.calls(), 0, "a folded side-exit state reads no GitHub");
    }

    #[test]
    fn one_failing_item_is_counted_and_does_not_stop_the_pass() {
        let home = TempHome::new("failing");
        let store = open_store(&home);
        let bad = item("octo/bad#1");
        seed(&store, &bad, "run_started", "2026-12-10T09:00:00Z", &[]);
        let good = item("octo/good#2");
        seed(&store, &good, "run_started", "2026-12-10T09:05:00Z", &[]);

        let gh = FakeGitHub::new().with_failing_repo("octo/bad").with_pr(
            "octo/good",
            "agent/issue-2",
            PullRequest::open(9, "fff", "2026-12-10T10:00:00Z"),
        );
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(report.considered, 2);
        assert_eq!(report.errors, 1, "one item failed, not the pass");
        assert_eq!(
            report.appended,
            2, // the failing item never got past its issue read
            "the good item's pr_opened and its linkage audit both appended"
        );
        assert!(github_spans(&store, &good).len() == 1);
        assert_eq!(
            linkage_spans(&store, &good).len(),
            1,
            "the linkage gate stood before the failure had any say about it"
        );
        assert!(
            github_spans(&store, &bad).is_empty(),
            "the failed item appended nothing"
        );
    }

    #[test]
    fn incomplete_checks_produce_no_ci_span() {
        let home = TempHome::new("pending");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);

        // One check still running: the rollup is not all-completed. And a
        // second item with an empty rollup: a CI that has not spoken.
        let running = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-7",
                PullRequest::open(5, "abc123", "2026-12-10T10:00:00Z"),
            )
            .with_checks(
                "octo/sp",
                5,
                vec![
                    Check::completed("fast", "success", "2026-12-10T10:30:00Z"),
                    Check::in_progress("full"),
                ],
            );
        let report = ingest_github(
            &store,
            &running,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(
            report.appended, 2,
            "pr_opened and the linkage audit: no ci fact, the rollup is incomplete"
        );
        assert!(!github_spans(&store, &it)
            .iter()
            .any(|span| span.kind == "ci_completed"));

        // A second item whose rollup is empty: a CI that has not spoken.
        {
            let home = TempHome::new("empty-rollup");
            let st = open_store(&home);
            seed(&st, &it, "run_started", "2026-12-10T09:00:00Z", &[]);
            let empty = FakeGitHub::new().with_pr(
                "octo/sp",
                "agent/issue-7",
                PullRequest::open(5, "abc123", "2026-12-10T10:00:00Z"),
            );
            let report =
                ingest_github(&st, &empty, &[], &[], &views(&st), FACTORY, None, None, NOW);
            assert_eq!(
                report.appended, 2,
                "pr_opened and the linkage audit: an empty rollup speaks no ci fact"
            );
            assert!(!github_spans(&st, &it)
                .iter()
                .any(|span| span.kind == "ci_completed"));
        }
    }

    #[test]
    fn a_failing_check_rollup_concludes_failure() {
        let home = TempHome::new("failing-ci");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);

        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-7",
                PullRequest::open(5, "abc123", "2026-12-10T10:00:00Z"),
            )
            .with_checks(
                "octo/sp",
                5,
                vec![
                    Check::completed("fast", "success", "2026-12-10T10:30:00Z"),
                    Check::completed("full", "failure", "2026-12-10T10:45:00Z"),
                ],
            );
        ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        let ci = github_spans(&store, &it)
            .into_iter()
            .find(|span| span.kind == "ci_completed")
            .expect("the ci fact exists");
        assert_eq!(attr(&ci, "conclusion"), Some(&json!("failure")));
        assert_eq!(
            ci.id,
            span_id("github", "ci_completed:octo/sp:abc123:failure")
        );
        assert_eq!(ci.ts, "2026-12-10T10:45:00Z", "the newest completion");
    }

    #[test]
    fn an_unusable_fact_timestamp_is_skipped_not_an_error() {
        let home = TempHome::new("bad-ts");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);

        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-7",
            PullRequest::open(5, "abc123", "not-a-timestamp"),
        );
        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(
            report.appended, 1,
            "the linkage audit alone: the fact's timestamp was unusable"
        );
        assert_eq!(report.errors, 0, "a skipped fact is not a failed item");
        assert_eq!(report.considered, 1);
        assert!(
            github_spans(&store, &it).is_empty(),
            "no unusable fact is stored"
        );
    }

    #[test]
    fn views_from_store_folds_every_item_in_order() {
        let home = TempHome::new("views");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);
        let other = item("octo/sp#9");
        seed(&store, &other, "queued", "2026-12-10T09:10:00Z", &[]);

        let views = views(&store);
        assert_eq!(
            views
                .iter()
                .map(|(item, _)| item.clone())
                .collect::<Vec<_>>(),
            vec![it.clone(), other.clone()]
        );
        assert_eq!(views[0].1.state, Some(ItemState::Building));
        assert_eq!(views[1].1.state, Some(ItemState::Queued));
        assert!(!views[0].1.unreleased);
    }

    /// A `[[target]]` with the deploy workflow and rollback input set.
    fn deploy_target() -> Target {
        Target {
            attachment_policy: None,
            plugins: Vec::new(),
            identity: None,
            agent: None,
            repo: String::from("octo/sp"),
            default_branch: String::from("master"),
            max_diff_lines: None,
            release: String::from("tag"),
            cd: true,
            soak_paths: Vec::new(),
            deploy_workflow: Some(String::from("deploy.yml")),
            rollback_input: Some(String::from("deploy_tag")),
            owner: None,
            human_review: false,
            reviewers: vec![],
            confidence_gate: None,
            runner: None,
            line_automation_id: None,
        }
    }

    /// The finished deploy runs of the watched targets fold into
    /// `deploy_completed` facts (issue #34): item-less `github` spans in
    /// the fleet file, tagged from the run's ref, stamped with the run's
    /// completion time - never the ingest time (F6).
    #[test]
    fn a_watched_targets_finished_deploy_runs_fold_into_deploy_completed() {
        let home = TempHome::new("deploy-runs");
        let store = open_store(&home);
        let gh = FakeGitHub::new().with_workflows(
            "octo/sp",
            "deploy.yml",
            vec![
                Run::finished(
                    "f5d4bf1",
                    "refs/tags/v1.0.1",
                    "success",
                    "2026-12-10T09:00:00Z",
                ),
                Run::finished("a1b2c3d", "v1.0.0", "failure", "2026-12-09T09:00:00Z"),
                Run::running("e4f5a6b", "master"),
            ],
        );

        let report = ingest_github(
            &store,
            &gh,
            &[deploy_target()],
            &[],
            &[],
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.appended, 2, "the running run makes no fact");
        assert_eq!(report.errors, 0);

        let fleet = store.fleet_spans();
        let deploys: Vec<&Span> = fleet
            .iter()
            .filter(|span| span.kind == DEPLOY_COMPLETED)
            .collect();
        assert_eq!(deploys.len(), 2, "one fact per finished run: {fleet:?}");
        // The tag comes off the run's ref (`refs/tags/v1.0.1`, or the
        // verbatim tag `v1.0.0`); the fact is stamped with the run's
        // completion time, never with the ingest time.
        let success = deploys
            .iter()
            .find(|span| attr(span, "conclusion").and_then(Value::as_str) == Some("success"))
            .expect("the successful run's fact");
        assert_eq!(attr(success, "tag").and_then(Value::as_str), Some("v1.0.1"));
        assert_eq!(
            attr(success, "repo").and_then(Value::as_str),
            Some("octo/sp")
        );
        assert_eq!(success.ts, "2026-12-10T09:00:00Z");
        assert_eq!(success.source, GH_SOURCE);
        assert!(success.item.is_none(), "the fact belongs to no item");
        // The failed run's fact landed too: evidence either way.
        assert!(deploys.iter().any(|span| {
            attr(span, "tag").and_then(Value::as_str) == Some("v1.0.0")
                && attr(span, "conclusion").and_then(Value::as_str) == Some("failure")
        }));
    }

    /// The same facts on the next pass are duplicates (ADR-0001 D4), a
    /// target without a deploy workflow makes no read at all, and a
    /// failing read is one counted error, not a stopped pass.
    #[test]
    fn deploy_facts_repeat_as_duplicates_and_errors_stay_counted() {
        let home = TempHome::new("deploy-runs-dedupe");
        let store = open_store(&home);
        let runs = vec![Run::finished(
            "f5d4bf1",
            "v1.0.1",
            "success",
            "2026-12-10T09:00:00Z",
        )];
        let gh = FakeGitHub::new().with_workflows("octo/sp", "deploy.yml", runs.clone());

        ingest_github(
            &store,
            &gh,
            &[deploy_target()],
            &[],
            &[],
            FACTORY,
            None,
            None,
            NOW,
        );
        let report = ingest_github(
            &store,
            &gh,
            &[deploy_target()],
            &[],
            &[],
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.appended, 0);
        assert_eq!(report.duplicates, 1, "the same run on the next pass");
        assert_eq!(report.errors, 0);

        // No deploy workflow configured: no workflow read happens, no
        // fact lands.
        let mut without = deploy_target();
        without.deploy_workflow = None;
        let report = ingest_github(&store, &gh, &[without], &[], &[], FACTORY, None, None, NOW);
        assert_eq!(report.appended, 0);
        assert_eq!(report.errors, 0);

        // A failing repo read is one of the target's errors.
        let failing = FakeGitHub::new().with_failing_repo("octo/sp");
        let report = ingest_github(
            &store,
            &failing,
            &[deploy_target()],
            &[],
            &[],
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 1);
    }

    /// A `[[target]]` with no deploy workflow, for the repo-level facts
    /// (issue #35).
    fn plain_target(repo: &str) -> Target {
        Target {
            attachment_policy: None,
            plugins: Vec::new(),
            identity: None,
            agent: None,
            repo: repo.into(),
            default_branch: String::from("master"),
            max_diff_lines: None,
            release: String::from("tag"),
            cd: true,
            soak_paths: Vec::new(),
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            human_review: false,
            reviewers: vec![],
            confidence_gate: None,
            runner: None,
            line_automation_id: None,
        }
    }

    /// A long body, past the 2000-character cut (issue #35).
    fn long_body() -> String {
        "word ".repeat(600)
    }

    // ---------------------------------------------- the repo-level facts

    /// A new issue inside the window is an `issue_seen` fact on the new
    /// issue's own item, with `title` and `body` cut to 2000 characters,
    /// stamped with the issue's creation time (issue #35).
    #[test]
    fn a_new_issue_appends_issue_seen_on_its_own_item() {
        let home = TempHome::new("issue-seen");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-20T09:00:00Z", &[]);
        let issue_item = item("octo/sp#77");
        let gh = FakeGitHub::new().with_recent_issues(
            "octo/sp",
            vec![Issue::open("the settings page is broken", "octo")
                .numbered(77, "2026-12-24T09:00:00Z")
                .with_body(long_body())
                .updated_at("2026-12-24T10:00:00Z")],
        );
        let report = ingest_github(
            &store,
            &gh,
            &[plain_target("octo/sp")],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        assert_eq!(report.appended, 1, "the issue_seen fact");
        let spans = github_spans(&store, &issue_item);
        assert_eq!(spans.len(), 1);
        let seen = &spans[0];
        assert_eq!(
            seen.id,
            span_id("github", "issue_seen:octo/sp:77:2026-12-24T09:00:00Z")
        );
        assert_eq!(seen.ts, "2026-12-24T09:00:00Z");
        assert_eq!(seen.stage, Stage::Intake);
        assert_eq!(seen.kind, "issue_seen");
        assert_eq!(seen.item.as_ref(), Some(&issue_item));
        assert_eq!(
            attr(seen, "title"),
            Some(&json!("the settings page is broken"))
        );
        let body = attr(seen, "body")
            .and_then(Value::as_str)
            .expect("the body attr");
        assert_eq!(body.chars().count(), 2000, "the body cut to 2000 chars");
    }

    /// An issue older than the window is no new issue: no `issue_seen`,
    /// and without an `issue_closed` span no reopen either (issue #35).
    #[test]
    fn an_old_issue_makes_no_issue_seen_fact() {
        let home = TempHome::new("old-issue");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-20T09:00:00Z", &[]);
        let gh = FakeGitHub::new().with_recent_issues(
            "octo/sp",
            vec![Issue::closed("an old wish", "octo", "2026-10-05T09:00:00Z")
                .numbered(41, "2026-10-01T09:00:00Z")
                .updated_at("2026-12-24T10:00:00Z")],
        );
        let report = ingest_github(
            &store,
            &gh,
            &[plain_target("octo/sp")],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        assert_eq!(report.appended, 0);
    }

    /// An item that has an `issue_closed` span and whose issue reads
    /// open again is an `issue_reopened` fact on the item, stamped with
    /// the issue's last touch (issue #35) - whatever the issue's age.
    #[test]
    fn an_open_again_issue_appends_issue_reopened() {
        let home = TempHome::new("issue-reopened");
        let store = open_store(&home);
        let it = item("octo/sp#41");
        seed(&store, &it, "issue_closed", "2026-11-01T10:00:00Z", &[]);
        let gh = FakeGitHub::new().with_recent_issues(
            "octo/sp",
            vec![Issue::open("the gate is red again", "octo")
                .numbered(41, "2026-10-01T09:00:00Z")
                .with_body("reopened after the release")
                .updated_at("2026-12-24T10:00:00Z")],
        );
        let report = ingest_github(
            &store,
            &gh,
            &[plain_target("octo/sp")],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        assert_eq!(report.appended, 1, "the reopen fact, no issue_seen");
        let spans = github_spans(&store, &it);
        let reopened = spans.iter().find(|span| span.kind == "issue_reopened");
        let reopened = reopened.expect("the issue_reopened span");
        assert_eq!(
            reopened.id,
            span_id("github", "issue_reopened:octo/sp:41:2026-12-24T10:00:00Z")
        );
        assert_eq!(reopened.ts, "2026-12-24T10:00:00Z");
        assert_eq!(reopened.item.as_ref(), Some(&it));
    }

    /// An open issue on an item without an `issue_closed` span is not a
    /// reopen: only the new issue's own fact appends (issue #35).
    #[test]
    fn an_open_issue_without_a_close_fact_is_no_reopen() {
        let home = TempHome::new("no-close-fact");
        let store = open_store(&home);
        let it = item("octo/sp#42");
        seed(&store, &it, "run_started", "2026-12-20T09:00:00Z", &[]);
        let gh = FakeGitHub::new().with_recent_issues(
            "octo/sp",
            vec![Issue::open("fresh work", "octo")
                .numbered(42, "2026-12-25T09:00:00Z")
                .updated_at("2026-12-25T10:00:00Z")],
        );
        let report = ingest_github(
            &store,
            &gh,
            &[plain_target("octo/sp")],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        assert_eq!(report.appended, 1, "only the issue_seen fact");
        assert!(
            github_spans(&store, &it)
                .iter()
                .all(|span| span.kind != "issue_reopened"),
            "no reopen: the item was never closed"
        );
    }

    /// A merged `Revert`-titled pull request is an item-less
    /// `revert_merged` fact with `repo`, `pr`, `title` and `body`; a
    /// merged PR that is not a revert contributes nothing (issue #35).
    #[test]
    fn a_merged_revert_pr_appends_an_item_less_fact() {
        let home = TempHome::new("revert-merged");
        let store = open_store(&home);
        let it = item("octo/sp#16");
        seed(&store, &it, "run_started", "2026-12-20T09:00:00Z", &[]);
        let gh = FakeGitHub::new().with_recent_prs(
            "octo/sp",
            vec![
                PullRequest::merged(
                    45,
                    "cccccafe0000",
                    "2026-12-24T07:00:00Z",
                    "2026-12-24T08:00:00Z",
                )
                .titled("Revert \"agent/issue-16: the change\"", "it broke the gate"),
                PullRequest::merged(
                    46,
                    "ddddcafe0000",
                    "2026-12-24T07:30:00Z",
                    "2026-12-24T09:00:00Z",
                )
                .titled("agent/issue-17: another change", "a normal feature"),
            ],
        );
        let report = ingest_github(
            &store,
            &gh,
            &[plain_target("octo/sp")],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        assert_eq!(report.appended, 1, "only the revert");
        let fleet: Vec<Span> = store
            .fleet_spans()
            .into_iter()
            .filter(|span| span.source == GH_SOURCE)
            .collect();
        assert_eq!(fleet.len(), 1);
        let revert = &fleet[0];
        assert_eq!(revert.kind, "revert_merged");
        assert!(revert.item.is_none(), "the fact belongs to no item");
        assert_eq!(
            revert.id,
            span_id("github", "revert_merged:octo/sp:45:2026-12-24T08:00:00Z")
        );
        assert_eq!(revert.ts, "2026-12-24T08:00:00Z");
        assert_eq!(revert.stage, Stage::Merge);
        assert_eq!(attr(revert, "repo"), Some(&json!("octo/sp")));
        assert_eq!(attr(revert, "pr"), Some(&json!(45)));
        assert_eq!(
            attr(revert, "title"),
            Some(&json!("Revert \"agent/issue-16: the change\""))
        );
        assert_eq!(attr(revert, "body"), Some(&json!("it broke the gate")));
    }

    /// The repo-level facts are settled: the same reads on a second pass
    /// append nothing (the store drops repeats by span id, ADR-0001 D4).
    #[test]
    fn a_second_pass_appends_no_repo_facts() {
        let home = TempHome::new("repo-facts-idempotent");
        let store = open_store(&home);
        let it = item("octo/sp#41");
        seed(&store, &it, "issue_closed", "2026-11-01T10:00:00Z", &[]);
        let gh = FakeGitHub::new()
            .with_recent_issues(
                "octo/sp",
                vec![
                    Issue::open("the gate is red again", "octo")
                        .numbered(41, "2026-10-01T09:00:00Z")
                        .updated_at("2026-12-24T10:00:00Z"),
                    Issue::open("a fresh bug report", "octo")
                        .numbered(43, "2026-12-25T09:00:00Z")
                        .with_body(long_body())
                        .updated_at("2026-12-25T10:00:00Z"),
                ],
            )
            .with_recent_prs(
                "octo/sp",
                vec![PullRequest::merged(
                    45,
                    "cccccafe0000",
                    "2026-12-24T07:00:00Z",
                    "2026-12-24T08:00:00Z",
                )
                .titled("Revert \"the change\"", "")],
            );
        let targets = [plain_target("octo/sp")];
        let views = views(&store);
        let first = ingest_github(&store, &gh, &targets, &[], &views, FACTORY, None, None, NOW);
        assert_eq!(first.errors, 0);
        assert_eq!(first.appended, 3, "reopen, issue_seen, revert_merged");
        let second = ingest_github(&store, &gh, &targets, &[], &views, FACTORY, None, None, NOW);
        assert_eq!(second.errors, 0);
        assert_eq!(second.appended, 0);
        assert_eq!(second.duplicates, first.appended);
    }

    /// A target whose repo the store has no items of reads nothing -
    /// the failing fake would count an error on any read (ADR-0001 D5,
    /// issue #35).
    #[test]
    fn a_target_with_no_items_of_the_repo_reads_nothing() {
        let home = TempHome::new("no-items-target");
        let store = open_store(&home);
        let it = item("octo/other#9");
        seed(&store, &it, "run_started", "2026-12-20T09:00:00Z", &[]);
        let gh = FakeGitHub::new().with_failing_repo("octo/sp");
        let report = ingest_github(
            &store,
            &gh,
            &[plain_target("octo/sp")],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0, "the target was never read");
        assert_eq!(report.appended, 0);
    }

    /// The review gate's `[[target]]`: the gate on, one reviewer, and
    /// the same `ada` in the trusted authors (the write set).
    fn gate_target(repo: &str) -> Target {
        Target {
            attachment_policy: None,
            plugins: Vec::new(),
            identity: None,
            agent: None,
            repo: repo.into(),
            default_branch: String::from("master"),
            max_diff_lines: None,
            release: String::from("tag"),
            cd: true,
            soak_paths: Vec::new(),
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            human_review: true,
            reviewers: vec![String::from("ada")],
            confidence_gate: None,
            runner: None,
            line_automation_id: None,
        }
    }

    /// One item placed in `Verifying` with a passed verification of the
    /// head SHA (the state the gate opens rounds from): `run_started`,
    /// then a `pr_opened`, then a `verdict` span for `abc123`.
    fn seed_verified(store: &TraceStore, it: &ItemRef) {
        seed(store, it, "run_started", "2026-12-10T09:00:00Z", &[]);
        seed(
            store,
            it,
            "pr_opened",
            "2026-12-10T10:00:00Z",
            &[("pr", json!(5)), ("sha", json!("abc123"))],
        );
        seed(
            store,
            it,
            "verdict",
            "2026-12-10T11:00:00Z",
            &[("sha", json!("abc123")), ("overall", json!("pass"))],
        );
    }

    /// The `spiral`-source spans of one item currently in the store.
    fn gate_spans(store: &TraceStore, item: &ItemRef) -> Vec<Span> {
        store
            .read_item(item)
            .spans
            .into_iter()
            .filter(|span| {
                spiral_core::review::is_review_span(span) || span.kind == "merge_blocked"
            })
            .collect()
    }

    /// The `pr_linkage` audit spans of one item currently in the store
    /// (issue #172) - the pass's own action, `spiral`-sourced, so the
    /// gate's filter and the GitHub-fact filter both pass them by.
    fn linkage_spans(store: &TraceStore, item: &ItemRef) -> Vec<Span> {
        store
            .read_item(item)
            .spans
            .into_iter()
            .filter(|span| span.kind == "pr_linkage")
            .collect()
    }

    /// A gated target's item with a passed verification opens exactly
    /// one review round: one `spiral`-sourced `review_requested` span
    /// with the assigned reviewer and the round token `r1-<sha>` - and
    /// the next pass re-requests nothing (the round is still open).
    #[test]
    fn a_gated_item_with_a_passed_verification_opens_one_round() {
        let home = TempHome::new("review-round-open");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed_verified(&store, &it);
        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-7",
            PullRequest::open(5, "abc123", "2026-12-10T10:00:00Z"),
        );
        let trusted = vec![String::from("ada")];

        let first = ingest_github(
            &store,
            &gh,
            &[gate_target("octo/sp")],
            &trusted,
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(first.errors, 0);

        let review = gate_spans(&store, &it);
        assert_eq!(review.len(), 1, "exactly one round opened");
        let requested = &review[0];
        assert_eq!(requested.kind, "review_requested");
        assert_eq!(requested.stage, Stage::Verify);
        assert_eq!(attr(requested, "reviewer"), Some(&json!("ada")));
        assert_eq!(attr(requested, "sha"), Some(&json!("abc123")));
        assert_eq!(attr(requested, "token"), Some(&json!("r1-abc123")));

        // The pass's own fold holds the item review-pending, with the
        // round's reviewer and token on the view (the dashboard reads
        // them off the work item).
        let view = &views(&store)
            .into_iter()
            .find(|(ref_, _)| ref_ == &it)
            .unwrap()
            .1;
        assert_eq!(view.state, Some(ItemState::ReviewPending));
        assert_eq!(view.reviewer.as_deref(), Some("ada"));
        assert_eq!(view.review_token.as_deref(), Some("r1-abc123"));

        // The round is open: the next pass requests nothing new.
        let second = ingest_github(
            &store,
            &gh,
            &[gate_target("octo/sp")],
            &trusted,
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(second.appended, 0);
        assert_eq!(
            second.duplicates, 2,
            "the open round never re-requests; the re-read facts and the linkage audit dedupe"
        );
        assert_eq!(gate_spans(&store, &it).len(), 1);
    }

    /// A merged pull request of a gated item whose round has no
    /// approval is held: a `merge_blocked` span records the refusal (in
    /// the merge stage, with the stable reason), no `pr_merged` span is
    /// recorded, and the round still opens - the item waits its turn.
    /// After a live approval of the round's token, the next pass
    /// records the real `pr_merged` fact (stamped with the merge time).
    #[test]
    fn a_unapproved_merge_is_blocked_until_the_round_is_approved() {
        let home = TempHome::new("review-gate-blocks");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed_verified(&store, &it);
        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-7",
            PullRequest::merged(5, "abc123", "2026-12-10T10:00:00Z", "2026-12-10T15:00:00Z"),
        );
        let trusted = vec![String::from("ada")];
        let target = gate_target("octo/sp");

        let first = ingest_github(
            &store,
            &gh,
            std::slice::from_ref(&target),
            &trusted,
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(first.errors, 0);

        let mut review = gate_spans(&store, &it);
        assert_eq!(review.len(), 2, "merge_blocked and the fresh round");
        let blocked = review
            .iter()
            .find(|span| span.kind == "merge_blocked")
            .expect("the refusal recorded");
        assert_eq!(blocked.stage, Stage::Merge);
        assert_eq!(
            blocked.ts, NOW,
            "the refusal is stamped now (GitHub has no fact for it)"
        );
        assert_eq!(attr(blocked, "pr"), Some(&json!(5)));
        assert_eq!(
            attr(blocked, "reason"),
            Some(&json!("review_not_requested")),
            "the gate check runs before the same pass opens the round - the \
             merge arrives while no round exists yet, so that is the refusal"
        );
        assert!(
            store
                .read_item(&it)
                .spans
                .iter()
                .all(|span| span.kind != "pr_merged"),
            "the merge never lands while the gate blocks"
        );
        // The round opened on the same pass: the item is review-pending.
        let view = &views(&store)
            .into_iter()
            .find(|(ref_, _)| ref_ == &it)
            .unwrap()
            .1;
        assert_eq!(view.state, Some(ItemState::ReviewPending));

        // A live approval of the round's token (the review API's own
        // append, validation passed) unblocks the merge on the next
        // pass. Its stamp is later than the request's - the real order
        // the store sorts on.
        let approve = spiral_core::review::span_review_decision(
            "2027-01-02T00:00:00Z",
            &it,
            FACTORY,
            spiral_core::review::Decision::Approve,
            "ada",
            "r1-abc123",
        );
        store.append(&approve).expect("the approval appends");
        assert_eq!(gate_spans(&store, &it).len(), 3);

        let second = ingest_github(
            &store,
            &gh,
            std::slice::from_ref(&target),
            &trusted,
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(second.errors, 0);
        let merged = store
            .read_item(&it)
            .spans
            .into_iter()
            .filter(|span| span.kind == "pr_merged")
            .collect::<Vec<_>>();
        assert_eq!(merged.len(), 1, "the approved merge lands");
        assert_eq!(
            merged[0].ts, "2026-12-10T15:00:00Z",
            "stamped with GitHub's merge time"
        );
        assert_eq!(merged[0].stage, Stage::Merge);
        assert_eq!(attr(&merged[0], "pr"), Some(&json!(5)));
        let _ = &mut review;
    }

    /// The gate off is untouched: a `human_review = false` target with
    /// reviewers configured (or none) merges exactly as before, and no
    /// review round ever opens for it.
    #[test]
    fn an_ungated_target_merges_and_requests_nothing() {
        let home = TempHome::new("review-gate-off");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed_verified(&store, &it);
        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-7",
            PullRequest::merged(5, "abc123", "2026-12-10T10:00:00Z", "2026-12-10T15:00:00Z"),
        );
        let target = Target {
            attachment_policy: None,
            plugins: Vec::new(),
            identity: None,
            agent: None,
            repo: "octo/sp".into(),
            default_branch: "master".into(),
            max_diff_lines: None,
            release: "tag".into(),
            cd: false,
            soak_paths: vec![],
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            human_review: false,
            reviewers: vec![String::from("ada")],
            confidence_gate: None,
            runner: None,
            line_automation_id: None,
        };
        let report = ingest_github(
            &store,
            &gh,
            &[target],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        assert!(
            store
                .read_item(&it)
                .spans
                .iter()
                .all(|span| !spiral_core::review::is_review_span(span)),
            "no review span, no round, no block (the linkage audit is none of them)"
        );
        assert!(
            store
                .read_item(&it)
                .spans
                .iter()
                .any(|span| span.kind == "pr_merged"),
            "the merge records exactly as the pre-#129 pass did"
        );
        let view = &views(&store)
            .into_iter()
            .find(|(ref_, _)| ref_ == &it)
            .unwrap()
            .1;
        assert_eq!(view.state, Some(ItemState::Merged));
    }

    /// The merge gate judges the SHA the verifier *reviewed*, not the
    /// commit the CI happened to cover last (issue #237): a verdict of
    /// `aaa111`, a later push landing `bbb222` whose CI is green, and
    /// the merge of `bbb222` is refused - `merge_blocked` with the
    /// diverged reason, no `pr_merged` fact. The pass re-verifies the
    /// new head; a fresh verdict of `bbb222` lets the merge land.
    #[test]
    fn a_merge_of_an_unreviewed_push_is_blocked_on_the_stale_verdict() {
        let home = TempHome::new("stale-verdict-merge");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);
        seed(
            &store,
            &it,
            "ci_completed",
            "2026-12-10T10:30:00Z",
            &[
                ("pr", json!(5)),
                ("sha", json!("aaa111")),
                ("conclusion", json!("success")),
            ],
        );
        seed(
            &store,
            &it,
            "verdict",
            "2026-12-10T10:00:00Z",
            &[("sha", json!("aaa111")), ("overall", json!("pass"))],
        );
        // The push: the head moved to `bbb222` and the builder-side CI
        // covered it - but no verifier ever judged `bbb222`.
        seed(
            &store,
            &it,
            "ci_completed",
            "2026-12-10T11:30:00Z",
            &[
                ("pr", json!(5)),
                ("sha", json!("bbb222")),
                ("conclusion", json!("success")),
            ],
        );
        let target = Target {
            attachment_policy: None,
            plugins: Vec::new(),
            identity: None,
            agent: None,
            repo: "octo/sp".into(),
            default_branch: "master".into(),
            max_diff_lines: None,
            release: "tag".into(),
            cd: false,
            soak_paths: vec![],
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            human_review: false,
            reviewers: vec![],
            confidence_gate: None,
            runner: None,
            line_automation_id: None,
        };
        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-7",
            PullRequest::merged(5, "bbb222", "2026-12-10T12:00:00Z", "2026-12-10T13:00:00Z"),
        );

        let report = ingest_github(
            &store,
            &gh,
            std::slice::from_ref(&target),
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        let blocked = gate_spans(&store, &it)
            .into_iter()
            .find(|span| span.kind == "merge_blocked")
            .expect("the stale merge is refused");
        assert_eq!(
            attr(&blocked, "reason"),
            Some(&json!("merge_commit_diverged")),
            "the CI-covered head is not the reviewed commit"
        );
        assert_eq!(attr(&blocked, "pr"), Some(&json!(5)));
        assert!(
            store
                .read_item(&it)
                .spans
                .iter()
                .all(|span| span.kind != "pr_merged"),
            "the unreviewed output never records as merged"
        );

        // The verifier catches up with the push: its verdict of
        // `bbb222` is the newest, the gate's mismatch is gone.
        seed(
            &store,
            &it,
            "verdict",
            "2026-12-10T12:30:00Z",
            &[("sha", json!("bbb222")), ("overall", json!("pass"))],
        );
        let second = ingest_github(
            &store,
            &gh,
            &[target],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(second.errors, 0);
        assert!(
            store
                .read_item(&it)
                .spans
                .iter()
                .any(|span| span.kind == "pr_merged"),
            "the re-verified commit lands on the next pass"
        );
    }

    /// The merge gate refuses a merge while the item's last verification
    /// cycle ended with an unpublished status write (issue #237): the
    /// verdict's `spiral/verify` status was refused, so no published
    /// status - and no platform required check - can vouch for the
    /// merge. While parked the pass skips the item entirely (the
    /// executor's hold); the gate is the second line for the window the
    /// operator re-queues the item (`force_started`) and the builder
    /// runs again. A later verdict - a retried, published cycle -
    /// clears the hold and the merge lands.
    #[test]
    fn a_merge_stays_blocked_while_the_verdict_status_is_unpublished() {
        let home = TempHome::new("unpublished-status-merge");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed_verified(&store, &it);
        // The executor's park (the refused status write): `spiral`-
        // sourced, the gate's own note, after the verdict.
        let parked = Span::new(
            span_id("spiral", "parked:park:octo/sp#7"),
            "2026-12-10T11:30:00Z".into(),
            Some(it.clone()),
            None,
            Stage::Verify,
            "parked",
            "spiral",
            FACTORY,
            [(
                "note".to_string(),
                json!(spiral_core::decide::VERIFY_STATUS_UNPUBLISHED),
            )]
            .into_iter()
            .collect(),
        );
        store.append(&parked).expect("the park appends");
        // The operator's re-queue and the builder's re-run: the item is
        // considered again (Building), the old park in its spans still.
        seed(&store, &it, "run_started", "2026-12-10T11:45:00Z", &[]);
        let target = Target {
            attachment_policy: None,
            plugins: Vec::new(),
            identity: None,
            agent: None,
            repo: "octo/sp".into(),
            default_branch: "master".into(),
            max_diff_lines: None,
            release: "tag".into(),
            cd: false,
            soak_paths: vec![],
            deploy_workflow: None,
            rollback_input: None,
            owner: None,
            human_review: false,
            reviewers: vec![],
            confidence_gate: None,
            runner: None,
            line_automation_id: None,
        };
        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-7",
            PullRequest::merged(5, "abc123", "2026-12-10T10:00:00Z", "2026-12-10T15:00:00Z"),
        );

        let report = ingest_github(
            &store,
            &gh,
            std::slice::from_ref(&target),
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(report.errors, 0);
        let blocked = gate_spans(&store, &it)
            .into_iter()
            .find(|span| span.kind == "merge_blocked")
            .expect("the unpublished merge is refused");
        assert_eq!(
            attr(&blocked, "reason"),
            Some(&json!("verify_status_unpublished"))
        );
        assert!(
            store
                .read_item(&it)
                .spans
                .iter()
                .all(|span| span.kind != "pr_merged"),
            "no pr_merged fact while the status never went out"
        );

        // The retried cycle: the verdict's status published (the park
        // is behind a newer verdict) - the merge records as ever.
        seed(
            &store,
            &it,
            "verdict",
            "2026-12-10T12:30:00Z",
            &[("sha", json!("abc123")), ("overall", json!("pass"))],
        );
        let second = ingest_github(
            &store,
            &gh,
            &[target],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );
        assert_eq!(second.errors, 0);
        assert!(
            store
                .read_item(&it)
                .spans
                .iter()
                .any(|span| span.kind == "pr_merged"),
            "a published verdict releases the hold"
        );
    }

    // -------------------------------------------------- the empty-run
    // ------------------------------------------- gate's pass skip (#177)

    /// The empty-run gate's downstream skip (issue #177, pitfall 2): a
    /// run failed as an empty run folds the item `Failed`, and a
    /// `Failed` item is not considered by the pass at all - no pull
    /// request is opened, no CI recorded, no merge judged, exactly
    /// even when a pull request for the branch exists. The empty-run
    /// shape carries no branch of its own; the configured PR here is
    /// the harshest possible leftover, and the pass still ignores it.
    #[test]
    fn an_empty_run_failure_never_reaches_publish_or_the_merge_gate() {
        let home = TempHome::new("empty-run-merge-skip");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);
        seed(&store, &it, "empty_run", "2026-12-10T12:00:00Z", &[]);
        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-7",
                PullRequest::merged(5, "abc123", "2026-12-10T10:00:00Z", "2026-12-10T15:00:00Z"),
            )
            .with_issue(
                "octo/sp",
                7,
                Issue::closed("t", "a", "2026-12-10T16:00:00Z"),
            );

        let report = ingest_github(
            &store,
            &gh,
            &[],
            &[],
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(
            report.considered, 0,
            "a failed item is not the pass's business"
        );
        assert_eq!(github_spans(&store, &it).len(), 0, "no GitHub facts");
        assert_eq!(gate_spans(&store, &it).len(), 0, "no merge-block, no round");
        // The fold confirms the state the pass read - a terminal failed
        // state, so future passes skip it too.
        assert_eq!(
            views(&store)
                .into_iter()
                .find(|(ref_, _)| ref_ == &it)
                .unwrap()
                .1
                .state,
            Some(ItemState::Failed)
        );
    }

    /// Pitfall 3 (issue #177): an item with the review gate on never
    /// reaches a review round on an empty run - no reviewer is asked
    /// to review an empty diff, because the item's state is terminal
    /// `Failed` before the pass ever looks.
    #[test]
    fn an_empty_run_failure_never_opens_a_review_round() {
        let home = TempHome::new("empty-run-review-skip");
        let store = open_store(&home);
        let it = item("octo/sp#7");
        seed(&store, &it, "run_started", "2026-12-10T09:00:00Z", &[]);
        seed(&store, &it, "empty_run", "2026-12-10T12:00:00Z", &[]);
        let gh = FakeGitHub::new().with_pr(
            "octo/sp",
            "agent/issue-7",
            PullRequest::open(5, "abc123", "2026-12-10T10:00:00Z"),
        );
        let trusted = vec![String::from("ada")];
        let target = gate_target("octo/sp");

        let report = ingest_github(
            &store,
            &gh,
            std::slice::from_ref(&target),
            &trusted,
            &views(&store),
            FACTORY,
            None,
            None,
            NOW,
        );

        assert_eq!(report.considered, 0, "the gate is never reached");
        assert_eq!(gate_spans(&store, &it).len(), 0, "no review_requested");
        assert_eq!(report.errors, 0);
    }
}

#[cfg(test)]
mod confidence_null_tests {
    use super::*;

    #[test]
    fn the_checkrun_phase_of_an_errored_run_is_neutral() {
        // The null rule (issue #4690): the check run never carries a fake
        // green (or red) for a run whose result is an errored one — the
        // phase is neutral and the summary names the insufficient data.
        let errored = confidence::Assessment {
            score: None,
            error: Some("real_failure".into()),
            level: confidence::Level::Low,
            risk: 0,
            ci: Some("failure".into()),
            verifier: None,
            signals: Vec::new(),
        };
        assert_eq!(checkrun_phase(&errored), crate::checkrun::Phase::Neutral);
        let summary = confidence_summary(&errored);
        assert!(
            summary.contains("verification score unavailable"),
            "the summary names the no-data verdict: {summary}"
        );
        assert!(
            summary.contains("run error: real_failure"),
            "the error: {summary}"
        );
    }
}
