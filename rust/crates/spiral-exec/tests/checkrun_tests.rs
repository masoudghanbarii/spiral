//! spiral-exec::checkrun's tests (issue #253): fakes only - no test
//! touches the network (ADR-0001 D2). The publisher runs against
//! [`FakeGitHub`], the executor's wiring against the executor harness:
//! one pitfall at a time, the contracts of the module doc each a test
//! here - the stable external id, the recovery without duplication,
//! the never-reopen and never-downgrade guards, the supersede, the
//! bounded permission retries and the immediate surfacing of
//! everything else.

use spiral_core::decide::{Action, StatusState, VERIFY_CONTEXT, VERIFY_DESCRIPTION};
use spiral_core::span::{span_id, ItemRef};
use spiral_exec::checkrun::{
    external_id, is_permission, publish, verification_external_id, Phase, PublishError, Request,
    SkipReason, Stale, ATTEMPTS,
};
use spiral_exec::executor::{execute, Outcome};
use spiral_exec::github::{CheckRun, FakeGitHub, GhError};
use spiral_store::trace::TraceStore;

// ------------------------------------------------------------ fixtures

const REPO: &str = "masoudghanbarii/spiral";
const NAME: &str = "spiral/verify";
const SHA: &str = "0123456789abcdef";
const OTHER_SHA: &str = "fedcba9876543210";
const ITEM: &str = "masoudghanbarii/spiral#253";

/// A unique temp directory for one test's trace store.
fn temp_dir(label: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-checkrun-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn store(label: &str) -> TraceStore {
    TraceStore::open(temp_dir(label)).expect("temp store opens")
}

/// The item every test's verification cycle is about.
fn item() -> ItemRef {
    ITEM.parse().expect("owner/repo#issue parses")
}

/// A request to `publish`: a Started phase for the fixture item on the
/// fixture sha, with the caller-free default bound.
fn started_request(gh_external_id: &str) -> Request<'_> {
    Request {
        repo: REPO,
        name: NAME,
        external_id: gh_external_id,
        sha: SHA,
        phase: Phase::Started,
        summary: "assessing the change",
        stale: &[],
        attempts: ATTEMPTS,
    }
}

/// A gh permission failure, gh's own message shape for a `403`.
fn forbidden() -> GhError {
    GhError::Failed {
        stderr: "gh: Resource not accessible by integration (HTTP 403)".into(),
    }
}

/// A plain not-found, gh's shape for a dead repository.
fn not_found() -> GhError {
    GhError::Failed {
        stderr: "gh: HTTP 404: Not Found (repository moved)".into(),
    }
}

// ------------------------------------------------------- ids, matching

#[test]
fn external_id_is_stable_and_attempt_scoped() {
    // Deterministic: the same work item and attempt, twice, agree -
    // that is what makes the recovery search land on the same id.
    let first = external_id(ITEM, 2);
    let again = external_id(ITEM, 2);
    assert_eq!(first, again);
    assert_eq!(first, format!("spiral:{ITEM}:a2"));
    // A different attempt is a different id: a superseded attempt's
    // recovery never collides with its successor's.
    assert_ne!(first, external_id(ITEM, 3));
    // A different work item never shares an id.
    assert_ne!(first, external_id("masoudghanbarii/spiral#114", 2));
}

#[test]
fn verification_external_id_keys_to_the_commit() {
    let first = verification_external_id(ITEM, SHA);
    assert_eq!(first, format!("spiral:{ITEM}:verify:{SHA}"));
    // Every push is a new cycle: the id follows the commit, so the
    // writes of a cycle share one id and two cycles never collide.
    assert_eq!(first, verification_external_id(ITEM, SHA));
    assert_ne!(first, verification_external_id(ITEM, OTHER_SHA));
}

#[test]
fn gh_permission_shape_is_what_retries() {
    assert!(is_permission(&forbidden()));
    assert!(is_permission(&GhError::Failed {
        stderr: "HTTP 403: Forbidden (github.com)".into()
    }));
    // Everything else is ground truth: surfaced, never retried.
    assert!(!is_permission(&not_found()));
    assert!(!is_permission(&GhError::Json("no".into())));
    assert!(!is_permission(&GhError::TimedOut { seconds: 30 }));
}

// ------------------------------------------------------------ publish

#[test]
fn started_publish_creates_the_spinner_under_its_external_id() {
    let gh = FakeGitHub::new();
    let id = external_id(ITEM, 1);
    let published = publish(&gh, &started_request(&id)).expect("the publish lands");
    assert_eq!(published.written, Ok(()), "the create is the write");
    let runs = gh.check_runs_of(REPO, SHA);
    assert_eq!(runs.len(), 1, "one run under the external id");
    assert_eq!(runs[0].status, "in_progress", "the spinner stands");
    assert_eq!(runs[0].conclusion, None);
    assert_eq!(runs[0].external_id.as_deref(), Some(id.as_str()));
    assert_eq!(runs[0].name, NAME);
    // The read came before the write, in the call order.
    let calls = gh.check_run_calls();
    assert_eq!(calls.len(), 2, "the recovery lists, then the create");
    assert_eq!(calls[0].call, "list");
    assert_eq!(calls[1].call, "create");
}

#[test]
fn interrupted_creation_recovers_without_duplicating() {
    // A prior create half-landed (the process died between GitHub
    // accepting and the answer coming back): the run stands
    // in_progress under the very external id. The retry must find it
    // and update by id - never a second create.
    let id = external_id(ITEM, 1);
    let gh =
        FakeGitHub::new().with_check_runs(REPO, SHA, vec![CheckRun::pending(7001, NAME, &id, SHA)]);
    let published = publish(&gh, &started_request(&id)).expect("the recovery lands");
    assert_eq!(published.written, Ok(()));
    assert_eq!(published.id, 7001, "the recovered run is updated in place");
    let calls = gh.check_run_calls();
    assert!(
        calls.iter().all(|call| call.call != "create"),
        "no duplicate create: {:?}",
        calls
    );
    assert_eq!(
        gh.check_runs_of(REPO, SHA).len(),
        1,
        "still exactly one run under the id"
    );
}

#[test]
fn delayed_pending_never_reopens_the_terminal() {
    // The verdict already delivered; a slow pending write arrives
    // after (a replay, a queue lag). The spinner must not come back.
    let id = external_id(ITEM, 1);
    let gh = FakeGitHub::new().with_check_runs(
        REPO,
        SHA,
        vec![CheckRun::completed(7002, NAME, &id, SHA, "success")],
    );
    let published = publish(&gh, &started_request(&id)).expect("the skip is a success");
    assert_eq!(
        published.written,
        Err(SkipReason::TerminalStands),
        "the delayed pending is skipped"
    );
    assert!(
        gh.check_run_calls().iter().all(|call| call.call == "list"),
        "nothing was written: {:?}",
        gh.check_run_calls()
    );
    assert_eq!(
        gh.check_runs_of(REPO, SHA)[0].status,
        "completed",
        "the delivered verdict stands"
    );
}

#[test]
fn failure_replay_never_downgrades_a_success() {
    // Recovery replays a failure write onto a run that already
    // concluded success: the success is the final fact and stays.
    let id = verification_external_id(ITEM, SHA);
    let gh = FakeGitHub::new().with_check_runs(
        REPO,
        SHA,
        vec![CheckRun::completed(7003, NAME, &id, SHA, "success")],
    );
    let request = Request {
        repo: REPO,
        name: NAME,
        external_id: &id,
        sha: SHA,
        phase: Phase::Failed,
        summary: "verification failed",
        stale: &[],
        attempts: ATTEMPTS,
    };
    let published = publish(&gh, &request).expect("the guard is a success");
    assert_eq!(
        published.written,
        Err(SkipReason::DowngradeGuard),
        "the downgrade is refused"
    );
    assert!(
        gh.check_run_calls().iter().all(|call| call.call == "list"),
        "nothing was written on the guarded replay"
    );
    assert_eq!(
        gh.check_runs_of(REPO, SHA)[0].conclusion.as_deref(),
        Some("success"),
        "the success stands"
    );
}

#[test]
fn matching_terminal_replay_is_a_noop() {
    // A terminal replay at the same conclusion carries no news.
    let id = verification_external_id(ITEM, SHA);
    let gh = FakeGitHub::new().with_check_runs(
        REPO,
        SHA,
        vec![CheckRun::completed(7004, NAME, &id, SHA, "failure")],
    );
    let request = Request {
        repo: REPO,
        name: NAME,
        external_id: &id,
        sha: SHA,
        phase: Phase::Failed,
        summary: "verification failed",
        stale: &[],
        attempts: ATTEMPTS,
    };
    let published = publish(&gh, &request).expect("the replay lands");
    assert_eq!(published.written, Err(SkipReason::AlreadyTerminal));
}

#[test]
fn a_success_recovers_a_cancelled_run() {
    // A run the supersede closed can still be recovered by a genuine
    // conclusion (an interrupted delivery, the pass finishing after
    // all): a success recovers any non-success terminal state.
    let id = verification_external_id(ITEM, SHA);
    let gh = FakeGitHub::new().with_check_runs(
        REPO,
        SHA,
        vec![CheckRun::completed(7005, NAME, &id, SHA, "cancelled")],
    );
    let request = Request {
        repo: REPO,
        name: NAME,
        external_id: &id,
        sha: SHA,
        phase: Phase::Succeeded,
        summary: "verification passed",
        stale: &[],
        attempts: ATTEMPTS,
    };
    let published = publish(&gh, &request).expect("the recovery lands");
    assert_eq!(published.written, Ok(()));
    assert_eq!(
        gh.check_runs_of(REPO, SHA)[0].conclusion.as_deref(),
        Some("success"),
        "the pass is the final fact for the id"
    );
}

#[test]
fn supersede_completes_a_pending_older_cycle() {
    // The previous push's spinner still runs when the new cycle
    // opens: it must be completed (cancelled), not left pending.
    let old_id = verification_external_id(ITEM, SHA);
    let new_id = verification_external_id(ITEM, OTHER_SHA);
    let stale = [Stale {
        sha: SHA,
        external_id: &old_id,
    }];
    let gh = FakeGitHub::new().with_check_runs(
        REPO,
        SHA,
        vec![CheckRun::pending(7006, NAME, &old_id, SHA)],
    );
    let request = Request {
        repo: REPO,
        name: NAME,
        external_id: &new_id,
        sha: OTHER_SHA,
        phase: Phase::Started,
        summary: "assessing the new push",
        stale: &stale,
        attempts: ATTEMPTS,
    };
    let published = publish(&gh, &request).expect("the publish lands");
    assert_eq!(
        published.superseded,
        vec![7006],
        "the superseded run is named"
    );
    assert_eq!(
        gh.check_runs_of(REPO, SHA)[0].status,
        "completed",
        "the stale spinner is closed"
    );
    assert_eq!(
        gh.check_runs_of(REPO, SHA)[0].conclusion.as_deref(),
        Some("cancelled"),
        "with the cancelled conclusion"
    );
    // The new cycle is its own run: in_progress, under its own id.
    let news = gh.check_runs_of(REPO, OTHER_SHA);
    assert_eq!(news.len(), 1);
    assert_eq!(news[0].status, "in_progress");
    assert_eq!(news[0].external_id.as_deref(), Some(new_id.as_str()));
}

#[test]
fn supersede_leaves_a_terminal_older_cycle_alone() {
    // An earlier cycle already at its verdict is finished work - the
    // supersede must not rewrite it.
    let old_id = verification_external_id(ITEM, SHA);
    let stale = [Stale {
        sha: SHA,
        external_id: &old_id,
    }];
    let gh = FakeGitHub::new().with_check_runs(
        REPO,
        SHA,
        vec![CheckRun::completed(7007, NAME, &old_id, SHA, "success")],
    );
    let request = Request {
        repo: REPO,
        name: NAME,
        external_id: &verification_external_id(ITEM, OTHER_SHA),
        sha: OTHER_SHA,
        phase: Phase::Started,
        summary: "assessing the new push",
        stale: &stale,
        attempts: ATTEMPTS,
    };
    let published = publish(&gh, &request).expect("the publish lands");
    assert!(
        published.superseded.is_empty(),
        "a terminal cycle is not superseded"
    );
    assert_eq!(
        gh.check_runs_of(REPO, SHA)[0].conclusion.as_deref(),
        Some("success"),
        "the older verdict stands untouched"
    );
}

#[test]
fn a_stale_cycle_on_the_own_commit_is_never_superseded() {
    // Defensive: a cycle keyed to the request's own commit is the
    // current one, never a stale predecessor.
    let id = verification_external_id(ITEM, SHA);
    let stale = [Stale {
        sha: SHA,
        external_id: &id,
    }];
    let gh = FakeGitHub::new();
    let request = Request {
        repo: REPO,
        name: NAME,
        external_id: &id,
        sha: SHA,
        phase: Phase::Started,
        summary: "assessing",
        stale: &stale,
        attempts: ATTEMPTS,
    };
    publish(&gh, &request).expect("the publish lands");
    assert_eq!(
        gh.check_run_calls()
            .iter()
            .filter(|call| call.call != "list")
            .count(),
        1,
        "only the create, no update on the own commit"
    );
}

#[test]
fn terminal_result_delivers_to_the_verified_commit() {
    // The branch moved forward while the assessment ran: the terminal
    // result still delivers to the commit it verifies (the request's
    // sha), never the branch's current head.
    let id = external_id(ITEM, 1);
    let gh = FakeGitHub::new();
    publish(&gh, &started_request(&id)).expect("the spinner lands on the head");
    let request = Request {
        repo: REPO,
        name: NAME,
        external_id: &id,
        sha: OTHER_SHA,
        phase: Phase::Succeeded,
        summary: "verification passed",
        stale: &[],
        attempts: ATTEMPTS,
    };
    let published = publish(&gh, &request).expect("the delivery lands");
    assert_eq!(published.written, Ok(()));
    let delivered = gh.check_runs_of(REPO, OTHER_SHA);
    assert_eq!(delivered.len(), 1, "the run answers on the verified commit");
    assert_eq!(delivered[0].head_sha, OTHER_SHA);
    assert_eq!(delivered[0].status, "completed");
    assert_eq!(delivered[0].conclusion.as_deref(), Some("success"));
    assert_eq!(delivered[0].external_id.as_deref(), Some(id.as_str()));
}

// ------------------------------------------------------- bounded retries

#[test]
fn permission_failure_retries_within_the_bound() {
    // Two scripted 403s under a three-attempt bound: the retries ride
    // the same bound - the list once, the create once - and land. The
    // failed attempts left no trace on GitHub; the successful ones are
    // what the record shows.
    let gh = FakeGitHub::new().with_check_run_failures(vec![forbidden(), forbidden()]);
    let published = publish(&gh, &started_request(&external_id(ITEM, 1)))
        .expect("the bound leaves room to land");
    assert_eq!(published.written, Ok(()));
    let calls = gh.check_run_calls();
    let creates = calls.iter().filter(|call| call.call == "create").count();
    assert_eq!(creates, 1, "one landed create, no duplicate");
    assert_eq!(calls.len(), 2, "one landed list, one landed create");
    assert_eq!(gh.check_runs_of(REPO, SHA).len(), 1, "exactly one run");
}

#[test]
fn permission_exhaustion_surfaces_the_bound() {
    // Three scripted 403s against the same bound: nothing is written,
    // the typed error carries the bound - the write is dropped
    // loudly, never silently.
    let gh = FakeGitHub::new().with_check_run_failures(vec![forbidden(), forbidden(), forbidden()]);
    let error = publish(&gh, &started_request(&external_id(ITEM, 1))).expect_err("the bound trips");
    match error {
        PublishError::Permission { attempts, .. } => assert_eq!(attempts, ATTEMPTS),
        other => panic!("a permission failure was asked for, got {other:?}"),
    }
    assert!(
        gh.check_runs_of(REPO, SHA).is_empty(),
        "exhausted attempts leave no half run"
    );
}

#[test]
fn anything_beyond_permission_surfaces_immediately() {
    // A dead repository (a 404 shape) is ground truth: surfaced at
    // once, no retry, and the error names exactly what failed.
    let gh = FakeGitHub::new().with_check_run_failures(vec![not_found()]);
    let error =
        publish(&gh, &started_request(&external_id(ITEM, 1))).expect_err("the failure rides");
    match error {
        PublishError::Gh(GhError::Failed { stderr }) => {
            assert!(stderr.contains("404"), "the real error rides: {stderr:?}");
        }
        other => panic!("a plain gh failure was asked for, got {other:?}"),
    }
    assert!(
        gh.check_run_calls().is_empty(),
        "the refused attempt reached nothing - no trace, no run"
    );
    assert!(gh.check_runs_of(REPO, SHA).is_empty());
}

#[test]
fn a_transient_refusal_retries_the_supersede_too() {
    // One scripted 403 under the three-attempt bound: the supersede's
    // recovery read retries, lands, and closes the stale spinner - the
    // bound guards every check-run call, supersede included.
    let old_id = verification_external_id(ITEM, SHA);
    let stale = [Stale {
        sha: SHA,
        external_id: &old_id,
    }];
    let gh = FakeGitHub::new()
        .with_check_runs(REPO, SHA, vec![CheckRun::pending(7008, NAME, &old_id, SHA)])
        .with_check_run_failures(vec![forbidden()]);
    let request = Request {
        repo: REPO,
        name: NAME,
        external_id: &verification_external_id(ITEM, OTHER_SHA),
        sha: OTHER_SHA,
        phase: Phase::Started,
        summary: "assessing the new push",
        stale: &stale,
        attempts: ATTEMPTS,
    };
    let published = publish(&gh, &request).expect("the retry lands");
    assert_eq!(published.superseded, vec![7008], "the stale spinner closed");
    assert_eq!(
        gh.check_runs_of(REPO, SHA)[0].conclusion.as_deref(),
        Some("cancelled")
    );
    assert_eq!(gh.check_runs_of(REPO, OTHER_SHA).len(), 1);
}

#[test]
fn an_exhausted_supersede_fails_the_publish() {
    // The supersede's read exhausts the whole bound: the publish
    // surfaces the failure (never a silent drop) - and nothing was
    // written anywhere, the stale spinner included.
    let old_id = verification_external_id(ITEM, SHA);
    let stale = [Stale {
        sha: SHA,
        external_id: &old_id,
    }];
    let gh = FakeGitHub::new()
        .with_check_runs(REPO, SHA, vec![CheckRun::pending(7008, NAME, &old_id, SHA)])
        .with_check_run_failures(vec![forbidden(), forbidden(), forbidden()]);
    let request = Request {
        repo: REPO,
        name: NAME,
        external_id: &verification_external_id(ITEM, OTHER_SHA),
        sha: OTHER_SHA,
        phase: Phase::Started,
        summary: "assessing the new push",
        stale: &stale,
        attempts: ATTEMPTS,
    };
    assert!(
        publish(&gh, &request).is_err(),
        "the exhausted bound surfaces"
    );
    // The stale spinner was never touched: its update rides behind
    // the read that tripped.
    assert_eq!(
        gh.check_runs_of(REPO, SHA)[0].status,
        "in_progress",
        "the stale run stands as it was"
    );
    assert!(gh.check_runs_of(REPO, OTHER_SHA).is_empty());
}

// -------------------------------------------------------------- executor

/// The pending `spiral/verify` status of the fixture item on `sha`.
fn pending_action(sha: &str) -> Action {
    Action::SetStatus {
        item: item(),
        repo: REPO.into(),
        sha: sha.into(),
        context: VERIFY_CONTEXT.to_string(),
        state: StatusState::Pending,
        description: VERIFY_DESCRIPTION.to_string(),
    }
}

/// The verdict `spiral/verify` status of the fixture item on `sha`.
fn verdict_action(sha: &str, state: StatusState) -> Action {
    Action::SetStatus {
        item: item(),
        repo: REPO.into(),
        sha: sha.into(),
        context: VERIFY_CONTEXT.to_string(),
        state,
        description: match state {
            StatusState::Success => "verification passed",
            _ => "verification failed",
        }
        .to_string(),
    }
}

const NOW: &str = "2026-12-14T00:02:00Z";
const FACTORY: &str = "ab12cd34ef56";

/// Execute one action in mode On through the real executor. The
/// dispatch rides the catalog's run context (issue #207): On mode,
/// unscoped.
fn exec(store: &TraceStore, gh: &FakeGitHub, action: &Action) -> Outcome {
    execute(
        action,
        &spiral_core::action_catalog::RunContext::new(spiral_core::factory::Mode::On),
        store,
        gh,
        &spiral_exec::agent::FakeAgentRunner::new(),
        &spiral_exec::prober::FakeProber::healthy(),
        "",
        &[],
        NOW,
        FACTORY,
        None,
    )
}

#[test]
fn the_pending_status_publishes_its_check_run_twin() {
    let store = store("twin");
    let gh = FakeGitHub::new();
    assert_eq!(exec(&store, &gh, &pending_action(SHA)), Outcome::Done);
    // The commit status happened exactly as before…
    assert_eq!(gh.statuses().len(), 1);
    // …and the check-run twin came with it: a spinner on the same
    // commit, under the cycle's stable external id.
    let runs = gh.check_runs_of(REPO, SHA);
    assert_eq!(runs.len(), 1, "one run for the cycle");
    assert_eq!(runs[0].status, "in_progress");
    assert_eq!(runs[0].name, NAME);
    assert_eq!(
        runs[0].external_id.as_deref(),
        Some(format!("spiral:{ITEM}:verify:{SHA}").as_str())
    );
}

#[test]
fn the_verdict_completes_the_twin_without_duplicating() {
    let store = store("verdict");
    let gh = FakeGitHub::new();
    assert_eq!(
        exec(&store, &gh, &pending_action(SHA)),
        Outcome::Done,
        "the pending opens the spinner"
    );
    assert_eq!(
        exec(&store, &gh, &verdict_action(SHA, StatusState::Success)),
        Outcome::Done,
        "the verdict completes the status"
    );
    let runs = gh.check_runs_of(REPO, SHA);
    assert_eq!(runs.len(), 1, "the verdict reuses the recovered run");
    assert_eq!(runs[0].status, "completed");
    assert_eq!(runs[0].conclusion.as_deref(), Some("success"));
}

#[test]
fn a_new_push_supersedes_the_older_spinner() {
    let store = store("supersede");
    let gh = FakeGitHub::new();
    // Cycle one: pending on the first sha, its spinner live.
    assert_eq!(exec(&store, &gh, &pending_action(SHA)), Outcome::Done);
    // Cycle two: a new push moved the head. The first cycle's spinner
    // must close (cancelled), not dangle pending forever.
    assert_eq!(exec(&store, &gh, &pending_action(OTHER_SHA)), Outcome::Done);
    let old = gh.check_runs_of(REPO, SHA);
    assert_eq!(old.len(), 1);
    assert_eq!(old[0].status, "completed", "the stale spinner closed");
    assert_eq!(old[0].conclusion.as_deref(), Some("cancelled"));
    let new = gh.check_runs_of(REPO, OTHER_SHA);
    assert_eq!(new.len(), 1, "the new cycle has its own run");
    assert_eq!(new[0].status, "in_progress");
}

#[test]
fn a_failing_twin_fails_the_action_and_records_the_error() {
    let store = store("failure");
    let action = pending_action(SHA);
    let key = action.key();
    let gh = FakeGitHub::new().with_check_run_failures(vec![forbidden(), forbidden(), forbidden()]);
    assert_eq!(exec(&store, &gh, &action), Outcome::Failed);
    // The commit status went through first - the twin alone failed.
    assert_eq!(gh.statuses().len(), 1);
    // The failure span: the attempt id, the typed error in attrs.error.
    let spans = store.read_item(&item()).spans;
    let failed = spans
        .iter()
        .find(|span| span.kind == "action_failed")
        .expect("the failure is recorded");
    assert_eq!(
        failed.id,
        span_id("spiral", &format!("action_failed:{key}:1"))
    );
    let error = failed
        .attrs
        .get("error")
        .and_then(serde_json::Value::as_str)
        .expect("attrs.error carries the typed error");
    assert!(
        error.contains("check run refused"),
        "the typed permission error surfaces: {error:?}"
    );
    // The bound spent itself before anything landed: no half run.
    assert!(gh.check_runs_of(REPO, SHA).is_empty());
}

#[test]
fn a_twin_failure_retries_on_a_later_pass() {
    // The first pass exhausts its permission bound; the executor marks
    // the key failed. The next pass - the executor's own bounded retry
    // machinery - lands the twin under the same stable external id.
    let store = store("retry");
    let action = pending_action(SHA);
    let gh = FakeGitHub::new().with_check_run_failures(vec![forbidden(), forbidden(), forbidden()]);
    assert_eq!(exec(&store, &gh, &action), Outcome::Failed);
    assert_eq!(
        exec(&store, &gh, &action),
        Outcome::Done,
        "the bound is spent; the later pass lands"
    );
    let runs = gh.check_runs_of(REPO, SHA);
    assert_eq!(runs.len(), 1, "one run in the end");
    assert_eq!(
        runs[0].external_id.as_deref(),
        Some(verification_external_id(ITEM, SHA).as_str())
    );
    // The trail: one failure span, then the done span, in that order.
    let trace = store.read_item(&item());
    let kinds: Vec<&str> = trace.spans.iter().map(|span| span.kind.as_str()).collect();
    assert_eq!(kinds, vec!["action_failed", "action_done"]);
}

#[test]
fn the_twin_recovers_through_the_stable_external_id() {
    let store = store("recovery");
    let action = pending_action(SHA);
    let key = action.key();
    // The resumed fake holds what an interrupted first attempt left:
    // the half-created run, in_progress under the cycle's external id.
    let gh = FakeGitHub::new().with_check_runs(
        REPO,
        SHA,
        vec![CheckRun::pending(
            7009,
            NAME,
            verification_external_id(ITEM, SHA).as_str(),
            SHA,
        )],
    );
    assert_eq!(exec(&store, &gh, &action), Outcome::Done);
    let runs = gh.check_runs_of(REPO, SHA);
    assert_eq!(runs.len(), 1, "no duplicate under the external id");
    assert_eq!(runs[0].id, 7009, "the recovered run updated in place");
    assert_eq!(runs[0].status, "in_progress");
    assert!(
        gh.check_run_calls()
            .iter()
            .all(|call| call.call != "create"),
        "the recovery never creates"
    );
    // The done span lands on the key exactly as a first attempt would.
    let spans = store.read_item(&item()).spans;
    let done = spans
        .iter()
        .find(|span| span.kind == "action_done")
        .expect("the action completed");
    assert_eq!(done.id, span_id("spiral", &format!("action_done:{key}:1")));
    assert_eq!(
        done.attrs.get("sha").and_then(serde_json::Value::as_str),
        Some(SHA)
    );
}
