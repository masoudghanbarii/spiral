//! spiral_store::switch_store — the durable half of the workspace
//! model-source switch (issue #199), under the store home:
//!
//! ```text
//! switch/
//!   state.json     the committed state (schema-stamped, serde_json,
//!                  0600, written tmp+rename — ADR-0001 D12)
//!   staging.json   the transaction journal: the complete next state,
//!                  written BEFORE the commit — the commit itself is
//!                  the one atomic rename of this document over
//!                  `state.json`, so a crash leaves either the old or
//!                  the new state, never half of one, and a later
//!                  mutating operation completes an interrupted
//!                  transaction by performing exactly that rename
//!   snapshot.json  the pre-mutation state of the confirm that wrote
//!                  it, saved before any mutation and untouched on
//!                  failure; the rollback restores exactly it
//!   lock/          the row lock (one atomic mkdir; stale after
//!                  STALE_LOCK_AFTER, the automation store's lease)
//! ```
//!
//! The module mirrors [`crate::automation_store`]'s conventions: one
//! row lock per store (an atomic `mkdir`, never a blocking wait, one
//! reclaim of an expired lease), tolerant reads (an absent document is
//! [`SwitchState::empty`], so readers never fail on first run), and
//! private-mode atomic writes everywhere.
//!
//! ## The transaction (the issue #199 atomicity criterion)
//!
//! `confirm` is one bounded sequence — snapshot → staging → rename:
//!
//! 1. the flag gate FIRST — [`SwitchStoreError::FlagOff`] before any
//!    read or write. The store layer enforces it independently (the
//!    API layer gates its routes separately); a flag-off deployment
//!    rejects the operation on both, and neither layer can be told
//!    "on" by the other;
//! 2. under the row lock, an interrupted transaction is completed by
//!    the same atomic rename (the journal IS the next committed
//!    state) — the crash-mid-transaction recovery is uniform;
//! 3. the pre-state is saved to `snapshot.json` BEFORE any mutation;
//!    a failure anywhere before the rename (the injected-failure test
//!    makes the snapshot write itself fail) leaves `state.json`
//!    byte-identical — the saved snapshot intact, exactly what the
//!    rollback consumes;
//! 4. the commit is one atomic `rename`: the journal over the state,
//!    after which the journal is gone. A crash lands on exactly one
//!    side of it;
//! 5. after the commit, the affected work items are stamped
//!    (`model_source_switched` / `model_source_rolled_back` spans the
//!    trace fold surfaces on their timelines), best-effort inline,
//!    with `SwitchStore::drain_stamps` the reconciliation pass for
//!    anything left — the trace store's own span-id dedup makes every
//!    re-drain a no-op.
//!
//! Re-confirming an already-committed switch is idempotent (issue
//! #199): the repeat answers from the committed document's own
//! history — the same transition, the same revision, the same
//! conversions and blocked rows — and writes nothing.
//!
//! Conversions are stored as an **overlay** (`SwitchState::converted`)
//! rather than rewritten into the automation state document: a switch
//! never makes a second file part of its transaction, and the
//! rollback restores the overlay exactly.
//!
//! Pure planning lives in [`spiral_core::switches`]; this module only
//! makes the chosen plan durable.

use crate::trace::TraceStore;
use spiral_core::automation::LiveAutomation;
use spiral_core::lifecycle;
use spiral_core::owners::AccountDirectory;
use spiral_core::span::ItemRef;
use spiral_core::switches::{
    effective_source, flag_enabled_env, plan as plan_pure, span_model_source_fleet,
    span_model_source_transition, AutomationConversion, AutomationImpact, SwitchInputs,
    SwitchPlan, Transition,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The store's directory under the home.
pub const SWITCH_DIR: &str = "switch";
/// The committed state document.
pub const STATE_FILE: &str = "state.json";
/// The transaction journal (the complete next state, pre-commit).
pub const STAGING_FILE: &str = "staging.json";
/// The pre-mutation snapshot (the rollback's restore value).
pub const SNAPSHOT_FILE: &str = "snapshot.json";
/// The row lock (an atomic `mkdir`; a held lock IS the directory).
const LOCK_DIR: &str = "lock";
/// The switch state's schema stamp.
pub const SCHEMA_VERSION: u64 = 1;
/// How old a row lock may grow before a waiter reclaims it (the
/// automation store's lease; a crashed writer must not wedge the
/// store).
pub const STALE_LOCK_AFTER: Duration = Duration::from_secs(60);
/// The history bound: the most recent transitions, oldest first.
const HISTORY_MAX: usize = 100;

/// The state document the store persists (issue #199): the committed
/// model source, the conversion overlay, the stamps not yet drained,
/// and the recent transition history the idempotence check answers
/// from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchState {
    pub schema: u64,
    /// Bumped on every mutation — the optimistic-concurrency counter,
    /// also the transition ids' revision seed (the automation store's
    /// pattern, issue #101).
    pub revision: u64,
    /// The committed model source; `None` = unset, where the factory
    /// chain head is the source in effect.
    pub source: Option<String>,
    /// The conversion overlay (issue #199): the automations a
    /// committed switch converted, each with the pinned source it
    /// left — the rollback's exact restore value. The owner policy's
    /// blocked automations are never here.
    #[serde(default)]
    pub converted: Vec<AutomationConversion>,
    /// The impacts of the last committed switch (the preview and the
    /// confirm render the same rows; the idempotent replay answers
    /// from here, never by re-reading owners).
    #[serde(default)]
    pub last_impacts: Vec<AutomationImpact>,
    /// Stamps not yet written into the trace store; drained by
    /// [`SwitchStore::drain_stamps`], deduplicated by the trace
    /// store's own span-id check.
    #[serde(default)]
    pub pending_stamps: Vec<PendingStamp>,
    /// The recent committed transitions, oldest first; the replay
    /// answers from the newest `switch`.
    #[serde(default)]
    pub history: Vec<Transition>,
}

impl SwitchState {
    /// The first-run state: schema-stamped, revision 0, nothing
    /// recorded.
    pub fn empty() -> SwitchState {
        SwitchState {
            schema: SCHEMA_VERSION,
            revision: 0,
            source: None,
            converted: Vec::new(),
            last_impacts: Vec::new(),
            pending_stamps: Vec::new(),
            history: Vec::new(),
        }
    }
}

/// One work-item stamp a committed transition owes the trace store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingStamp {
    pub transition_id: String,
    /// `switch` or `rollback` — the span kind resolves from it.
    pub direction: String,
    pub item: ItemRef,
}

/// The store's errors, each named; `Display` carries the message.
#[derive(Debug, Clone, PartialEq)]
pub enum SwitchStoreError {
    /// The canonical flag is off. The store raises it BEFORE any read
    /// or write — the store layer's own enforcement (issue #199: the
    /// API layer rejects independently, and a flag-off deployment
    /// rejects on both, however the call arrived).
    FlagOff,
    /// The row lock is held by an in-flight (fresh) writer.
    Busy(String),
    /// The recorded source the request planned from no longer is the
    /// on-disk one (the state moved under the plan) — re-preview.
    /// Nothing was written.
    Stale(String),
    /// The operation is illegal in this state: not enrolled, nothing
    /// to roll back, from and to the same source. Nothing was written.
    Refused(String),
    /// A file read, write or rename failed. Between snapshot and
    /// rename this aborts the transaction with `state.json`
    /// byte-identical (the saved snapshot intact, issue #199).
    Io(String),
}

impl std::fmt::Display for SwitchStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SwitchStoreError::FlagOff => write!(
                f,
                "{} is off; the model-source switch is unavailable",
                spiral_core::switches::FLAG_ENV
            ),
            SwitchStoreError::Busy(reason) => {
                write!(f, "the switch row lock is held: {reason}")
            }
            SwitchStoreError::Stale(reason) => write!(f, "stale: {reason}"),
            SwitchStoreError::Refused(reason) => write!(f, "refused: {reason}"),
            SwitchStoreError::Io(reason) => write!(f, "switch store: {reason}"),
        }
    }
}

impl From<io::Error> for SwitchStoreError {
    fn from(e: io::Error) -> SwitchStoreError {
        SwitchStoreError::Io(e.to_string())
    }
}

fn io_error(e: impl std::fmt::Display, what: &str) -> SwitchStoreError {
    SwitchStoreError::Io(format!("{what}: {e}"))
}

/// Everything one confirm needs: the factory-side facts (enrollment,
/// chain, automations, directory), the queue snapshot, and the
/// recorded source the caller planned from — the stale guard's
/// comparison base (`None` = the state was unset: the chain head was
/// the source).
#[derive(Debug, Clone)]
pub struct ConfirmRequest {
    /// The manifest's enrollment (issue #199).
    pub enrolled: bool,
    /// The factory's `models.chain`, declaration order.
    pub chain: Vec<String>,
    /// The source the switch installs (`provider/model`).
    pub to: String,
    /// The recorded source the caller planned from, as the preview's
    /// row carried it (`None` = unset): a confirm against a moved
    /// state is stale, never a silent overwrite.
    pub expected_from: Option<String>,
    /// The automations' live state, as the automation store keeps it.
    pub automations: Vec<LiveAutomation>,
    /// The account directory the owner policy resolves against.
    pub directory: Option<AccountDirectory>,
    /// The queued and in-flight items the confirm stamps.
    pub queued_in_flight: Vec<ItemRef>,
}

/// What a committed (or idempotently replayed) operation did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SwitchOutcome {
    /// The transition the operation committed (or answered from
    /// history, when `idempotent`).
    pub transition: Transition,
    /// The state revision the commit wrote (unchanged when idempotent).
    pub revision: u64,
    /// The automations the operation converted (the overlay it left).
    pub converted: Vec<AutomationConversion>,
    /// The automations the owner policy held back — untouched,
    /// reported (issue #199; the replay answers from the committed
    /// document's own record).
    pub blocked: Vec<AutomationImpact>,
    /// Stamps appended into the trace store during this call.
    pub stamped: usize,
    /// Stamps left behind for a later [`SwitchStore::drain_stamps`].
    pub pending: usize,
    /// `true` when the call replayed an already-committed switch and
    /// wrote nothing — the idempotent second confirm (issue #199).
    pub idempotent: bool,
}

/// The pre-state a confirm saves (the rollback's restore value):
/// `state.json`'s exact document before the mutation, plus the
/// revision the confirm would write while the snapshot stands for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The document `state.json` held before the confirm staged
    /// anything.
    pub pre: SwitchState,
    /// The revision the confirm wrote — the committed state's
    /// revision while this snapshot is current.
    pub post_revision: u64,
}

/// The durable switch store rooted at a home directory.
#[derive(Debug, Clone)]
pub struct SwitchStore {
    home: PathBuf,
    stale_after: Duration,
}

impl SwitchStore {
    /// Open (or create) the store under `home`: creates
    /// `<home>/switch/` with mode `0700` as needed, and tightens an
    /// existing lax directory back (ADR-0001 D12).
    pub fn open(home: impl Into<PathBuf>) -> io::Result<SwitchStore> {
        Self::open_with_lease(home, STALE_LOCK_AFTER)
    }

    /// [`SwitchStore::open`] with an explicit lock lease — the test
    /// seam for reclaim behavior without waiting a full minute.
    pub fn open_with_lease(
        home: impl Into<PathBuf>,
        stale_after: Duration,
    ) -> io::Result<SwitchStore> {
        let home = home.into();
        let dir = home.join(SWITCH_DIR);
        if let Err(e) = fs::create_dir_all(&dir) {
            return Err(io::Error::new(
                e.kind(),
                format!("could not create {}: {e}", dir.display()),
            ));
        }
        enforce_dir_mode(&dir, 0o700)?;
        Ok(SwitchStore { home, stale_after })
    }

    /// The store home, under which `switch/` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    fn dir(&self) -> PathBuf {
        self.home.join(SWITCH_DIR)
    }

    fn state_path(&self) -> PathBuf {
        self.dir().join(STATE_FILE)
    }

    fn staging_path(&self) -> PathBuf {
        self.dir().join(STAGING_FILE)
    }

    fn snapshot_path(&self) -> PathBuf {
        self.dir().join(SNAPSHOT_FILE)
    }

    fn lock_path(&self) -> PathBuf {
        self.dir().join(LOCK_DIR)
    }

    /// Whether the row lock is held right now (a test-visible seam:
    /// the best-effort stamp writer runs after the lock drops).
    pub fn lock_held(&self) -> bool {
        self.lock_path().exists()
    }

    /// The committed state; a store never written is
    /// [`SwitchState::empty`], so readers never fail on absence.
    pub fn state(&self) -> Result<SwitchState, SwitchStoreError> {
        Ok(self.read_state()?.unwrap_or_else(SwitchState::empty))
    }

    /// The committed state at `home`, read WITHOUT creating anything —
    /// the read-only peek the preview route uses, where [`SwitchStore::open`]'s
    /// first-run directory creation would itself be a write against the
    /// preview's zero-write contract (issue #199). A store never written
    /// is [`SwitchState::empty`]. A stale journal left by a crashed
    /// transaction is NOT the state here either: only the mutating
    /// operations reconcile it, and the preview never reconciles (that
    /// would be a write).
    pub fn peek_state(home: impl Into<PathBuf>) -> Result<SwitchState, SwitchStoreError> {
        let path = home.into().join(SWITCH_DIR).join(STATE_FILE);
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(SwitchState::empty())
            }
            Err(e) => return Err(io_error(e, "could not read the switch state")),
        };
        serde_json::from_str(&content)
            .map(Some)
            .map_err(|e| SwitchStoreError::Io(format!("{STATE_FILE}: {e}")))
            .map(|read: Option<SwitchState>| read.unwrap_or_else(SwitchState::empty))
    }

    /// The state document, or `None` when never written. A staging
    /// journal left by a crashed transaction is NOT the state: the
    /// mutating operations reconcile it before every read
    /// ([`SwitchStore::recover_staging`]); plain readers read only the
    /// committed document.
    fn read_state(&self) -> Result<Option<SwitchState>, SwitchStoreError> {
        let content = match fs::read_to_string(self.state_path()) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(e, "could not read the switch state")),
        };
        serde_json::from_str(&content)
            .map(Some)
            .map_err(|e| SwitchStoreError::Io(format!("{STATE_FILE}: {e}")))
    }

    // ------------------------------------------------------------ preview

    /// The read-only preview (issue #199): the plan one request would
    /// apply, computed from data the caller read fresh. The row lock
    /// is not taken, no document is opened for writing, and an
    /// interrupted transaction is NOT reconciled (that would be a
    /// write; the mutating operations reconcile instead). Errors —
    /// flag off, not enrolled, a malformed target — return `Err` with
    /// the filesystem untouched: the zero-write contract holds on
    /// every path, which the byte-identical regression test proves.
    pub fn preview(
        &self,
        inputs: &SwitchInputs<'_>,
        to: &str,
        flag: bool,
    ) -> Result<SwitchPlan, SwitchStoreError> {
        plan_pure(inputs, to, flag).map_err(|error| preview_error(&error))
    }

    // ------------------------------------------------------------ locking

    /// The row lock: one atomic `mkdir`, never a blocking wait, with
    /// the automation store's single reclaim of a lease-expired lock.
    fn acquire_lock(&self) -> Result<RowLock, SwitchStoreError> {
        let mut reclaim_tried = false;
        loop {
            match fs::create_dir(self.lock_path()) {
                // No marker file: the directory's own mtime is the
                // freshness signal — there is no setup window for a
                // waiter to misread as staleness.
                Ok(()) => {
                    return Ok(RowLock {
                        path: self.lock_path(),
                    })
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if !reclaim_tried && self.lock_lease_expired()? {
                        reclaim_tried = true;
                        let _ = fs::remove_dir_all(self.lock_path());
                        continue;
                    }
                    return Err(SwitchStoreError::Busy(format!(
                        "the lock at {} is held or a fresh writer is mid-transaction",
                        self.lock_path().display()
                    )));
                }
                Err(e) => return Err(io_error(e, "could not take the switch row lock")),
            }
        }
    }

    /// Whether the lock's own mtime is older than the lease.
    fn lock_lease_expired(&self) -> Result<bool, SwitchStoreError> {
        let age = fs::metadata(self.lock_path())
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok());
        match age {
            Some(age) => Ok(age >= self.stale_after),
            None => Ok(false),
        }
    }

    // ----------------------------------------------------- reconciliation

    /// An interrupted transaction, recovered (under the caller's
    /// lock): completing it is the same atomic rename the confirm
    /// performed. Nothing else may precede it — a mutating path that
    /// ran over the pre-transaction state while a journal stands would
    /// be exactly the non-uniformity the issue forbids.
    fn recover_staging(&self) -> Result<(), SwitchStoreError> {
        let staging = self.staging_path();
        if !staging.exists() {
            return Ok(());
        }
        let body = fs::read_to_string(&staging)
            .map_err(|e| io_error(e, "could not read the switch journal"))?;
        let next: SwitchState = serde_json::from_str(&body).map_err(|e| {
            SwitchStoreError::Refused(format!(
                "the switch journal {STAGING_FILE} is unreadable: {e}"
            ))
        })?;
        self.persist_state(&next)?;
        if let Err(e) = fs::remove_file(&staging) {
            return Err(io_error(e, "could not remove the committed journal"));
        }
        Ok(())
    }

    /// The atomic state write: private-mode temp + `fs::rename`
    /// (ADR-0001 D12) — a crash leaves the state document entirely old
    /// or entirely new, never half of one.
    fn persist_state(&self, state: &SwitchState) -> Result<(), SwitchStoreError> {
        let body = serde_json::to_string(state)
            .map_err(|e| SwitchStoreError::Io(format!("{STATE_FILE}: {e}")))?;
        write_private_atomic(&self.state_path(), &body)
    }

    fn persist_staging(&self, state: &SwitchState) -> Result<(), SwitchStoreError> {
        let body = serde_json::to_string(state)
            .map_err(|e| SwitchStoreError::Io(format!("{STAGING_FILE}: {e}")))?;
        write_private_atomic(&self.staging_path(), &body)
    }

    fn persist_snapshot(&self, snapshot: &Snapshot) -> Result<(), SwitchStoreError> {
        let body = serde_json::to_string(snapshot)
            .map_err(|e| SwitchStoreError::Io(format!("{SNAPSHOT_FILE}: {e}")))?;
        write_private_atomic(&self.snapshot_path(), &body)
    }

    /// The saved snapshot, or `None` when no restore point exists.
    fn read_snapshot(&self) -> Result<Option<Snapshot>, SwitchStoreError> {
        let content = match fs::read_to_string(self.snapshot_path()) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(e, "could not read the switch snapshot")),
        };
        serde_json::from_str(&content)
            .map(Some)
            .map_err(|e| SwitchStoreError::Io(format!("{SNAPSHOT_FILE}: {e}")))
    }

    // ------------------------------------------------------------ confirm

    /// The atomic confirm (issue #199): the snapshot → journal →
    /// rename transaction, with the flag's independent gate, the stale
    /// guard, the idempotent replay and the owner policy's split.
    /// Conversions land as the overlay; blocked automations are
    /// carried through untouched and reported.
    pub fn confirm(
        &self,
        factory_version: &str,
        request: &ConfirmRequest,
    ) -> Result<SwitchOutcome, SwitchStoreError> {
        // The gate FIRST — the store layer's own rejection (issue
        // #199), before any lock, read or write.
        if !flag_enabled_env() {
            return Err(SwitchStoreError::FlagOff);
        }
        if !request.enrolled {
            return Err(SwitchStoreError::Refused(
                "the workspace manifest is not enrolled for the model-source switch".to_string(),
            ));
        }
        let _lock = self.acquire_lock()?;
        // Uniform recovery first: an interrupted transaction completes
        // by the same rename, so this confirm never acts on a
        // half-landed state.
        self.recover_staging()?;
        let current = self.state()?;

        // The idempotent replay (issue #199): already at the requested
        // source, the repeat returns the committed result and writes
        // nothing — no new revision, no second snapshot, no second
        // span.
        if current.source.as_deref() == Some(request.to.as_str()) {
            if let Some(transition) = current.history.iter().rev().find(|t| t.direction == "switch")
            {
                return Ok(SwitchOutcome {
                    transition: transition.clone(),
                    revision: current.revision,
                    converted: current.converted.clone(),
                    blocked: current
                        .last_impacts
                        .iter()
                        .filter(|row| row.action != "switched")
                        .cloned()
                        .collect(),
                    stamped: 0,
                    pending: current.pending_stamps.len(),
                    idempotent: true,
                });
            }
        }

        // The stale guard: the recorded source the caller planned from
        // must still be the on-disk one.
        if current.source != request.expected_from {
            return Err(SwitchStoreError::Stale(format!(
                "the switch state records {:?} now, not the planned from {:?}; preview again",
                current.source, request.expected_from
            )));
        }

        // The plan against fresh data — the same refusal semantics the
        // preview shows (the same-source check included). Pure: no
        // writes have happened and none will before the snapshot
        // stages.
        let inputs = SwitchInputs {
            enrolled: request.enrolled,
            chain: &request.chain,
            recorded: current.source.as_deref(),
            automations: &request.automations,
            directory: request.directory.as_ref(),
            queued_in_flight: request.queued_in_flight.clone(),
        };
        let plan = plan_pure(&inputs, &request.to, flag_enabled_env())
            .map_err(|error| preview_error(&error))?;
        if effective_source(&request.chain, current.source.as_deref())
            == Some(request.to.as_str())
        {
            return Err(SwitchStoreError::Refused(
                "the request's from and to name the same source".to_string(),
            ));
        }

        let transition = Transition::new(
            "switch",
            current.source.as_deref(),
            Some(&request.to),
            current.revision + 1,
        );
        self.commit(
            factory_version,
            &current,
            &plan,
            Some(request.to.clone()),
            &request.queued_in_flight,
            &transition,
        )
    }

    /// The shared commit tail of confirm and rollback: snapshot →
    /// staging → rename → stamp (issue #199's transaction). `source`
    /// carries the committed value the caller chose (`None` for a
    /// rollback's restore).
    fn commit(
        &self,
        factory_version: &str,
        current: &SwitchState,
        plan: &SwitchPlan,
        source: Option<String>,
        queued: &[ItemRef],
        transition: &Transition,
    ) -> Result<SwitchOutcome, SwitchStoreError> {
        let mut next = current.clone();
        next.schema = SCHEMA_VERSION;
        next.revision = current.revision + 1;
        next.source = source;
        next.pending_stamps = stamp_list(queued, transition);

        // The overlay merge (confirm paths): this switch's conversions
        // replace whatever overlay entries named the same automations;
        // entries for automations elsewhere keep (an earlier switch
        // converted them to a source this switch does not touch — the
        // rollback restores the whole document exactly, so the merge
        // is confined to the committed document's lifetime).
        let switching: Vec<String> = plan
            .conversions
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let mut converted: Vec<AutomationConversion> = next
            .converted
            .iter()
            .filter(|c| !switching.contains(&c.name))
            .cloned()
            .collect();
        converted.extend(plan.conversions.iter().cloned());
        next.converted = converted;
        next.last_impacts = plan.impacts.clone();
        next.history.push(transition.clone());
        if next.history.len() > HISTORY_MAX {
            next.history.remove(0);
        }

        // 1. The save point BEFORE any mutation: the pre-state,
        //    atomically. A failure here (the injected-failure test
        //    makes the write itself fail) aborts with `state.json`
        //    byte-identical — the saved snapshot intact, exactly what
        //    the rollback consumes.
        let snapshot = Snapshot {
            pre: current.clone(),
            post_revision: next.revision,
        };
        self.persist_snapshot(&snapshot)?;

        // 2. The journal: the complete next state, written before the
        //    rename. A crash after this point (before or mid-rename)
        //    leaves a recoverable world: the next mutating operation
        //    completes the transaction by the same rename.
        self.persist_staging(&next)?;

        // 3. The commit — one atomic rename. `state.json` now holds
        //    the next state and the journal is gone; a crash lands on
        //    exactly one side of it, never between
        //    (crash-mid-transaction uniformity, issue #199).
        self.persist_state(&next)?;
        if let Err(e) = fs::remove_file(self.staging_path()) {
            return Err(io_error(e, "could not remove the committed journal"));
        }

        // The fleet record, best-effort: its deterministic id dedups a
        // replay (the item stamps below are the contract; the fleet
        // span is the one audit row they do not repeat).
        if let Ok(trace) = self.trace() {
            let timestamp = now_rfc3339();
            let fleet = span_model_source_fleet(
                &timestamp,
                factory_version,
                transition,
                &plan.conversions,
            );
            let _ = trace.append(&fleet);
        }

        // 4. The item stamps, best-effort inline: every affected item's
        //    timeline folds the transition; a failure leaves them
        //    pending for the reconciliation pass (ids are
        //    deterministic, so a re-drain dedups).
        let stamped = self.append_pending_locked(factory_version).unwrap_or(0);
        let pending = self.state()?.pending_stamps.len();

        Ok(SwitchOutcome {
            transition: transition.clone(),
            revision: next.revision,
            converted: next.converted,
            blocked: plan.blocked.clone(),
            stamped,
            pending,
            idempotent: false,
        })
    }

    // ----------------------------------------------------------- rollback

    /// The rollback (issue #199): restore the saved snapshot exactly,
    /// stamp `model_source_rolled_back` on every affected item, then
    /// release the snapshot. The flag gate and the row lock apply as
    /// on every mutation; a store without a snapshot — or with a
    /// snapshot matching neither the committed state nor the state it
    /// preceded — refuses, never guesses.
    pub fn rollback(
        &self,
        factory_version: &str,
        queued: &[ItemRef],
    ) -> Result<SwitchOutcome, SwitchStoreError> {
        if !flag_enabled_env() {
            return Err(SwitchStoreError::FlagOff);
        }
        let _lock = self.acquire_lock()?;
        self.recover_staging()?;
        let current = self.state()?;
        let snapshot = match self.read_snapshot()? {
            Some(snapshot) => snapshot,
            None => {
                return Err(SwitchStoreError::Refused(
                    "there is no switch snapshot to roll back to".to_string(),
                ))
            }
        };
        let matches_committed = snapshot.post_revision == current.revision;
        // A switch that failed before its commit (the snapshot stands,
        // the state never moved): the restore is the same document
        // under a fresh revision — the cleanup half of "a failed
        // switch leaves the saved snapshot intact, and the rollback
        // succeeds" (issue #199).
        let matches_pre = snapshot.pre.revision == current.revision;
        if !matches_committed && !matches_pre {
            return Err(SwitchStoreError::Stale(format!(
                "the snapshot records a switch at revision {} while the state stands at {}; \
                 confirm again to refresh it",
                snapshot.post_revision, current.revision
            )));
        }

        let transition = Transition::new(
            "rollback",
            current.source.as_deref(),
            snapshot.pre.source.as_deref(),
            current.revision + 1,
        );

        // The restore value is exactly the snapshot's pre-state under a
        // fresh revision: the overlay converts back to the pinned
        // values and the source returns to what it was — `None`
        // included.
        let mut next = snapshot.pre.clone();
        next.schema = SCHEMA_VERSION;
        next.revision = current.revision + 1;
        next.pending_stamps = stamp_list(queued, &transition);
        next.history.push(transition.clone());
        if next.history.len() > HISTORY_MAX {
            next.history.remove(0);
        }

        self.persist_staging(&next)?;
        self.persist_state(&next)?;
        if let Err(e) = fs::remove_file(self.staging_path()) {
            return Err(io_error(e, "could not remove the committed journal"));
        }
        // The snapshot served: remove it only after the restore landed,
        // so a crash before this line leaves a recoverable world (the
        // next rollback re-cleans it by the revision guard above).
        if let Err(e) = fs::remove_file(self.snapshot_path()) {
            return Err(io_error(e, "could not remove the spent snapshot"));
        }

        let stamped = {
            // The fleet record, best-effort (deterministic id dedups a
            // replay).
            if let Ok(trace) = self.trace() {
                let timestamp = now_rfc3339();
                let fleet = span_model_source_fleet(
                    &timestamp,
                    factory_version,
                    &transition,
                    &plan_of_snapshot(&snapshot).conversions,
                );
                let _ = trace.append(&fleet);
            }
            self.append_pending_locked(factory_version).unwrap_or(0)
        };
        let pending = self.state()?.pending_stamps.len();
        let revision = next.revision;
        Ok(SwitchOutcome {
            transition,
            revision,
            converted: snapshot.pre.converted,
            blocked: Vec::new(),
            stamped,
            pending,
            idempotent: false,
        })
    }

    // -------------------------------------------------------------- stamps

    /// The reconciliation pass (issue #199): every pending stamp is
    /// appended to the trace store — the store's own span-id dedup
    /// makes a re-drain a no-op — and the drained ones are cleared. A
    /// stamp whose append failed stays pending.
    pub fn drain_stamps(
        &self,
        factory_version: &str,
    ) -> Result<usize, SwitchStoreError> {
        let _lock = self.acquire_lock()?;
        self.recover_staging()?;
        self.append_pending_locked(factory_version)
    }

    /// The pending stamps' append, WITHOUT the lock — the caller holds
    /// it (confirm and rollback drain inline inside their transaction's
    /// lock; [`SwitchStore::drain_stamps`] is the standalone pass).
    fn append_pending_locked(
        &self,
        factory_version: &str,
    ) -> Result<usize, SwitchStoreError> {
        let mut state = self.state()?;
        if state.pending_stamps.is_empty() {
            return Ok(0);
        }
        let trace = self.trace()?;
        let mut remaining = Vec::new();
        let mut drained = 0usize;
        for stamp in &state.pending_stamps {
            let Some(transition) = state.history.iter().find(|t| t.id == stamp.transition_id)
            else {
                // A history-trimmed stamp: the append is deterministic,
                // but the kind must come from the record — drop it
                // rather than write a span with a wrong kind.
                drained += 1;
                continue;
            };
            let transition = transition.clone();
            let timestamp = now_rfc3339();
            let span = span_model_source_transition(
                &timestamp,
                &stamp.item,
                factory_version,
                &transition,
            );
            match trace.append(&span) {
                Ok(_) => drained += 1,
                Err(_) => remaining.push(stamp.clone()),
            }
        }
        state.pending_stamps = remaining;
        self.persist_state(&state)?;
        Ok(drained)
    }

    /// The trace store over the same home (the stamps' sink). The
    /// `traces/` subtree it may create is the fleet's usual evidence
    /// directory, not switch-state.
    fn trace(&self) -> Result<TraceStore, SwitchStoreError> {
        TraceStore::open(&self.home)
            .map_err(|e| io_error(e, "could not open the trace store for the switch stamps"))
    }
}

/// The stamps one committed transition produces: one per affected item
/// (the fleet record is written once, directly, by
/// [`SwitchStore::drain_stamps_all`]).
fn stamp_list(queued: &[ItemRef], transition: &Transition) -> Vec<PendingStamp> {
    queued
        .iter()
        .map(|item| PendingStamp {
            transition_id: transition.id.clone(),
            direction: transition.direction.clone(),
            item: item.clone(),
        })
        .collect()
}

/// The (possibly absent) plan a snapshot's pre-state committed under —
/// the rollback's fleet record renders the committed conversions from
/// the pre-history's last switch when the state carries them.
fn plan_of_snapshot(snapshot: &Snapshot) -> SwitchPlan {
    let last_switch = snapshot
        .pre
        .history
        .iter()
        .rev()
        .find(|t| t.direction == "switch");
    SwitchPlan {
        from: last_switch.and_then(|t| t.from.clone()),
        to: last_switch
            .and_then(|t| t.to.clone())
            .unwrap_or_default(),
        impacts: snapshot.pre.last_impacts.clone(),
        conversions: snapshot.pre.converted.clone(),
        blocked: Vec::new(),
        queued_in_flight: Vec::new(),
    }
}

/// A timestamp for the switch spans, RFC 3339 UTC (`lifecycle::iso`).
fn now_rfc3339() -> String {
    lifecycle::iso(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs_f64()),
    )
    .unwrap_or_default()
}

/// Map the pure layer's refusal onto the store error shape (nothing
/// wrote — the plan is computed from reads alone).
fn preview_error(error: &spiral_core::switches::SwitchError) -> SwitchStoreError {
    match error {
        spiral_core::switches::SwitchError::FlagOff => SwitchStoreError::FlagOff,
        spiral_core::switches::SwitchError::NotEnrolled => SwitchStoreError::Refused(
            "the workspace manifest is not enrolled for the model-source switch".to_string(),
        ),
        spiral_core::switches::SwitchError::BadSource(source) => SwitchStoreError::Refused(
            format!("model source {source:?} is not a provider/model reference"),
        ),
        spiral_core::switches::SwitchError::Directory(error) => {
            SwitchStoreError::Refused(format!("account directory: {error}"))
        }
    }
}

/// Keep a directory owner-only (ADR-0001 D12): created `0700`; an
/// existing lax directory is tightened back.
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Private-mode temp + atomic rename (ADR-0001 D12): the one write
/// primitive this store uses, so every document — state, journal,
/// snapshot — is crash-atomic on its own.
fn write_private_atomic(path: &Path, body: &str) -> Result<(), SwitchStoreError> {
    use std::io::Write;
    let temp = path.with_extension("tmp");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|e| io_error(e, &format!("could not write {}", temp.display())))?;
    file.write_all(body.as_bytes())
        .map_err(|e| io_error(e, &format!("could not write {}", temp.display())))?;
    if let Err(e) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(io_error(e, &format!("could not replace {}", path.display())));
    }
    Ok(())
}

/// The row lock's release: the directory's removal — a crash releases
/// it for free (the automation store's convention).
struct RowLock {
    path: PathBuf,
}

impl Drop for RowLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
