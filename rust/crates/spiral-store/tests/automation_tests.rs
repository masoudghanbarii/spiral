//! Acceptance tests for the automation store (issue #101): batched
//! credential validation, the optimistic apply (first writer wins),
//! subscription-preserving rebinds, rotation that keeps prior plans
//! valid, monitor provisioning outside the row lock, view-sync
//! conflicts, lock staleness, and owner-only permissions.

use spiral_core::automation::{
    read_document, ApplyError as StoreApplyError, BindingSpec, CredentialEntry, LiveAutomation,
    LiveState, VersionRecord,
};
use spiral_core::automation_yaml::Yaml;
use spiral_store::automation_store::{AutomationStore, MonitorPlan, StoreError};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A temporary store home, unique per construction (process id +
/// counter), removed on drop — even when the test body panics.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-automation-test-{}-{}-{label}",
            std::process::id(),
            id
        ));
        TempHome { path }
    }

    fn store(&self) -> AutomationStore {
        AutomationStore::open(&self.path).expect("fresh store opens")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            std::fs::remove_dir_all(&self.path).ok();
        }
    }
}

/// A state with one known model source and one index credential.
fn seeded() -> LiveState {
    let mut state = LiveState::empty();
    state.known_model_sources.push("glm-5.3-flash".to_string());
    state.credentials.push(CredentialEntry {
        id: "gh-token".to_string(),
        fingerprint: "f0".to_string(),
        rotated_at: 0.0,
    });
    state
}

/// One live automation that matches [`DOC`].
fn live(name: &str, kind: &str, owner: &str) -> LiveAutomation {
    LiveAutomation {
        name: name.to_string(),
        kind: kind.to_string(),
        enabled: true,
        settings: Vec::new(),
        bindings: vec![BindingSpec {
            target: "repo:org/repo".to_string(),
            pinned: true,
            role: "primary".to_string(),
        }],
        owner: owner.to_string(),
        model_source: Some("glm-5.3-flash".to_string()),
        credentials: vec!["gh-token".to_string()],
        subscriptions: Vec::new(),
        versions: vec![VersionRecord {
            version: 1,
            credentials: vec!["gh-token".to_string()],
            revoked: false,
        }],
        views: Vec::new(),
        api_only: Vec::new(),
        flags: Vec::new(),
    }
}

fn doc(text: &str) -> spiral_core::automation::AutomationDoc {
    read_document(text).expect("document parses")
}

const DOC: &str = "automations:\n  - name: nightly\n    kind: sweep\n    bindings:\n      - target: repo:org/repo\n        pinned: true\n        role: primary\n    owner: masoud\n    model:\n      source: glm-5.3-flash\n    credentials:\n      - gh-token\n";

#[test]
fn credential_validation_is_a_batched_read() {
    let home = TempHome::new("batched-credentials");
    let store = home.store();
    let mut state = seeded();
    let hundred: Vec<String> = (0..100).map(|i| format!("cred-{i}")).collect();
    for id in &hundred {
        state.credentials.push(CredentialEntry {
            id: id.clone(),
            fingerprint: "f".to_string(),
            rotated_at: 0.0,
        });
    }
    state.credentials.push(CredentialEntry {
        id: "unknown-ref".to_string(),
        fingerprint: String::new(),
        rotated_at: 0.0,
    });
    state.credentials.pop(); // one hundred + gh-token + ci-token
    store.save(&state, 0).expect("seed");

    // One hundred refs, ONE index read — credential validation is
    // batched, never an N+1 (issue #101).
    let mut queries = 0;
    let mut refs = hundred.clone();
    refs.push("gh-token".to_string());
    let validated = store
        .validate_credentials(&refs, &mut queries)
        .expect("all refs are in the index");
    assert_eq!(validated.len(), 101);
    assert_eq!(queries, 1, "one index read for any number of refs");

    // A second call is another single read, whatever the size.
    let _ = store
        .validate_credentials(&refs, &mut queries)
        .expect("still known");
    assert_eq!(queries, 2);

    // Unknown refs are reported together, in one read.
    let outcome = store.validate_credentials(
        &["cred-1".to_string(), "nope".to_string(), "nah".to_string()],
        &mut queries,
    );
    match outcome {
        Err(StoreError::UnknownCredentials(missing)) => {
            assert_eq!(missing, vec!["nope".to_string(), "nah".to_string()])
        }
        other => panic!("expected unknown credentials, got {other:?}"),
    }
    assert_eq!(queries, 3);
}

#[test]
fn the_first_apply_wins_and_the_second_writer_loses() {
    let home = TempHome::new("optimistic-apply");
    let store = Arc::new(home.store());
    store.save(&seeded(), 0).expect("seed");
    let doc = doc(DOC);
    let plan = store.plan(&doc).expect("plans");
    let token = plan.token.clone();

    let outcome = store.apply(&token, &doc).expect("the first apply wins");
    assert_eq!(outcome.revision, 0);
    assert_eq!(outcome.plan.token, token);
    let state = store.state().expect("state");
    assert_eq!(state.revision, 1);
    assert_eq!(state.automations.len(), 1);

    // The same token against a moved state is stale: optimistic
    // concurrency, the second writer loses (issue #101).
    let outcome = store.apply(&token, &doc);
    assert!(
        matches!(outcome, Err(StoreError::Apply(StoreApplyError::Stale(_)))),
        "a stale token is refused: {outcome:?}"
    );
}

#[test]
fn across_threads_exactly_one_apply_wins() {
    let home = TempHome::new("apply-race");
    let store = Arc::new(home.store());
    store.save(&seeded(), 0).expect("seed");

    // Four writers, four documents, every token cut against revision 0
    // before the race. Exactly one fold lands.
    let tickets: Vec<(String, spiral_core::automation::AutomationDoc)> = (0..4)
        .map(|i| {
            let text = DOC.replace("nightly", &format!("nightly-{i}"));
            let doc = doc(&text);
            let plan = store.plan(&doc).expect("plans");
            (plan.token.clone(), doc)
        })
        .collect();

    let results: Vec<_> = tickets
        .into_iter()
        .map(|(ticket, doc)| {
            let store = Arc::clone(&store);
            std::thread::spawn(move || store.apply(&ticket, &doc))
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|handle| handle.join().expect("thread runs"))
        .collect();
    let wins = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(wins, 1, "exactly one writer wins: {results:?}");
    let state = store.state().expect("state");
    assert_eq!(state.revision, 1);
    assert_eq!(
        state.automations.len(),
        1,
        "one automation, not lost updates"
    );
}

#[test]
fn rebinding_preserves_subscriptions_and_plans_the_monitors() {
    let home = TempHome::new("rebind-preserves");
    let store = home.store();
    let mut state = seeded();
    let mut nightly = live("nightly", "sweep", "masoud");
    nightly.subscriptions.push("sub-1".to_string());
    state.automations.push(nightly);
    store.save(&state, 0).expect("seed");

    let rebound = doc(DOC
        .replace(
            "repo:org/repo\n        pinned: true",
            "repo:org/repo2\n        pinned: false",
        )
        .as_str());
    let plan = store.plan(&rebound).expect("plans");
    assert!(plan.actions.iter().any(|a| matches!(
        a,
        spiral_core::automation::Action::Rebind { ref to, .. } if to == "repo:org/repo2"
    )));
    let outcome = store.apply(&plan.token.clone(), &rebound).expect("apply");
    let state = store.state().expect("state");
    let nightly = &state.automations[0];
    assert!(
        nightly.subscriptions.contains(&"sub-1".to_string()),
        "the rebind deletes no subscriptions (issue #101)"
    );
    assert!(
        nightly
            .bindings
            .iter()
            .any(|b| b.target == "repo:org/repo2"),
        "the new target is live"
    );
    assert!(
        !nightly.bindings.iter().any(|b| b.target == "repo:org/repo"),
        "the old target is gone"
    );
    // And provisioning sees one install, one retire — explicit moves,
    // never silent drops.
    assert_eq!(
        outcome.monitors,
        MonitorPlan {
            install: vec!["nightly:repo:org/repo2".to_string()],
            retire: vec!["nightly:repo:org/repo".to_string()],
        }
    );
}

#[test]
fn rotation_keeps_prior_plans_valid() {
    let home = TempHome::new("rotation-keeps-plans");
    let store = home.store();
    store.save(&seeded(), 0).expect("seed");
    let doc = doc(DOC);
    let token = store.plan(&doc).expect("plans").token;

    // Rotation rewrites the fingerprint and bumps ONLY the epoch.
    let rotated = store
        .rotate_credentials("gh-token", "new-fingerprint", 42.0)
        .expect("rotates");
    assert_eq!(rotated.fingerprint, "new-fingerprint");
    let state = store.state().expect("state");
    assert_eq!(state.revision, 0, "rotation does not move the revision");
    assert_eq!(state.credential_epoch, 1);

    // The plan cut before the rotation still applies (issue #101).
    let outcome = store.apply(&token, &doc).expect("the prior plan is valid");
    assert_eq!(outcome.revision, 0);
}

#[test]
fn provisioning_runs_after_the_lock_drops() {
    let home = TempHome::new("provision-outside-lock");
    let store = Arc::new(home.store());
    store.save(&seeded(), 0).expect("seed");
    let doc = doc(DOC);
    let token = store.plan(&doc).expect("plans").token;

    let seen: Arc<Mutex<Option<MonitorPlan>>> = Arc::new(Mutex::new(None));
    let observer = Arc::clone(&seen);
    let observer_store = Arc::clone(&store);
    let outcome = store
        .apply_with_provisioner(&token, &doc, move |monitors| {
            // The fold is done and the lock is released: no row lock is
            // held when the provider is asked to provision (issue #101).
            assert!(
                !observer_store.lock_held(),
                "monitor provisioning must not hold the row lock"
            );
            *observer.lock().expect("no poison") = Some(monitors.clone());
            std::fs::write(
                observer_store.home().join("automation/provision-marker"),
                "provisioned\n",
            )?;
            Ok(())
        })
        .expect("apply");
    assert_eq!(outcome.monitors.install, vec!["nightly:repo:org/repo"]);
    assert!(seen.lock().expect("no poison").is_some());
    // The closure provisioner ran and the lock is gone.
    let record = std::fs::read_to_string(store.home().join("automation/provision-marker"))
        .expect("provisioned");
    assert_eq!(record, "provisioned\n");
    assert!(!store.lock_held(), "the lock does not outlive the apply");
}

#[test]
fn a_fresh_lock_is_busy_and_a_stale_one_is_reclaimed() {
    let home = TempHome::new("stale-lock");
    // A short lease so the reclaim is exercised without waiting a
    // full minute: the busy case proves a FRESH lock is never stolen,
    // the stale case proves an abandoned one does not hold the store.
    let store = AutomationStore::open_with_lease(&home.path, Duration::from_millis(500))
        .expect("fresh store opens");
    store.save(&seeded(), 0).expect("seed");
    let lock = store.home().join("automation/lock");
    std::fs::create_dir(&lock).expect("a foreign writer holds the lock");

    // Fresh: refused, never waited on — and never stolen, which is
    // exactly the race the marker-based variant lost (issue #104 fix).
    let busy = store.rotate_credentials("gh-token", "f1", 1.0);
    assert!(
        matches!(busy, Err(StoreError::Busy(_))),
        "a fresh lock is busy: {busy:?}"
    );
    assert!(lock.exists(), "the busy call leaves the lock alone");

    // Expired: reclaimed, the fold proceeds.
    std::thread::sleep(Duration::from_millis(600));
    store
        .rotate_credentials("gh-token", "f1", 1.0)
        .expect("the lease-expired lock is reclaimed");
    assert!(!lock.exists(), "the reclaimed lock is gone after release");
}

#[test]
fn sync_views_surfaces_unrepresentable_graph_data() {
    let home = TempHome::new("sync-unrepresentable");
    let store = home.store();
    let mut state = seeded();
    let mut nightly = live("nightly", "sweep", "masoud");
    nightly.api_only.push(("fan-out".to_string(), Yaml::Int(3)));
    state.automations.push(nightly);
    store.save(&state, 0).expect("seed");

    let outcome = store.sync_views(&[("triage", &["nightly"])]);
    match outcome {
        Err(StoreError::Sync(spiral_core::automation::SyncError::UnRepresentable { .. })) => {}
        other => panic!("an api-only change is a conflict, never a silent drop: {other:?}"),
    }

    // Without the api-only data the sync lands and the revision moves.
    let mut clean = seeded();
    clean.automations.push(live("nightly", "sweep", "masoud"));
    store.save(&clean, 0).expect("re-seed clean");
    let synced = store
        .sync_views(&[("triage", &["nightly"])])
        .expect("syncs");
    assert_eq!(synced.revision, 1);
    let state = store.state().expect("state");
    assert!(state.automations[0].views.contains(&"triage".to_string()));
    // One live entry, however many views list it.
    assert_eq!(
        state
            .automations
            .iter()
            .filter(|a| a.name == "nightly")
            .count(),
        1
    );
}

#[test]
fn an_unconfirmed_deletion_refuses_to_apply() {
    let home = TempHome::new("unconfirmed-deletion");
    let store = home.store();
    let mut state = seeded();
    state.automations.push(live("nightly", "sweep", "masoud"));
    store.save(&state, 0).expect("seed");

    let removed = doc("automations: []\n");
    let plan = store.plan(&removed).expect("plans");
    assert!(!plan.executable(), "no delete_confirm, no execution");
    let outcome = store.apply(&plan.token, &removed);
    assert!(
        matches!(
            outcome,
            Err(StoreError::Apply(StoreApplyError::NotExecutable(_)))
        ),
        "apply refuses the plan: {outcome:?}"
    );
    // Nothing moved: the deletion is a review, not a loss (issue #101).
    assert_eq!(store.state().expect("state").automations.len(), 1);
}

#[test]
fn a_save_with_a_stale_expectation_conflicts() {
    let home = TempHome::new("cas-save");
    let store = home.store();
    // An unwritten store is revision 0.
    let outcome = store.save(&seeded(), 1);
    assert!(
        matches!(
            outcome,
            Err(StoreError::Apply(StoreApplyError::Conflict {
                at_revision: 0
            }))
        ),
        "the expectation lost the race: {outcome:?}"
    );
    store.save(&seeded(), 0).expect("the seed lands");
    // The api side legitimately moves the state to revision 1.
    let mut moved = seeded();
    moved.revision = 1;
    store.save(&moved, 0).expect("the move lands");
    // And a caller still holding revision 0's view is refused: a lost
    // update is a conflict, never an overwrite (issue #101).
    let outcome = store.save(&seeded(), 0);
    assert!(
        matches!(
            outcome,
            Err(StoreError::Apply(StoreApplyError::Conflict {
                at_revision: 1
            }))
        ),
        "a lost update is a conflict: {outcome:?}"
    );
}

#[test]
fn the_store_stays_owner_only() {
    let home = TempHome::new("owner-only");
    let store = home.store();
    store.save(&seeded(), 0).expect("seed");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [
            home.path.join("automation"),
            home.path.join("automation/state.json"),
        ] {
            let mode = std::fs::metadata(&path)
                .expect("exists")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode & 0o077,
                0,
                "{} is owner-only, is {mode:o}",
                path.display()
            );
        }
    }
    #[cfg(not(unix))]
    {
        let _ = &home;
    }
}
