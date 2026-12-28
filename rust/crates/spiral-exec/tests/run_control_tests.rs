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
use spiral_exec::run_control::{held_path, trail};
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
printf '%s\n' "$*" | tr '\n' ' ' >> "$dir/argv.log"
printf '\n' >> "$dir/argv.log"
[ -f "$dir/session" ] && printf '{"sessionID":"ses_stub1"}\n'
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
            chain: vec!["stub/model".into()],
            run_minutes: 2,
            command_deadline_seconds: 60,
            template: "Ship {{issue_title}}.{{follow_up_block}}".into(),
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
        chain: Vec::new(),
        run_minutes: 1,
        command_deadline_seconds: 60,
        quota_retries: 0,
        hold_resume: Default::default(),
        template: String::new(),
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
    assert!(continued.contains("--worktree"), "{continued}");
    assert!(!continued.contains("--session"), "{continued}");
    assert!(
        continued.contains("Continuing interrupted run"),
        "{continued}"
    );
    assert!(continued.contains("wrong branch"), "{continued}");
    assert!(continued.contains("keep the old flag"), "{continued}");
}

#[test]
fn a_release_that_cannot_start_goes_back_to_stopped() {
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
        f.state(1) == Some(ItemState::Stopped)
    });
    assert_eq!(f.state(1), Some(ItemState::Stopped));
    assert_eq!(f.argv().len(), 1, "the queued item never jumped the hold");
    assert_eq!(f.request(1, ControlAction::Resume), Ok(()));
}

/// A stop on a run whose runner is gone is answered, never left pending.
#[test]
fn a_stop_with_no_live_run_is_settled_and_says_it_saw_no_process() {
    let f = Fixture::new("orphan");
    let started = spiral_core::runner::run_started_span(
        &item(1),
        7,
        "issues",
        "opened",
        &[],
        "orphan.log",
        "2026-01-01T00:00:00+00:00",
        "test-factory",
        None,
        None,
        None,
        None,
        None,
    );
    f.store.append(&started).expect("appends");
    f.request(1, ControlAction::Stop).expect("accepted");
    let queue = JobQueue::new();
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
