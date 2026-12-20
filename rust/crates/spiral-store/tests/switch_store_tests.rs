//! Issue #199 — the switch store's acceptance tests: the byte-identical
//! read-only preview, the atomic confirm (snapshot → journal → one
//! rename), the idempotent second confirm, the owner policy's blocked
//! list (never converted), the failure injection (the snapshot intact,
//! the rollback succeeding), the crash-mid-transaction recovery, the
//! dual flag-off rejection, the rollback's exact restore, and the row
//! lock's refuse-and-reclaim.

use spiral_core::automation::{BindingSpec, LiveAutomation, VersionRecord};
use spiral_core::owners::AccountDirectory;
use spiral_core::span::ItemRef;
use spiral_core::switches::{AutomationConversion, FLAG_ENV};
use spiral_store::switch_store::{
    ConfirmRequest, SwitchState, SwitchStore, SwitchStoreError, SNAPSHOT_FILE, STAGING_FILE,
    STATE_FILE,
};
use spiral_store::trace::TraceStore;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The per-file env lock: every flag mutation happens under this one
/// lock (the process env is shared; cargo runs suites in parallel
/// threads) — the signal-forensics fixture's precedent.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Set (or clear) `FLAG_ENV` for one test's body, holding [`ENV_LOCK`]
/// the whole time and restoring the prior value on drop — even when the
/// body panics.
struct FlagEnv<'a> {
    _lock: std::sync::MutexGuard<'a, ()>,
    prior: Option<String>,
}

impl<'a> FlagEnv<'a> {
    fn at(value: Option<&str>) -> FlagEnv<'a> {
        let lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prior = std::env::var(FLAG_ENV).ok();
        match value {
            Some(value) => std::env::set_var(FLAG_ENV, value),
            None => std::env::remove_var(FLAG_ENV),
        }
        FlagEnv { _lock: lock, prior }
    }
}

impl Drop for FlagEnv<'_> {
    fn drop(&mut self) {
        match self.prior.take() {
            Some(value) => std::env::set_var(FLAG_ENV, value),
            None => std::env::remove_var(FLAG_ENV),
        }
    }
}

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
            "spiral-switch-test-{}-{}-{label}",
            std::process::id(),
            id
        ));
        TempHome { path }
    }

    fn store(&self) -> SwitchStore {
        SwitchStore::open(&self.path).expect("the switch store opens")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.path).ok();
    }
}

/// The factory chain these tests plan against: two usable entries.
fn chain() -> Vec<String> {
    vec![
        "prov/alpha:cloud".to_string(),
        "prov/beta:cloud".to_string(),
    ]
}

/// One work item.
fn item(issue: u64) -> ItemRef {
    ItemRef {
        owner: "octo".to_string(),
        repo: "sp".to_string(),
        issue,
    }
}

/// The factory constant the confirm/rollback stamps carry.
const FACTORY_VERSION: &str = "fac0";

/// One live automation, full-width as the store keeps it.
fn automation(name: &str, owner: &str, pinned: Option<&str>) -> LiveAutomation {
    LiveAutomation {
        name: name.to_string(),
        kind: "webhook".to_string(),
        enabled: true,
        settings: Vec::new(),
        bindings: vec![BindingSpec {
            target: "repo:org/repo".to_string(),
            pinned: true,
            role: "primary".to_string(),
        }],
        owner: owner.to_string(),
        model_source: pinned.map(str::to_string),
        credentials: vec![],
        subscriptions: Vec::new(),
        versions: vec![VersionRecord {
            version: 1,
            credentials: vec![],
            revoked: false,
        }],
        views: Vec::new(),
        api_only: Vec::new(),
        flags: Vec::new(),
    }
}

/// The automations of these tests: one owned automation pinned to the
/// head (its owner resolves — it converts), one ownerless one pinned to
/// the head (it is blocked, never converted) and one unpinned (it
/// follows the head and needs no conversion).
fn automations() -> Vec<LiveAutomation> {
    vec![
        automation("owned", "ada@example.com", Some("prov/alpha:cloud")),
        automation("orphaned", "   ", Some("prov/alpha:cloud")),
        automation("follower", "ada@example.com", None),
    ]
}

/// The directory with the one active, connected human.
fn directory() -> Option<AccountDirectory> {
    AccountDirectory::build(vec![spiral_core::owners::Account::human(
        1,
        "ada@example.com",
        "Ada Lovelace",
    )])
    .ok()
}

/// The automations fixture re-pinned to a given source: the preview of
/// a switch leaving `source` converts the automation pinned to it.
fn automations_with_pin(source: &str) -> Vec<LiveAutomation> {
    vec![
        automation("owned", "ada@example.com", Some(source)),
        automation("orphaned", "   ", Some(source)),
        automation("follower", "ada@example.com", None),
    ]
}

/// One confirm request, as the API layer would assemble it: the fresh
/// reads of enrollment, chain, automations and directory, the queue
/// snapshot, and the recorded source the preview planned from. The
/// stale test passes its own `expected_from` and gets it verbatim; a
/// `None` means "read the recorded source now" — the API layer's exact
/// read.
fn request(home: &Path, to: &str, expected_from: Option<String>) -> ConfirmRequest {
    let mut request = ConfirmRequest {
        enrolled: true,
        chain: chain(),
        to: to.to_string(),
        expected_from,
        automations: automations(),
        directory: directory(),
        queued_in_flight: vec![item(199), item(200)],
    };
    if request.expected_from.is_none() {
        request.expected_from = SwitchStore::peek_state(home)
            .expect("the state peeks")
            .source;
    }
    request
}

/// The whole home's state as the preview contract keeps it: every file
/// under `home` (its relative path, its exact bytes), sorted — bytes
/// before, bytes after, `Eq` decides the zero-write question including
/// the directory listing itself.
fn tree(home: &Path) -> Vec<(String, Option<Vec<u8>>)> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, Option<Vec<u8>>)>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("cannot list {}: {e}", dir.display()))
            .map(|entry| entry.expect("a dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            let name = format!(
                "{prefix}{}",
                path.file_name().and_then(|n| n.to_str()).unwrap_or("?")
            );
            if path.is_dir() {
                out.push((format!("{name}/"), None));
                walk(&path, &format!("{name}/"), out);
            } else {
                out.push((name, Some(fs::read(&path).expect("bytes read"))));
            }
        }
    }
    let mut out = Vec::new();
    walk(home, "", &mut out);
    out
}

/// The committed document's essential facts, straight from disk.
fn committed(home: &Path) -> serde_json::Value {
    serde_json::from_str(
        &fs::read_to_string(home.join("switch").join(STATE_FILE)).expect("state.json reads"),
    )
    .expect("state.json is one JSON document")
}

/// The committed snapshot's JSON, for the assertions below.
fn committed_snapshot(path: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(path).expect("snapshot.json reads"))
        .expect("snapshot.json is one JSON document")
}

// --------------------------------------------------------------- the flag

#[test]
fn the_store_refuses_every_mutation_while_the_flag_is_off() {
    let home = TempHome::new("flag-off");
    let store = home.store();
    {
        let _flag = FlagEnv::at(None); // the canonical absent shape
        assert!(matches!(
            store.confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None)
            ),
            Err(SwitchStoreError::FlagOff)
        ));
        assert!(matches!(
            store.rollback(FACTORY_VERSION, &[item(199)]),
            Err(SwitchStoreError::FlagOff)
        ));
    }
    // Not even the document exists: the refusal preceded every read and
    // write the operation could have made.
    assert!(
        !home.path.join("switch").join(STATE_FILE).exists(),
        "a flag-off confirm wrote nothing at all"
    );
    // And any of the flag's non-canonical values keeps it off.
    {
        let _flag = FlagEnv::at(Some("0"));
        assert!(matches!(
            store.confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None)
            ),
            Err(SwitchStoreError::FlagOff)
        ));
    }
}

#[test]
fn the_flag_opens_with_any_canonical_spelling_and_the_value_is_read_every_call() {
    for value in ["1", "true", "TRUE", "On", " 1 "] {
        let home = TempHome::new("flag-on");
        let store = home.store();
        {
            let _flag = FlagEnv::at(Some(value));
            let outcome = store
                .confirm(
                    FACTORY_VERSION,
                    &request(&home.path, "prov/beta:cloud", None),
                )
                .expect("the canonical values open the gate");
            assert_eq!(outcome.revision, 1);
        }
        assert!(home.path.join("switch").join(STATE_FILE).exists());
    }
}

// -------------------------------------------------- the atomicity contract

#[test]
fn a_failed_confirm_leaves_the_state_intact_the_snapshot_and_backed_by_a_rollback() {
    let home = TempHome::new("failed-confirm");
    let store = home.store();
    {
        let _flag = FlagEnv::at(Some("1"));
        let first = store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the first switch commits");
        assert_eq!(first.revision, 1);
        let state_before = fs::read(home.path.join("switch").join(STATE_FILE)).expect("bytes");

        // The injection: the staging journal's temp slot is a directory,
        // so the second confirm's snapshot lands and its staging write
        // FAILS — a real crash-before-commit shape (state never moves).
        let staging_tmp = home.path.join("switch").join("staging.tmp");
        fs::create_dir(&staging_tmp).expect("the injection is set");
        let result = store.confirm(
            FACTORY_VERSION,
            &request(
                &home.path,
                "prov/new:cloud",
                Some("prov/beta:cloud".to_string()),
            ),
        );
        assert!(matches!(result, Err(SwitchStoreError::Io(_))), "{result:?}");
        // The state document is byte-identical (the failure preceded the
        // commit), the saved snapshot is INTACT for the rollback, and no
        // journal lies about a commit that never happened.
        assert_eq!(
            fs::read(home.path.join("switch").join(STATE_FILE)).expect("bytes"),
            state_before,
            "state.json survived the failure unchanged"
        );
        let snapshot_path = home.path.join("switch").join(SNAPSHOT_FILE);
        let snapshot = committed_snapshot(&snapshot_path);
        assert_eq!(
            snapshot["pre"]["revision"], 1,
            "the snapshot holds the pre-state"
        );
        assert_eq!(snapshot["pre"]["source"], "prov/beta:cloud");
        // And the rollback restores the exact pre-state at a fresh
        // revision — the failed switch's cleanup path, issue #199.
        // (The injection is withdrawn first: the rollback journals the
        // restore through the same temp slot the injection occupied.)
        fs::remove_dir_all(&staging_tmp).expect("the injection is withdrawn");
        let rollback = store
            .rollback(FACTORY_VERSION, &[item(199)])
            .expect("the rollback of the failed confirm succeeds");
        assert_eq!(rollback.transition.direction, "rollback");
        let document = committed(&home.path);
        assert_eq!(document["revision"], 2);
        assert_eq!(document["source"], "prov/beta:cloud");
        // The spent snapshot is gone; the bogus temp slot is the test's
        // own litter, removed on exit with the home (the store's
        // open-failure path does not clean a tmp it could not open).
        assert!(!snapshot_path.exists());
    }
}

#[test]
fn confirm_is_one_atomic_write_and_the_journal_never_survives_it() {
    let home = TempHome::new("atomic-commit");
    let store = home.store();
    {
        let _flag = FlagEnv::at(Some("1"));
        let outcome = store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the confirm commits");
        assert!(!outcome.idempotent);
        // The committed document, exactly as the transaction staged it.
        let document = committed(&home.path);
        assert_eq!(document["schema"], 1);
        assert_eq!(document["revision"], 1);
        assert_eq!(document["source"], "prov/beta:cloud");
        assert_eq!(
            document["converted"].as_array().map(|rows| rows.len()),
            Some(1)
        );
        assert_eq!(
            document["history"].as_array().map(|rows| rows.len()),
            Some(1)
        );
        assert_eq!(document["history"][0]["id"], "switch:*->prov/beta:cloud:v1");
        // The journal is spent: no staging file, no temp litter, the
        // snapshot held for a future rollback, and the lock released.
        let switch_dir = home.path.join("switch");
        assert!(!switch_dir.join(STAGING_FILE).exists());
        assert!(!switch_dir.join("staging.tmp").exists());
        assert!(!switch_dir.join("state.tmp").exists());
        assert!(switch_dir.join(SNAPSHOT_FILE).exists());
        assert!(!store.lock_held());
        // The stamps: one per affected item, appended inline — the
        // pending list drained to empty.
        assert_eq!(outcome.stamped, 2);
        assert_eq!(outcome.pending, 0, "{outcome:?}");
    }
}

#[test]
fn an_interrupted_transaction_completes_by_the_same_rename_on_every_mutating_op() {
    // The crash shape: the journal is on disk (the complete next state),
    // the state document un-moved, nothing else will run again. The
    // next mutating operation — any of them — finishes the commit by
    // the same atomic rename BEFORE it reads the state: uniform
    // recovery.
    let next = SwitchState {
        schema: 1,
        revision: 2,
        source: Some("prov/beta:cloud".to_string()),
        converted: vec![AutomationConversion {
            name: "owned".to_string(),
            from: Some("prov/alpha:cloud".to_string()),
        }],
        last_impacts: vec![],
        pending_stamps: vec![],
        history: vec![spiral_core::switches::Transition::new(
            "switch",
            None,
            Some("prov/beta:cloud"),
            2,
        )],
    };

    // Leg 1 — the next op is the confirm whose request matches the
    // staged commit: recovery completes it first; the confirm then
    // answers idempotently from the now-committed document — nothing
    // lands twice.
    let home = TempHome::new("crash-mid-confirm");
    {
        let _flag = FlagEnv::at(Some("1"));
        fs::create_dir_all(home.path.join("switch")).expect("the switch dir");
        fs::write(
            home.path.join("switch").join(STAGING_FILE),
            serde_json::to_string(&next).expect("the staged document serialises"),
        )
        .expect("the crash lands");
        let store = home.store();
        let outcome = store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the interrupted commit completes");
        assert!(outcome.idempotent, "{outcome:?}");
    }
    let document = committed(&home.path);
    assert_eq!(document["revision"], 2);
    assert_eq!(document["source"], "prov/beta:cloud");
    assert_eq!(
        document["converted"][0]["name"], "owned",
        "the overlay landed with the commit"
    );
    assert!(
        !home.path.join("switch").join(STAGING_FILE).exists(),
        "the completed journal is removed"
    );

    // Leg 2 — the next op is a rollback that has no snapshot of its
    // own: recovery still happens first (uniformity), and only then is
    // the missing restore point refused — the state is never left
    // half-landed because an unrelated op was refused.
    let home = TempHome::new("crash-mid-rollback");
    {
        let _flag = FlagEnv::at(Some("1"));
        fs::create_dir_all(home.path.join("switch")).expect("the switch dir");
        fs::write(
            home.path.join("switch").join(STAGING_FILE),
            serde_json::to_string(&next).expect("serialises"),
        )
        .expect("the crash lands");
        let store = home.store();
        assert!(matches!(
            store.rollback(FACTORY_VERSION, &[]),
            Err(SwitchStoreError::Refused(_)), // no snapshot: refused AFTER recovery
        ));
        let document = committed(&home.path);
        assert_eq!(
            document["revision"], 2,
            "the journal became the state even so"
        );
        assert!(
            !home.path.join("switch").join(STAGING_FILE).exists(),
            "the recovery consumed the journal"
        );
    }
}

// ------------------------------------------------------- the idempotence

#[test]
fn a_repeated_confirm_answers_from_history_and_writes_absolutely_nothing() {
    let home = TempHome::new("idempotent");
    let store = home.store();
    {
        let _flag = FlagEnv::at(Some("1"));
        let first = store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the first confirm");
        assert!(!first.idempotent);
        let before = tree(&home.path);

        // The repeat — the request the API layer would replay, planned
        // from the now-recorded source.
        let second = store
            .confirm(
                FACTORY_VERSION,
                &request(
                    &home.path,
                    "prov/beta:cloud",
                    Some("prov/beta:cloud".to_string()),
                ),
            )
            .expect("the repeat answers");
        assert!(second.idempotent, "{second:?}");
        assert_eq!(
            first.transition, second.transition,
            "the committed transition"
        );
        assert_eq!(first.revision, second.revision, "no new revision");
        assert_eq!(first.converted, second.converted);
        assert_eq!(first.blocked.len(), second.blocked.len());
        assert_eq!(second.stamped, 0);
        assert_eq!(second.pending, 0);

        // The whole store tree — trace store included — is
        // byte-identical: no second revision, no second snapshot, no
        // second span.
        assert_eq!(tree(&home.path), before, "the repeat wrote nothing");
    }
}

#[test]
fn a_confirm_planned_from_moved_state_refuses_stale() {
    let home = TempHome::new("stale");
    let store = home.store();
    {
        let _flag = FlagEnv::at(Some("1"));
        store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the first confirm");
        let before = tree(&home.path);
        // The caller planned from the unset state's chain head; the disk
        // now records the first switch. The confirm refuses — a moved
        // state is an operator-visible 409, never a silent overwrite.
        let stale = store.confirm(
            FACTORY_VERSION,
            &request(
                &home.path,
                "prov/new:cloud",
                Some("prov/alpha:cloud".to_string()),
            ),
        );
        assert!(
            matches!(stale, Err(SwitchStoreError::Stale(_))),
            "{stale:?}"
        );
        assert_eq!(tree(&home.path), before, "the stale refusal wrote nothing");
    }
}

#[test]
fn switching_to_the_source_already_in_effect_is_refused() {
    let home = TempHome::new("same-source");
    let store = home.store();
    {
        let _flag = FlagEnv::at(Some("1"));
        // Unset state: the chain head is the source in effect.
        let refusal = store.confirm(
            FACTORY_VERSION,
            &request(&home.path, "prov/alpha:cloud", None),
        );
        assert!(
            matches!(refusal, Err(SwitchStoreError::Refused(_))),
            "{refusal:?}"
        );
        // And nothing was written: the refusal is the whole story.
        assert!(!home.path.join("switch").join(STATE_FILE).exists());
    }
}

// ----------------------------------------------------- the owner policy

#[test]
fn blocked_automations_are_reported_never_converted_and_the_automation_store_is_not_touched() {
    let home = TempHome::new("blocked");
    let store = home.store();
    {
        let _flag = FlagEnv::at(Some("1"));
        let outcome = store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the confirm commits");
        // The ownerless automation: blocked, with the policy reason, and
        // its pinned source untouched — the overlay carries the owned
        // conversion only.
        let blocked = outcome
            .blocked
            .iter()
            .find(|row| row.name == "orphaned")
            .expect("the ownerless automation is reported");
        assert!(blocked.action.contains("orphaned"), "{blocked:?}");
        assert_eq!(blocked.pinned.as_deref(), Some("prov/alpha:cloud"));
        let converted = outcome.converted[0].clone();
        assert_eq!(converted.name, "owned");
        // The conversion overlay in the committed document carries the
        // owned row only — the orphaned automation keeps its pin.
        let document = committed(&home.path);
        assert_eq!(
            document["converted"].as_array().map(|rows| rows.len()),
            Some(1)
        );
        // The automation state document: the overlay design means the
        // switch never even opens the automation store — no directory is
        // created under this home, and no automation document is written.
        assert!(
            !home.path.join("automation").exists(),
            "a switch leaves the automation store alone"
        );
    }
}

// ------------------------------------------------------------ the rollback

#[test]
fn the_rollback_restores_the_exact_pre_state_and_stamps_model_source_rolled_back() {
    let home = TempHome::new("rollback");
    let store = home.store();
    {
        let _flag = FlagEnv::at(Some("1"));
        store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the confirm");
        let rollback = store
            .rollback(FACTORY_VERSION, &[item(199)])
            .expect("the rollback");
        assert_eq!(rollback.transition.direction, "rollback");
        assert_eq!(rollback.revision, 2);
        // The exact pre-state: the source unset again, the overlay
        // restored to empty — and the pre-document's own (empty)
        // history, with this rollback's transition appended fresh.
        let document = committed(&home.path);
        assert_eq!(document["revision"], 2);
        assert_eq!(document["source"], serde_json::Value::Null);
        assert_eq!(
            document["converted"].as_array().map(|rows| rows.len()),
            Some(0)
        );
        let history = document["history"].as_array().expect("history");
        assert_eq!(history.len(), 1, "{history:?}");
        assert_eq!(history[0]["direction"], "rollback");
        assert_eq!(history[0]["to"], serde_json::Value::Null);
        // The snapshot is spent.
        assert!(!home.path.join("switch").join(SNAPSHOT_FILE).exists());
        // The trace fold: the item's timeline carries the rollback span.
        let trace = TraceStore::open(&home.path).expect("the trace store");
        let batch = trace.read_all_items().expect("the traces read");
        let (spans_by_item, _) = batch.into_spans();
        let stamps: Vec<&spiral_core::span::Span> = spans_by_item
            .values()
            .flatten()
            .filter(|span| span.kind == "model_source_rolled_back")
            .collect();
        assert_eq!(
            stamps.len(),
            1,
            "one rolled-back stamp for item(199): {stamps:?}"
        );
        // The fleet record carries the audit row.
        let fleet = trace.fleet_spans();
        assert!(
            fleet
                .iter()
                .any(|span| span.kind == "model_source_rolled_back"),
            "a fleet-level rollback row exists"
        );
        // A second rollback has nothing to restore — and refuses to
        // guess.
        let again = store.rollback(FACTORY_VERSION, &[]);
        assert!(
            matches!(again, Err(SwitchStoreError::Refused(_))),
            "{again:?}"
        );
    }
}

#[test]
fn the_stamps_drain_inline_then_every_redrain_is_a_dedup_noop() {
    let home = TempHome::new("stamps");
    {
        let _flag = FlagEnv::at(Some("1"));
        let store = home.store();
        let outcome = store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the confirm");
        assert_eq!(outcome.stamped, 2);
        assert_eq!(outcome.pending, 0, "the healthy commit drains inline");
        // A re-drain of an empty pending list drains zero — the
        // store-side dedup keeps the whole stamp flow idempotent.
        let drained = store.drain_stamps(FACTORY_VERSION).expect("drains");
        assert_eq!(drained, 0);
        let trace = TraceStore::open(&home.path).expect("the trace store");
        let batch = trace.read_all_items().expect("reads");
        let (spans_by_item, _) = batch.into_spans();
        let switched: usize = spans_by_item
            .values()
            .flatten()
            .filter(|span| span.kind == "model_source_switched")
            .count();
        assert_eq!(switched, 2, "one stamp per queued item, exactly once");
        assert!(
            trace
                .fleet_spans()
                .iter()
                .any(|span| span.kind == "model_source_switched"),
            "the fleet row is present"
        );
    }
}

// ------------------------------------------------------------- the preview

#[test]
fn the_preview_writes_nothing_on_its_happy_path_or_any_refusal() {
    let home = TempHome::new("preview");
    let store = home.store();
    {
        let _flag = FlagEnv::at(Some("1"));
        // A committed state to preview against (the lock and stamps run
        // their own paths above).
        store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the confirm");
        let before = tree(&home.path);
        let chain = chain();
        let automations = automations_with_pin("prov/beta:cloud");
        let directory = directory();

        // The happy preview.
        let inputs = spiral_core::switches::SwitchInputs {
            enrolled: true,
            chain: &chain,
            recorded: Some("prov/beta:cloud"),
            automations: &automations,
            directory: directory.as_ref(),
            queued_in_flight: vec![item(199)],
        };
        let plan = store
            .preview(&inputs, "prov/new:cloud", true)
            .expect("the preview");
        assert_eq!(plan.to, "prov/new:cloud");
        assert_eq!(plan.conversions.len(), 1, "the owned automation converts");
        assert_eq!(
            plan.blocked.len(),
            1,
            "the ownerless automation is reported"
        );
        assert_eq!(tree(&home.path), before, "the happy preview wrote nothing");

        // Every refusal: the same byte-identical result.
        assert!(store.preview(&inputs, "just-a-model", true).is_err());
        assert_eq!(tree(&home.path), before);
        assert!(matches!(
            store.preview(&inputs, "prov/new:cloud", false),
            Err(SwitchStoreError::FlagOff)
        ));
        assert_eq!(tree(&home.path), before);
        let unenrolled = spiral_core::switches::SwitchInputs {
            enrolled: false,
            ..inputs.clone()
        };
        assert!(store.preview(&unenrolled, "prov/new:cloud", true).is_err());
        assert_eq!(tree(&home.path), before);
        // A defective owner directory: every owner-carrying automation
        // is blocked — reported as a plan, not a crash, and still no
        // write.
        let planned = store
            .preview(
                &spiral_core::switches::SwitchInputs {
                    directory: None,
                    ..inputs.clone()
                },
                "prov/new:cloud",
                true,
            )
            .expect("the plan renders with a defective directory");
        assert!(planned.blocked.iter().any(|row| row.name == "owned"));
        assert_eq!(tree(&home.path), before);
    }
}

#[test]
fn the_read_only_peek_creates_nothing_and_answers_like_the_state() {
    let home = TempHome::new("peek");
    // A home with no switch subtree at all.
    let state = SwitchStore::peek_state(&home.path).expect("the empty peek");
    assert_eq!(state, SwitchState::empty());
    assert!(
        !home.path.join("switch").exists(),
        "the peek created nothing — not even the directory"
    );
    // With a committed document, the peek and the store agree.
    {
        let _flag = FlagEnv::at(Some("1"));
        let store = home.store();
        store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the confirm");
        let peeked = SwitchStore::peek_state(&home.path).expect("the peek");
        assert_eq!(peeked, store.state().expect("the state"));
    }
}

// --------------------------------------------------------------- the lock

#[test]
fn the_row_lock_refuses_a_live_holder_and_reclaims_an_expired_lease() {
    let home = TempHome::new("lock");
    // The live holder: the operation refuses with Busy, and writes
    // nothing itself.
    {
        let _flag = FlagEnv::at(Some("1"));
        let store = home.store();
        fs::create_dir_all(home.path.join("switch").join("lock"))
            .expect("a fresh writer's lock sits there");
        let busy = store.confirm(
            FACTORY_VERSION,
            &request(&home.path, "prov/beta:cloud", None),
        );
        assert!(matches!(busy, Err(SwitchStoreError::Busy(_))), "{busy:?}");
        assert!(
            !home.path.join("switch").join(STATE_FILE).exists(),
            "a refused confirm wrote nothing"
        );
    }
    // The expired lease: one reclaim, then the operation proceeds.
    {
        let _flag = FlagEnv::at(Some("1"));
        fs::create_dir_all(home.path.join("switch").join("lock"))
            .expect("the crashed writer's lease");
        let store = SwitchStore::open_with_lease(&home.path, Duration::ZERO).expect("opens");
        let outcome = store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the expired lease is reclaimed once, then the work runs");
        assert_eq!(outcome.revision, 1);
        assert!(!store.lock_held());
    }
}

// --------------------------------------------------------- the permissions

#[test]
fn the_store_is_private_at_rest_directories_0700_files_0600() {
    use std::os::unix::fs::PermissionsExt;
    let home = TempHome::new("permissions");
    {
        let _flag = FlagEnv::at(Some("1"));
        let store = home.store();
        store
            .confirm(
                FACTORY_VERSION,
                &request(&home.path, "prov/beta:cloud", None),
            )
            .expect("the confirm");
        let mode = |path: &Path| fs::metadata(path).expect("exists").permissions().mode();
        assert_eq!(
            mode(&home.path.join("switch")) & 0o777,
            0o700,
            "the switch dir"
        );
        assert_eq!(
            mode(&home.path.join("switch").join(STATE_FILE)) & 0o777,
            0o600,
            "the state doc"
        );
        assert_eq!(
            mode(&home.path.join("switch").join(SNAPSHOT_FILE)) & 0o777,
            0o600,
            "the snapshot"
        );
        // A lax directory is tightened back on the next open.
        let lax = fs::Permissions::from_mode(0o755);
        fs::set_permissions(home.path.join("switch"), lax).expect("lax");
        let _reopened = home.store();
        assert_eq!(
            mode(&home.path.join("switch")) & 0o777,
            0o700,
            "the open tightens it back"
        );
    }
}
