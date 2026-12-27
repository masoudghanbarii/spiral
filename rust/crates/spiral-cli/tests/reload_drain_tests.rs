//! The hot-reload and drain pieces (issue #155) offline: the definition
//! watcher reads a real `factory/` under a temp checkout, and the
//! stream's change checks run on the scripted fakes of
//! `spiral-exec::stream`. The full `run_with` reload cycle stays
//! untested here - the shipped opener is a real `curl` child, and a
//! clean drain joins the runner thread it cannot fake in-process - so
//! the cycle is built from the pieces these tests pin: the watcher's
//! poll, the loop's frame-boundary checks, and the runner's drain
//! (`spiral-exec/tests/runner_loop_tests.rs`, the drain section).

use spiral_cli::intake::{stream_loop, FactoryWatch, LoopFrame, LoopHooks};
use spiral_core::factory::Mode;
use spiral_exec::stream::{FakeEventSource, FakeEventSourceFactory};
use spiral_store::intake_admissions::IntakeAdmissionStore;
use spiral_store::intake_claims::IntakeClaimStore;
use spiral_store::trace::TraceStore;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp path; cleaned up by each test's own remove_dir_all.
fn temp_dir(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-reload-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// The checkout's definition, the intake-tests pair (proven valid): a
/// chain of `"test/model"` the change tests retarget.
const FACTORY_TOML: &str = r#"schema = 1
trusted_authors = ["masoudghanbarii"]

[modes]            # off | shadow | on  (ADR-0001, D10)
verify = "off"
release = "off"
rollback = "off"
improve = "off"
intake = "on"

[promotion]
after = 5

[budgets]
retries_per_item = 3
run_minutes = 60
runs_per_hour = 10

[models]
chain = ["test/model"]

[release]
quiet_minutes = 5

[watch]
minutes = 10

[improve]
max_open = 5
trial_items = 2

[frozen]
paths = ["scripts/ci.sh"]

[[target]]
repo = "masoudghanbarii/spiral"
default_branch = "master"
release = "tag"
cd = false
"#;

const INVARIANTS_TOML: &str = r#"schema = 1

[ceilings]
retries_per_item = 5
run_minutes = 90
runs_per_hour = 20
improve_max_open = 10

[frozen]
paths = ["scripts/ci.sh"]
"#;

/// A checkout under `root` holding `factory_toml` as the definition.
fn write_checkout(root: &Path, factory_toml: &str) {
    let factory_dir = root.join("factory");
    std::fs::create_dir_all(&factory_dir).unwrap();
    std::fs::write(factory_dir.join("factory.toml"), factory_toml).unwrap();
    std::fs::write(factory_dir.join("invariants.toml"), INVARIANTS_TOML).unwrap();
}

/// The definition's version, the way the daemon stamps it.
fn version_of(root: &Path) -> String {
    match spiral_store::factory_files::load_factory(root) {
        Ok((_, _, version)) => version,
        Err(e) => panic!("the checkout under {root:?} loads not: {e:?}"),
    }
}

/// The fleet-level span kinds of a store, in order.
fn fleet_kinds(store: &TraceStore) -> Vec<String> {
    store
        .fleet_spans()
        .iter()
        .map(|span| span.kind.clone())
        .collect()
}

/// A clock that moves: every call one epoch later. The store refuses a
/// span whose id it already holds (`kind|ts`), so a watcher asked twice
/// needs two distinct stamps - a frozen clock would silently drop the
/// trail's second span.
fn ticking_clock() -> Box<dyn FnMut() -> f64> {
    let mut tick = 1000.0f64;
    Box::new(move || {
        tick += 10.0;
        tick
    })
}

/// The factory body with the model chain retargeted (a hash change).
fn changed_chain() -> String {
    FACTORY_TOML.replace("chain = [\"test/model\"]", "chain = [\"test/model2\"]")
}

// ------------------------------------------------------------------ the watch

#[test]
fn the_watcher_offers_a_clean_change_and_repeats_until_adopted() {
    let home = temp_dir("watch-home");
    let root = temp_dir("watch-root");
    write_checkout(&root, FACTORY_TOML);
    std::fs::create_dir_all(&home).unwrap();
    let store = TraceStore::open(&home).unwrap();
    let current = version_of(&root);
    let mut watch = FactoryWatch::new(&home, &root, &current, &store, ticking_clock());

    // The unchanged definition: carry on, nothing offered.
    assert!(!watch.poll(), "the unchanged definition is never a change");
    assert!(watch.take_candidate().is_none());

    // The changed definition, loading cleanly: a candidate, with the
    // new chain and the new version in hand.
    write_checkout(&root, &changed_chain());
    assert!(watch.poll(), "a clean change is a candidate");
    let (factory, version) = watch.take_candidate().expect("the candidate");
    assert_eq!(factory.models.chain, vec!["test/model2".to_string()]);
    assert_ne!(version, current, "the change is a new version");

    // The baseline moves only when the cycle adopts, not when it takes:
    // until then the same candidate waits, the next poll re-offers it.
    assert!(
        watch.poll(),
        "the change waits for the adoption, not the take"
    );
    assert!(watch.take_candidate().is_some());

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_rejected_reload_says_itself_once_rearms_and_never_offers() {
    let home = temp_dir("reject-home");
    let root = temp_dir("reject-root");
    write_checkout(&root, FACTORY_TOML);
    std::fs::create_dir_all(&home).unwrap();
    let store = TraceStore::open(&home).unwrap();
    let current = version_of(&root);
    let mut watch = FactoryWatch::new(&home, &root, &current, &store, ticking_clock());

    // A mid-edit state that does not parse: rejected, no candidate, and
    // the full problem list in the trail.
    let broken = FACTORY_TOML.replace("verify = \"off\"", "verify = \"sideways\"");
    write_checkout(&root, &broken);
    assert!(!watch.poll(), "a failing load is never a change");
    assert!(watch.take_candidate().is_none());
    let rejected = fleet_kinds(&store)
        .iter()
        .filter(|kind| kind.as_str() == "factory_reload_rejected")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(rejected.len(), 1, "{rejected:?}");
    let span = store
        .fleet_spans()
        .into_iter()
        .find(|span| span.kind == "factory_reload_rejected")
        .expect("the rejection span");
    let errors = span
        .attrs
        .get("errors")
        .and_then(|value| value.as_array())
        .expect("the rejection names its errors");
    assert!(
        errors
            .iter()
            .any(|e| e.as_str().unwrap_or_default().contains("sideways")),
        "the named errors are the load's own: {errors:?}"
    );

    // The same broken state is never announced twice (the once-per-
    // distinct-state guard).
    assert!(!watch.poll());
    let rejected = fleet_kinds(&store)
        .iter()
        .filter(|kind| kind.as_str() == "factory_reload_rejected")
        .count();
    assert_eq!(rejected, 1, "the unchanged failing state stays silent");

    // Recovering to the running definition re-arms the guard.
    write_checkout(&root, FACTORY_TOML);
    assert!(!watch.poll());

    // A different broken state is named once again (a distinct state).
    let broken_two = FACTORY_TOML.replace("[models]", "surprise = true\n[models]");
    write_checkout(&root, &broken_two);
    assert!(!watch.poll());
    let rejected = fleet_kinds(&store)
        .iter()
        .filter(|kind| kind.as_str() == "factory_reload_rejected")
        .count();
    assert_eq!(rejected, 2, "a distinct failing state says itself once");

    drop(watch);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_fail_closed_account_directory_is_a_rejected_reload() {
    // The issue #126 rules hold at reload time too: the new definition
    // cannot be adopted over an account directory that fails closed,
    // while a resolution the directory merely lacks is load-time
    // history (the events are rejected with the named reason).
    let home = temp_dir("owner-home");
    let root = temp_dir("owner-root");
    write_checkout(&root, FACTORY_TOML);
    std::fs::create_dir_all(&home).unwrap();
    let store = TraceStore::open(&home).unwrap();
    let current = version_of(&root);
    let mut watch = FactoryWatch::new(&home, &root, &current, &store, ticking_clock());

    // A resolution the directory lacks: offered (never silently
    // substituted - the gates reject that target's events by reason).
    let owned = FACTORY_TOML.replace("cd = false", "cd = false\nowner = \"who@example.com\"");
    write_checkout(&root, &owned);
    assert!(
        watch.poll(),
        "an unresolvable owner is not a rejection; the gates say no"
    );
    assert!(watch.take_candidate().is_some());

    // A fresh watcher on the same current baseline, a changed definition
    // still carrying its target owner (so the resolution rules run), and
    // an account directory that fails closed (a document of another
    // schema): rejected, no candidate, the trail says why.
    let owned = version_of(&root); // the owned definition is the baseline now
    let mut watch = FactoryWatch::new(&home, &root, &owned, &store, ticking_clock());
    let owned_change =
        changed_chain().replace("cd = false", "cd = false\nowner = \"who@example.com\"");
    write_checkout(&root, &owned_change);
    std::fs::create_dir_all(home.join("owner_directory")).unwrap();
    std::fs::write(
        home.join("owner_directory/accounts.json"),
        "{\"schema\": 9}",
    )
    .unwrap();
    assert!(!watch.poll(), "a fail-closed directory never adopts");
    assert!(watch.take_candidate().is_none());
    let span = store
        .fleet_spans()
        .into_iter()
        .find(|span| span.kind == "factory_reload_rejected")
        .expect("the rejection span");
    let errors = span
        .attrs
        .get("errors")
        .and_then(|value| value.as_array())
        .expect("the errors array");
    assert!(
        errors
            .iter()
            .any(|e| e.as_str().unwrap_or_default().contains("account directory")),
        "the rejection names the directory: {errors:?}"
    );

    drop(watch);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_intake_off_change_is_offered_for_the_stop_cycle() {
    // The stop-cycle trigger: the reloaded definition turns the intake
    // off - a clean candidate the daemon's cycle handles by stopping,
    // after the drained runs land.
    let home = temp_dir("off-home");
    let root = temp_dir("off-root");
    write_checkout(&root, FACTORY_TOML);
    std::fs::create_dir_all(&home).unwrap();
    let store = TraceStore::open(&home).unwrap();
    let current = version_of(&root);
    let mut watch = FactoryWatch::new(&home, &root, &current, &store, ticking_clock());

    let off = FACTORY_TOML.replace("intake = \"on\"", "intake = \"off\"");
    write_checkout(&root, &off);
    assert!(watch.poll(), "the off change is an offered candidate");
    let (factory, _) = watch.take_candidate().expect("the candidate");
    assert_eq!(factory.modes.intake, Mode::Off);

    drop(watch);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_dead_pair_section_is_diagnosed_not_rejected() {
    // The cross-field diagnostics (issue #155) are warnings, never
    // rejections: the dead section is offered like any other clean
    // change, with its story on stderr.
    let home = temp_dir("dead-home");
    let root = temp_dir("dead-root");
    write_checkout(&root, FACTORY_TOML);
    std::fs::create_dir_all(&home).unwrap();
    let store = TraceStore::open(&home).unwrap();
    let current = version_of(&root);
    let mut watch = FactoryWatch::new(&home, &root, &current, &store, ticking_clock());

    let dead = FACTORY_TOML.replace(
        "[models]",
        "[quality_budget]\nmetrics = [{name = \"lint_suppressions\", limit = 4}]\n[models]",
    );
    write_checkout(&root, &dead);
    assert!(watch.poll(), "a warning never rejects");
    assert!(watch.take_candidate().is_some());

    drop(watch);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&root);
}

// ------------------------------------------------------------------ the stream

/// The webhook body the tests sign: issue `issue` of the watched repo,
/// opened by the trusted author.
fn body(issue: u64) -> String {
    format!(
        "{{\"action\":\"opened\",\"sender\":{{\"login\":\"masoudghanbarii\"}},\
         \"repository\":{{\"full_name\":\"masoudghanbarii/spiral\"}},\
         \"issue\":{{\"number\":{issue}}}}}"
    )
}

/// One smee-style SSE `data:` line over the exact canonical body bytes.
fn envelope_line(delivery: &str, issue: u64, signature: &str) -> String {
    format!(
        "data: {{\"headers\":{{\"x-github-event\":\"issues\",\
         \"x-github-delivery\":\"{delivery}\",\
         \"x-hub-signature-256\":\"sha256={signature}\"}},\"body\":{}}}",
        body(issue)
    )
}

/// `sha256(redaction-probe-secret-key-42, body(40))`, computed offline.
const D40: &str = "4e698f04ce17bb26f64c2297cac7d236b71d8a0bf2aac66221ccef66d8816ca0";
const HOOK_SECRET: &str = "redaction-probe-secret-key-42";

#[test]
fn a_change_seen_at_a_judged_frame_ends_the_stream_without_an_error() {
    // One signed event, judged - then the watcher says changed. The
    // cycle's clean end carries no `stream_error` span: the connection
    // was healthy, and no reconnect ever ran.
    let home = temp_dir("frame-home");
    let root = temp_dir("frame-root");
    write_checkout(&root, FACTORY_TOML);
    std::fs::create_dir_all(&home).unwrap();
    let store = TraceStore::open(&home).unwrap();
    let claims = IntakeClaimStore::open(&home).unwrap();

    let source = FakeEventSource::new([envelope_line("del-frame", 40, D40), String::new()]);
    let opener = FakeEventSourceFactory::new([Some(source)]);

    // Epochs: 10.0 opens, 11.0 judges - and the clock runs out the
    // moment anything beyond the judged frame happens.
    let epochs = Rc::new(RefCell::new(VecDeque::from(vec![10.0, 11.0])));
    let mut now_fn = {
        let epochs = Rc::clone(&epochs);
        move || {
            epochs
                .borrow_mut()
                .pop_front()
                .expect("the script ran out of epochs")
        }
    };
    let sleeps = Rc::new(RefCell::new(Vec::new()));
    let mut sleep_fn = {
        let sleeps = Rc::clone(&sleeps);
        move |seconds: u64| sleeps.borrow_mut().push(seconds)
    };
    let mut stop_fn = || false;
    // Poll #1 is the outer loop top (false), poll #2 the judged frame
    // boundary (true): two polls, then the loop must be over.
    let polls = Rc::new(RefCell::new(0u32));
    let polls_in = Rc::clone(&polls);
    let mut changed = move || {
        let mut n = polls_in.borrow_mut();
        *n += 1;
        *n >= 2
    };
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: Some(&mut changed),
    };
    let (factory, _, version) = spiral_store::factory_files::load_factory(&root).unwrap();
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = IntakeAdmissionStore::open(&home).unwrap();
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: &version,
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);

    // The event was judged and queued before the check, the trail has
    // the open and never an error or a recovery, and exactly two polls
    // ran (one reconnect would have polled a third time).
    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.queue[0].delivery, "del-frame");
    assert_eq!(state.queue[0].queued_epoch, 11.0);
    let kinds = fleet_kinds(&store);
    assert!(
        kinds.contains(&"stream_open".to_string()),
        "the cycle's stream opened: {kinds:?}"
    );
    assert!(
        !kinds.contains(&"stream_error".to_string()),
        "a deliberate drain is no error: {kinds:?}"
    );
    assert!(
        !kinds.contains(&"stream_recovered".to_string()),
        "no reconnect ran: {kinds:?}"
    );
    assert_eq!(*polls.borrow(), 2, "the loop ended at the boundary");

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_change_seen_at_the_reconnect_ends_the_cycle_without_a_second_error() {
    // The break is real (the transport broke; one `stream_error` span
    // stands); the watcher's true at the next loop top ends the cycle
    // with no reconnect and no further spans.
    let home = temp_dir("reconnect-home");
    let root = temp_dir("reconnect-root");
    write_checkout(&root, FACTORY_TOML);
    std::fs::create_dir_all(&home).unwrap();
    let store = TraceStore::open(&home).unwrap();
    let claims = IntakeClaimStore::open(&home).unwrap();

    let first = FakeEventSource::new_broken(
        [envelope_line("del-break", 40, D40), String::new()],
        "curl_exit_7",
    );
    // A scripted second source the loop must never reach.
    let opener = FakeEventSourceFactory::new([
        Some(first),
        Some(FakeEventSource::new(Vec::<String>::new())),
    ]);

    let epochs = Rc::new(RefCell::new(VecDeque::from(vec![10.0, 11.0, 12.0])));
    let mut now_fn = {
        let epochs = Rc::clone(&epochs);
        move || {
            epochs
                .borrow_mut()
                .pop_front()
                .expect("the script ran out of epochs")
        }
    };
    let sleeps = Rc::new(RefCell::new(Vec::new()));
    let mut sleep_fn = {
        let sleeps = Rc::clone(&sleeps);
        move |seconds: u64| sleeps.borrow_mut().push(seconds)
    };
    let mut stop_fn = || false;
    // Poll #1: the loop top before the open. Poll #2: the judged frame
    // boundary (false - the change is not adopted mid-frame here).
    // Poll #3: the loop top after the break (true).
    let polls = Rc::new(RefCell::new(0u32));
    let polls_in = Rc::clone(&polls);
    let mut changed = move || {
        let mut n = polls_in.borrow_mut();
        *n += 1;
        *n >= 3
    };
    let mut hooks = LoopHooks {
        now: &mut now_fn,
        sleep: &mut sleep_fn,
        stop: &mut stop_fn,
        factory_changed: Some(&mut changed),
    };
    let (factory, _, version) = spiral_store::factory_files::load_factory(&root).unwrap();
    let owners = spiral_core::owners::TargetOwners::default();
    let admissions = IntakeAdmissionStore::open(&home).unwrap();
    let frame = LoopFrame {
        store: &store,
        claims: &claims,
        admissions: &admissions,
        factory: &factory,
        version: &version,
        owners: &owners,
        definition: "test-checkout",
        sync: None,
        plugins: None,
    };
    let state = stream_loop(&opener, HOOK_SECRET, &frame, &mut hooks, None);

    // The judged event queued; exactly one error span (the break
    // itself), no recovery, no second open.
    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.queue[0].delivery, "del-break");
    let kinds = fleet_kinds(&store);
    assert_eq!(
        kinds
            .iter()
            .filter(|k| k.as_str() == "stream_error")
            .count(),
        1,
        "one error for the break, none for the reload: {kinds:?}"
    );
    assert!(!kinds.contains(&"stream_recovered".to_string()));
    assert!(
        !opener.is_exhausted(),
        "the second scripted source was never opened"
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&root);
}
