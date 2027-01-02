//! Stop, resume and continue against the real runner loop (issue #4678):
//! the builder is a shell stub standing in for `opencode`, the store is a
//! temp home and GitHub is the fake. The stub's blocked run starts
//! helpers in process groups of their own, the shape the real builder
//! has, so "stopped" is checked against live pids.
#![cfg(unix)]

use spiral_core::intake::IntakeJob;
use spiral_core::run_control::{self as control, ControlAction};
use spiral_core::span::ItemRef;
use spiral_core::state::{fold, ItemState};
use spiral_exec::agent::OpenCodeRunner;
use spiral_exec::github::{FakeGitHub, Issue};
use spiral_exec::run_control::{held_path, owner_path, trail};
use spiral_exec::runner::{serve, JobQueue, RunnerConfig};
use spiral_store::trace::TraceStore;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REPO: &str = "octo/widget";

/// `block` in the stub's directory makes the next run hang with helpers;
/// `session` makes runs report a provider session.
const STUB: &str = r#"#!/bin/bash
dir="$(cd "$(dirname "$0")" && pwd)"
# A transcript read (`api get`) and a version probe are not builds.
[ "$1" = api ] && { echo '{"data":[]}'; exit 0; }
[ "$1" = --version ] && { echo 1.0.0; exit 0; }
printf '%s\n' "$*" | tr '\n' ' ' >> "$dir/argv.log"
printf '\n' >> "$dir/argv.log"
[ -f "$dir/session" ] && printf '{"sessionID":"ses_stub1"}\n'
[ -f "$dir/block" ] && echo halfway-through-the-parser
if [ -f "$dir/block" ]; then
  rm "$dir/block"
  set -m
  sleep 120 &
  echo $! >> "$dir/pids"
  bash -c 'set -m; sleep 120 & echo $! >> "$1/pids"; wait' _ "$dir" &
  echo $! >> "$dir/pids"
  echo $$ >> "$dir/pids"
  touch "$dir/blocked"
  wait
fi
exit 0
"#;

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after the epoch")
        .as_secs_f64()
}

fn item(number: u64) -> ItemRef {
    format!("{REPO}#{number}")
        .parse()
        .expect("owner/repo#issue")
}

fn job(number: u64) -> IntakeJob {
    IntakeJob {
        item: item(number),
        event: "issues".into(),
        action: "opened".into(),
        delivery: format!("del-{number}"),
        queued_epoch: now(),
        payload: None,
        owner: None,
        force_start: false,
        stage: String::new(),
        step: String::new(),
        model: None,
        runner: None,
    }
}

#[derive(Clone)]
struct Fixture {
    root: PathBuf,
    store: TraceStore,
}

impl Fixture {
    fn new(label: &str) -> Fixture {
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "spiral-run-control-{}-{label}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo")).expect("repo dir");
        std::fs::create_dir_all(root.join("home/runs")).expect("runs dir");
        let stub = root.join("opencode");
        std::fs::write(&stub, STUB).expect("stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("mode");
        std::fs::write(
            root.join("home/local.toml"),
            format!("opencode_path = \"{}\"\n", stub.display()),
        )
        .expect("local.toml");
        let store = TraceStore::open(root.join("home")).expect("store");
        Fixture { root, store }
    }

    fn flag(&self, name: &str) {
        std::fs::write(self.root.join(name), "").expect("flag");
    }

    fn argv(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("argv.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn pids(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("pids"))
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    fn state(&self, number: u64) -> Option<ItemState> {
        fold(&self.store.read_item(&item(number)).spans).state
    }

    /// A builder run's start on the trail.
    fn started(&self, number: u64, run: u64) {
        let spans = self.store.read_item(&item(number)).spans;
        let ts = spiral_core::archive::ts_after(&spans, now());
        let mut span = spiral_core::runner::run_started_span(
            &item(number),
            run,
            "issues",
            "opened",
            &[],
            "gone.log",
            &spiral_core::lifecycle::iso(Some(ts)).unwrap_or_default(),
            "test-factory",
            None,
            None,
            None,
            None,
            None,
        );
        span.attrs
            .insert(control::OWNER_LOCK_ATTR.into(), true.into());
        self.store.append(&span).expect("appends");
    }

    fn answer(&self, number: u64, kind: &str, run: u64, outcome: &str) {
        let spans = self.store.read_item(&item(number)).spans;
        let span = control::record(
            &item(number),
            spiral_core::archive::ts_after(&spans, now()),
            kind,
            run,
            1,
            &[(control::OUTCOME_ATTR, outcome)],
        );
        self.store.append(&span).expect("appends");
    }

    /// The lock a live runner holds on its run.
    fn owner(&self, number: u64, run: u64) -> std::fs::File {
        let path = owner_path(&self.store, &item(number), run);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        let file = std::fs::File::create(path).expect("lock file");
        file.try_lock().expect("free");
        file
    }

    /// What `POST /api/runs/{item}/{verb}` appends.
    fn request(&self, number: u64, action: ControlAction) -> Result<(), &'static str> {
        let spans = trail(&self.store, &item(number), &self.store.fleet_spans());
        let target = control::check(&spans, action).map_err(|(code, _)| code)?;
        let span = control::record(
            &item(number),
            spiral_core::archive::ts_after(&spans, now()),
            action.kind(),
            target.run,
            target.attempt,
            &[
                (control::REASON_ATTR, "wrong branch"),
                (control::FOLLOW_UP_ATTR, "keep the old flag"),
            ],
        );
        self.store.append(&span).expect("request appends");
        Ok(())
    }

    fn config(&self) -> RunnerConfig {
        let repos = BTreeMap::from([(
            REPO.to_string(),
            self.root.join("repo").to_string_lossy().into_owned(),
        )]);
        RunnerConfig {
            home: spiral_core::runner::RunnerHome {
                repos,
                login: "octo".into(),
                label: "agent-run".into(),
                marker: spiral_core::runner::DEFAULT_MARKER.into(),
                opencode_path: self.root.join("opencode").to_string_lossy().into_owned(),
                workspace_runners: Default::default(),
                runner_default: String::new(),
            },
            paused_models: Vec::new(),
            chain: vec!["stub/model".into()],
            run_minutes: 2,
            command_deadline_seconds: 60,
            continuation_window_seconds:
                spiral_core::continuation::DEFAULT_CONTINUATION_WINDOW_SECS,
            max_chained_continuations: spiral_core::continuation::DEFAULT_MAX_CHAINED_CONTINUATIONS,
            template: "Ship {{issue_title}}.{{follow_up_block}}".into(),
            instructions: Default::default(),
            factory_version: "test-factory".into(),
            ..base_config()
        }
    }

    /// Run the loop until `done`, at most `limit`.
    fn serve_until(
        &self,
        queue: &JobQueue,
        config: &RunnerConfig,
        limit: Duration,
        done: &mut dyn FnMut(&Fixture) -> bool,
    ) {
        let issue = |number: u64| Issue {
            number,
            state: "open".into(),
            title: format!("Issue {number}"),
            body: None,
            created_at: String::new(),
            updated_at: String::new(),
            closed_at: None,
            author: "octo".into(),
        };
        let github = FakeGitHub::new()
            .with_issue(REPO, 1, issue(1))
            .with_issue(REPO, 2, issue(2));
        let agent = OpenCodeRunner::from_home(&self.root.join("home"));
        let started = Instant::now();
        serve(
            queue,
            &github,
            &agent,
            &self.store,
            config,
            None,
            &mut || {
                std::thread::sleep(Duration::from_millis(20));
                done(self) || started.elapsed() > limit
            },
            &mut now,
            false,
            None,
        );
    }

    /// Queue two items and stop the first one's run mid-flight.
    fn stop_first_run(&self) -> (JobQueue, RunnerConfig) {
        self.flag("block");
        let config = self.config();
        let queue = JobQueue::new();
        queue.push(job(1));
        queue.push(job(2));
        // The operator is another thread: the runner's own is busy.
        let operator = self.clone();
        let request = std::thread::spawn(move || {
            let asked = Instant::now();
            while !operator.root.join("blocked").exists() {
                assert!(asked.elapsed() < Duration::from_secs(30), "no run");
                std::thread::sleep(Duration::from_millis(20));
            }
            // The helpers write their pids a moment after the flag.
            std::thread::sleep(Duration::from_millis(500));
            operator
                .request(1, ControlAction::Stop)
                .expect("stop accepted");
            assert_eq!(
                operator.state(1),
                Some(ItemState::Building),
                "accepted only"
            );
            assert_eq!(
                operator.request(1, ControlAction::Stop),
                Err("stop_pending")
            );
        });
        let mut settled = 0;
        self.serve_until(&queue, &config, Duration::from_secs(60), &mut |f| {
            // A few passes past the stop, so a held line had its chance.
            if f.state(1) == Some(ItemState::Stopped) {
                settled += 1;
            }
            settled > 10
        });
        request.join().expect("the operator thread");
        (queue, config)
    }
}

fn base_config() -> RunnerConfig {
    RunnerConfig {
        plugin_refs: Default::default(),
        plugin_catalog: None,
        identity_factory: None,
        identity_targets: Default::default(),
        identity_settings: None,
        scheduling: Default::default(),
        runbook: None,
        home: spiral_core::runner::RunnerHome {
            repos: Default::default(),
            login: String::new(),
            label: String::new(),
            marker: String::new(),
            opencode_path: String::new(),
            workspace_runners: Default::default(),
            runner_default: String::new(),
        },
        paused_models: Vec::new(),
        chain: Vec::new(),
        run_minutes: 1,
        command_deadline_seconds: 60,
        continuation_window_seconds: spiral_core::continuation::DEFAULT_CONTINUATION_WINDOW_SECS,
        max_chained_continuations: spiral_core::continuation::DEFAULT_MAX_CHAINED_CONTINUATIONS,
        quota_retries: 0,
        hold_resume: Default::default(),
        relay: Default::default(),
        template: String::new(),
        instructions: Default::default(),
        factory_version: String::new(),
        proxy: None,
        permissions: Default::default(),
        merge_manifest: None,
        catalog: None,
        efforts: BTreeMap::new(),
        effort: None,
        advisor: None,
        advisors: BTreeMap::new(),
        assignment: None,
        rotation: None,
        context: Default::default(),
        image_variant_name: None,
        image_compressed_size_bytes: None,
        skills: Default::default(),
        diff_guard: Default::default(),
        owner_directory: None,
        runner_selection: None,
        commit_attribution: None,
        delivery: Default::default(),
        backend: None,
        scan_mode: spiral_core::factory::Mode::Off,
        credential_binding: BTreeMap::new(),
        min_cli_versions: BTreeMap::new(),
        credit_ledger_home: None,
        usage_windows: Vec::new(),
    }
}

fn alive(pid: &str) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .expect("ps runs");
    let stat = String::from_utf8_lossy(&output.stdout);
    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
}

/// The issue numbers in the order the builder was started for them.
fn start_order(argv: &[String]) -> Vec<u64> {
    argv.iter()
        .filter_map(|line| {
            let after = line.split("agent octo/widget #").nth(1)?;
            after.split_whitespace().next()?.parse().ok()
        })
        .collect()
}

#[test]
fn stop_ends_the_whole_tree_and_holds_the_queue_across_a_restart() {
    let f = Fixture::new("stop");
    f.flag("session");
    let (queue, config) = f.stop_first_run();

    assert_eq!(f.state(1), Some(ItemState::Stopped));
    let pids = f.pids();
    assert_eq!(pids.len(), 4, "the stub and its three helpers: {pids:?}");
    let live: Vec<&String> = pids.iter().filter(|pid| alive(pid)).collect();
    assert!(live.is_empty(), "processes outlived the stop: {live:?}");
    let spans = f.store.read_item(&item(1)).spans;
    let ack = spans
        .iter()
        .find(|span| span.kind == control::STOP_ACKNOWLEDGED_KIND)
        .expect("acknowledged");
    assert_eq!(
        control::stop_outcome(ack),
        Some(control::StopOutcome::Stopped)
    );
    assert!(!spans.iter().any(|span| span.kind == "model_retry"));
    assert_eq!(f.request(1, ControlAction::Stop), Err("already_stopped"));
    assert_eq!(f.argv().len(), 1, "nothing ran past the held queue");
    assert_eq!(queue.len(), 1);
    assert!(held_path(&f.store).exists());

    // A restarted runner: a new, empty queue over the same store.
    let restarted = JobQueue::new();
    let mut passes = 0;
    f.serve_until(&restarted, &config, Duration::from_secs(20), &mut |_| {
        passes += 1;
        passes > 10
    });
    assert_eq!(restarted.len(), 1, "the held job came back once");
    assert_eq!(f.argv().len(), 1, "and it is still held");

    // Resume: the interrupted run first, then the queue drains.
    f.request(1, ControlAction::Resume)
        .expect("resume accepted");
    assert_eq!(f.state(1), Some(ItemState::Resuming));
    assert_eq!(f.request(1, ControlAction::Resume), Err("resume_in_flight"));
    assert_eq!(
        f.request(1, ControlAction::Continue),
        Err("resume_in_flight")
    );
    f.serve_until(&restarted, &config, Duration::from_secs(60), &mut |f| {
        f.argv().len() >= 3
    });
    assert_eq!(start_order(&f.argv()), [1, 1, 2]);
    let resumed = &f.argv()[1];
    assert!(resumed.contains("--session ses_stub1"), "{resumed}");
    assert!(!resumed.contains("--worktree"), "{resumed}");
    assert!(resumed.contains("Resumed after an operator stop"));
    let kinds: Vec<String> = f
        .store
        .read_item(&item(1))
        .spans
        .into_iter()
        .map(|span| span.kind)
        .collect();
    assert!(kinds.contains(&control::RESUME_ACKNOWLEDGED_KIND.to_string()));
    assert!(!held_path(&f.store).exists(), "nothing is held any more");
    assert_eq!(f.request(1, ControlAction::Stop), Err("run_finished"));
}

#[test]
fn continue_releases_the_queue_without_a_native_session() {
    let f = Fixture::new("continue");
    let (queue, config) = f.stop_first_run();
    assert_eq!(
        f.request(1, ControlAction::Resume),
        Err("native_resume_unavailable")
    );
    f.request(1, ControlAction::Continue)
        .expect("continue accepted");
    assert_eq!(f.state(1), Some(ItemState::Continued));
    f.serve_until(&queue, &config, Duration::from_secs(60), &mut |f| {
        f.argv().len() >= 3
    });
    assert_eq!(start_order(&f.argv()), [1, 1, 2]);
    let continued = &f.argv()[1];
    assert!(continued.contains(" --worktree=issue-1-"), "{continued}");
    assert!(!continued.contains("--session"), "{continued}");
    assert!(
        continued.contains("Continuing interrupted run"),
        "{continued}"
    );
    assert!(continued.contains("wrong branch"), "{continued}");
    assert!(continued.contains("keep the old flag"), "{continued}");
    assert!(
        continued.contains("halfway-through-the-parser"),
        "the interrupted run's transcript rides: {continued}"
    );
    assert!(!f
        .store
        .read_item(&item(1))
        .spans
        .iter()
        .any(|span| span.kind == control::RECOVERY_LOSS_WARNING_KIND));
}

/// Issue #4983: a continuation that cannot read what it continues says so,
/// on the trail, in the activity list and to the agent.
#[test]
fn a_continuation_without_its_transcript_warns_of_the_loss(
) -> Result<(), Box<dyn std::error::Error>> {
    let f = Fixture::new("lost");
    let (queue, config) = f.stop_first_run();
    std::fs::remove_dir_all(f.root.join("home/runs"))?;
    f.request(1, ControlAction::Continue)?;
    f.serve_until(&queue, &config, Duration::from_secs(60), &mut |f| {
        f.argv().len() >= 3
    });
    let continued = &f.argv()[1];
    assert!(
        continued.contains("transcript could not be read"),
        "{continued}"
    );
    let spans = f.store.read_item(&item(1)).spans;
    let shown: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == control::RECOVERY_LOSS_WARNING_KIND)
        .filter_map(spiral_core::activity_search::entry)
        .collect();
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert!(shown[0].note.contains("could not be read"), "{shown:?}");
    Ok(())
}

/// A run stopped before its agent ever ran had no transcript to lose.
#[test]
fn a_run_that_never_reached_its_agent_warns_of_nothing() -> Result<(), Box<dyn std::error::Error>> {
    let f = Fixture::new("no-turns");
    f.started(3, 7);
    f.answer(3, control::STOP_ACKNOWLEDGED_KIND, 7, "stopped");
    f.request(3, ControlAction::Continue)?;
    let queue = JobQueue::new();
    f.serve_until(&queue, &f.config(), Duration::from_secs(60), &mut |f| {
        !f.argv().is_empty()
    });
    assert!(!f.argv()[0].contains("could not be read"), "{:?}", f.argv());
    assert!(!f
        .store
        .read_item(&item(3))
        .spans
        .iter()
        .any(|span| span.kind == control::RECOVERY_LOSS_WARNING_KIND));
    Ok(())
}

#[test]
fn a_release_that_cannot_start_frees_the_queue() {
    let f = Fixture::new("unstarted");
    f.flag("session");
    let (queue, config) = f.stop_first_run();
    f.request(1, ControlAction::Resume)
        .expect("resume accepted");
    let no_checkout = RunnerConfig {
        home: spiral_core::runner::RunnerHome {
            repos: Default::default(),
            ..config.home.clone()
        },
        ..config.clone()
    };
    f.serve_until(&queue, &no_checkout, Duration::from_secs(20), &mut |f| {
        f.state(1) == Some(ItemState::Interrupted) && queue.is_empty()
    });
    assert_eq!(f.state(1), Some(ItemState::Interrupted));
    assert!(queue.is_empty(), "the queued item was dispatched");
    assert!(!held_path(&f.store).exists());
    assert_eq!(f.request(1, ControlAction::Resume), Ok(()));
}

/// An issue that cannot be read is retried, then answered: it never holds
/// the queue for good.
#[test]
fn a_release_whose_issue_stays_unreadable_gives_up() {
    let f = Fixture::new("unreadable");
    f.started(3, 7);
    f.answer(3, control::STOP_ACKNOWLEDGED_KIND, 7, "stopped");
    f.request(3, ControlAction::Continue).expect("accepted");
    let queue = JobQueue::new();
    let ahead = AtomicU64::new(0);
    let config = f.config();
    let agent = OpenCodeRunner::from_home(&f.root.join("home"));
    let began = Instant::now();
    serve(
        &queue,
        &FakeGitHub::new().with_failing_repo(REPO),
        &agent,
        &f.store,
        &config,
        None,
        &mut || {
            ahead.fetch_add(31, Ordering::Relaxed);
            f.state(3) == Some(ItemState::Interrupted) || began.elapsed() > Duration::from_secs(20)
        },
        &mut || now() + ahead.load(Ordering::Relaxed) as f64,
        false,
        None,
    );
    assert_eq!(f.state(3), Some(ItemState::Interrupted));
}

/// A stop on a run whose runner is gone is answered; while the owner
/// still holds the run, another runner on the same home says nothing.
#[test]
fn only_a_gone_owners_stop_is_settled_by_another_runner() {
    let f = Fixture::new("orphan");
    f.started(1, 7);
    let owner = f.owner(1, 7);
    f.request(1, ControlAction::Stop).expect("accepted");
    let queue = JobQueue::new();
    let mut passes = 0;
    f.serve_until(&queue, &f.config(), Duration::from_secs(20), &mut |_| {
        passes += 1;
        passes > 10
    });
    assert_eq!(f.state(1), Some(ItemState::Building), "the owner is alive");

    drop(owner);
    f.serve_until(&queue, &f.config(), Duration::from_secs(20), &mut |f| {
        f.state(1) == Some(ItemState::Stopped)
    });
    let spans = f.store.read_item(&item(1)).spans;
    let ack = spans
        .iter()
        .find(|span| span.kind == control::STOP_ACKNOWLEDGED_KIND)
        .expect("acknowledged");
    assert_eq!(
        ack.attrs.get("process").and_then(|v| v.as_str()),
        Some("not_observed")
    );
}

/// A runner that died between `run_started` and the acknowledgement.
#[test]
fn a_resume_its_runner_never_acknowledged_is_answered() {
    let f = Fixture::new("stranded");
    f.started(1, 7);
    f.answer(1, control::STOP_ACKNOWLEDGED_KIND, 7, "stopped");
    f.answer(1, control::RESUME_REQUESTED_KIND, 7, "");
    f.started(1, 8);
    drop(f.owner(1, 8));
    assert_eq!(f.state(1), Some(ItemState::Resuming));
    let queue = JobQueue::new();
    f.serve_until(&queue, &f.config(), Duration::from_secs(20), &mut |f| {
        f.state(1) == Some(ItemState::Interrupted)
    });
    assert_eq!(f.state(1), Some(ItemState::Interrupted));
}

/// A factory reload hands the waiting jobs over itself: the fresh runner
/// must not also restore them from the held file.
#[test]
fn a_reloaded_queue_does_not_restore_what_it_is_handed() {
    let f = Fixture::new("handoff");
    let (_, config) = f.stop_first_run();
    assert!(held_path(&f.store).exists());
    let fresh = JobQueue::new();
    fresh.expect_handoff();
    let mut passes = 0;
    f.serve_until(&fresh, &config, Duration::from_secs(20), &mut |_| {
        passes += 1;
        passes > 10
    });
    assert_eq!(fresh.len(), 0);
    fresh.push(job(2));
    assert_eq!(fresh.len(), 1, "one copy");
}

/// A reload hands a held line to a fresh runner; once those jobs have run,
/// a full restart must not run them again. `late` is the daemon's order (the
/// runner starts, then the jobs arrive), which the intake-off reload uses
/// before it runs the queue dry and drains.
#[test]
fn jobs_handed_over_by_a_reload_never_run_again_after_a_restart() {
    for late in [false, true] {
        let f = Fixture::new("adopt");
        let (old, config) = f.stop_first_run();
        // The hold ends with the job still queued and the file on disk.
        f.answer(1, control::CANCEL_KIND, 1, "cancel");
        let handed = old.drain_pending();
        assert_eq!(handed.len(), 1);
        assert!(held_path(&f.store).exists());

        let fresh = JobQueue::new();
        fresh.expect_handoff();
        let mut waiting = Some(handed);
        let mut passes = 0;
        let mut push = |queue: &JobQueue| {
            for (job, _) in waiting.take().into_iter().flatten() {
                queue.push(job);
            }
        };
        if !late {
            push(&fresh);
        }
        f.serve_until(&fresh, &config, Duration::from_secs(30), &mut |f| {
            passes += 1;
            if passes == 3 {
                push(&fresh);
            }
            f.argv().len() >= 2 && fresh.is_empty()
        });
        assert_eq!(start_order(&f.argv()), [1, 2], "late={late}");
        assert!(!held_path(&f.store).exists(), "late={late}");

        let restarted = JobQueue::new();
        let mut passes = 0;
        f.serve_until(&restarted, &config, Duration::from_secs(20), &mut |_| {
            passes += 1;
            passes > 10
        });
        assert_eq!(f.argv().len(), 2, "nothing ran twice, late={late}");
    }
}

// ------------------------------------- the ownership recheck (issue #4679)

/// Queue items 1 and 2, then `act` once the first run's builder hangs.
/// Runs until `done`.
fn during_first_run(
    f: &Fixture,
    act: fn(&Fixture),
    done: &mut dyn FnMut(&Fixture) -> bool,
) -> JobQueue {
    f.flag("block");
    let config = f.config();
    let queue = JobQueue::new();
    queue.push(job(1));
    queue.push(job(2));
    let other = f.clone();
    let actor = std::thread::spawn(move || {
        let asked = Instant::now();
        while !other.root.join("blocked").exists() {
            assert!(asked.elapsed() < Duration::from_secs(30), "no run");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(500));
        act(&other);
    });
    f.serve_until(&queue, &config, Duration::from_secs(60), done);
    actor.join().expect("the other thread");
    queue
}

fn ledger(f: &Fixture) -> PathBuf {
    f.root.join("home/ownership/items.json")
}

fn break_ledger(f: &Fixture) {
    std::fs::remove_file(ledger(f)).expect("ledger");
    std::fs::create_dir(ledger(f)).expect("a directory where the file was");
}

fn finished(f: &Fixture, status: &str) -> usize {
    f.store
        .fleet_spans()
        .iter()
        .filter(|span| {
            span.kind == "run_finished"
                && span.attrs.get("status").and_then(|v| v.as_str()) == Some(status)
        })
        .count()
}

fn assert_tree_gone(f: &Fixture) {
    let live: Vec<String> = f.pids().into_iter().filter(|pid| alive(pid)).collect();
    assert!(
        live.is_empty(),
        "processes outlived the interrupt: {live:?}"
    );
}

#[test]
fn a_takeover_interrupts_the_superseded_run_and_the_queue_runs_on() {
    let f = Fixture::new("takeover");
    during_first_run(
        &f,
        |f| {
            spiral_store::run_ownership::OwnershipStore::new(f.store.home())
                .claim(&item(1), "999", None, None, 1)
                .expect("takeover");
        },
        &mut |f| f.argv().len() >= 2 && finished(f, "success") >= 1,
    );
    assert_tree_gone(&f);
    assert_eq!(start_order(&f.argv()), [1, 2]);
    assert_eq!(finished(&f, "success"), 1, "only the second item's run");
    let spans = f.store.read_item(&item(1)).spans;
    assert!(spans.iter().any(|span| span.kind == "superseded_payload"));
    assert!(!spans.iter().any(|span| span.kind == "model_retry"));
}

/// An unreadable ledger interrupts the live run and starts no later one.
/// The waiting job stays in line and runs once the ledger reads again.
#[test]
fn an_unreadable_record_interrupts_and_never_wedges_the_queue() {
    let f = Fixture::new("noledger");
    let mut passes = 0;
    let queue = during_first_run(&f, break_ledger, &mut |f| {
        passes += u32::from(finished(f, "interrupted") >= 1);
        passes > 5
    });
    assert_tree_gone(&f);
    assert_eq!(f.argv().len(), 1, "no builder starts on an unread claim");
    assert_eq!(finished(&f, "success"), 0);
    assert_eq!(queue.len(), 1, "the waiting job is not spent");
    assert!(!held_path(&f.store).exists());

    std::fs::remove_dir(ledger(&f)).expect("repaired");
    f.serve_until(&queue, &f.config(), Duration::from_secs(60), &mut |f| {
        finished(f, "success") >= 1
    });
    assert_eq!(finished(&f, "success"), 1);
    assert_eq!(start_order(&f.argv()), [1, 2]);
}

/// Another claim finds the ledger corrupt and resets it: the live run is
/// interrupted as unreadable, never as taken over.
#[test]
fn a_ledger_reset_is_not_reported_as_a_takeover() {
    let f = Fixture::new("reset");
    during_first_run(
        &f,
        |f| {
            std::fs::write(ledger(f), "{half").expect("corrupt");
            spiral_store::run_ownership::OwnershipStore::new(f.store.home())
                .claim(&item(9), "999", None, None, 1)
                .expect("claim");
        },
        &mut |f| finished(f, "success") >= 1,
    );
    assert_eq!(finished(&f, "interrupted"), 1);
    let spans = f.store.read_item(&item(1)).spans;
    assert!(!spans.iter().any(|span| span.kind == "superseded_payload"));
}

/// The ledger lost between the dequeue and the claim: the run is on the
/// trail as interrupted and no builder starts.
#[test]
fn a_claim_that_cannot_persist_is_recorded_as_interrupted() {
    let f = Fixture::new("noclaim");
    std::fs::create_dir_all(ledger(&f)).expect("a directory where the file goes");
    let agent = OpenCodeRunner::from_home(&f.root.join("home"));
    spiral_exec::runner::run_one(
        &FakeGitHub::new(),
        &agent,
        &f.store,
        &f.config(),
        None,
        None,
        &job(1),
        5,
        None,
        &mut now,
    );
    assert!(f.argv().is_empty());
    assert_eq!(finished(&f, "interrupted"), 1);
    let spans = f.store.read_item(&item(1)).spans;
    assert!(spans.iter().any(|span| span.kind == "run_started"));
}

#[test]
fn a_corrupt_ledger_is_set_aside_and_work_runs() {
    let f = Fixture::new("corrupt");
    std::fs::create_dir_all(f.root.join("home/ownership")).expect("dir");
    std::fs::write(ledger(&f), "{half").expect("corrupt");
    let queue = JobQueue::new();
    queue.push(job(1));
    f.serve_until(&queue, &f.config(), Duration::from_secs(60), &mut |f| {
        finished(f, "success") >= 1
    });
    assert_eq!(finished(&f, "success"), 1);
    assert!(ledger(&f).with_extension("json.unreadable").exists());
}

/// The leftover of a runner that crashed: its builder is still alive.
fn leftover(f: &Fixture, number: u64, run: u64) -> std::process::Child {
    use std::os::unix::process::CommandExt as _;
    let child = std::process::Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .expect("sleep");
    let started = std::process::Command::new("ps")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .args(["-o", "lstart=", "-p", &child.id().to_string()])
        .output()
        .expect("ps");
    let path = spiral_exec::run_recheck::record_path(&f.store, &item(number), run);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    let record = spiral_exec::run_recheck::ProcessRecord {
        item: item(number),
        run,
        pid: child.id(),
        started: String::from_utf8_lossy(&started.stdout).trim().to_string(),
        boot: spiral_exec::run_recheck::boot_id().expect("boot id"),
        members: Vec::new(),
    };
    std::fs::write(path, serde_json::to_vec(&record).expect("json")).expect("record");
    child
}

#[test]
fn the_next_start_ends_a_turn_that_was_left_running() {
    for unconfirmed in [false, true] {
        let f = Fixture::new("leftover");
        f.started(1, 7);
        f.request(1, ControlAction::Stop).expect("accepted");
        if unconfirmed {
            f.answer(1, control::STOP_ACKNOWLEDGED_KIND, 7, "unconfirmed");
        }
        drop(f.owner(1, 7));
        let mut child = leftover(&f, 1, 7);
        let reaper = std::thread::spawn(move || child.wait().expect("wait"));
        f.serve_until(
            &JobQueue::new(),
            &f.config(),
            Duration::from_secs(30),
            &mut |f| f.state(1) == Some(ItemState::Stopped),
        );
        assert!(!reaper.join().expect("reaper").success(), "killed");
        assert_eq!(f.state(1), Some(ItemState::Stopped), "{unconfirmed}");
    }
}

#[test]
fn a_live_owners_recorded_process_is_left_alone() {
    let f = Fixture::new("liveowner");
    let _owner = f.owner(1, 7);
    let mut child = leftover(&f, 1, 7);
    let mut passes = 0;
    f.serve_until(
        &JobQueue::new(),
        &f.config(),
        Duration::from_secs(20),
        &mut |_| {
            passes += 1;
            passes > 3
        },
    );
    assert!(child.try_wait().expect("wait").is_none(), "still running");
    child.kill().expect("kill");
    child.wait().expect("wait");
}

#[test]
fn a_run_its_dead_runner_left_open_is_closed_as_interrupted() {
    let f = Fixture::new("abandoned");
    f.started(1, 7);
    drop(f.owner(1, 7));
    f.started(2, 8);
    let _live = f.owner(2, 8);
    let mut passes = 0;
    f.serve_until(
        &JobQueue::new(),
        &f.config(),
        Duration::from_secs(20),
        &mut |_| {
            passes += 1;
            passes > 3
        },
    );
    let folded = |number| fold(&trail(&f.store, &item(number), &f.store.fleet_spans())).state;
    assert_eq!(folded(1), Some(ItemState::Interrupted));
    assert_eq!(folded(2), Some(ItemState::Building), "its runner is alive");
}
