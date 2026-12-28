//! spiral_core::subagent - subagents, child inboxes and permission
//! permits under a parent run (issue #4682).
//!
//! A parent run spawns subagents; each subagent has an identity
//! ([`SubagentId`]), an inbox ([`InboxEntry`]) and a lifecycle state
//! ([`SubagentState`]) the trace store folds alongside the work-item
//! states (handoff step 1). Actions requiring approval are serialized
//! through one permission permit (at most one holder at a time, the
//! `PermissionPermitSeat`) held only for the duration of the gated
//! action itself.
//!
//! The defect the issue designs out: a finishing subagent that scanned
//! every child inbox while holding the permit stacked serial scans and
//! delayed every later protocol frame. So the child-inbox lookup here
//! is a shared, deduplicated one ([`SubagentSupervisor::resolve`]):
//!
//!   - it is owned by the parent run (the supervisor), keyed by
//!     subagent identity, and refreshed OUTSIDE the permit - a
//!     finishing subagent acquires the permit only to act on
//!     already-resolved data ([`SubagentSupervisor::process_resolved`],
//!     which takes the live [`PermitGuard`]),
//!   - it resolves once per change and serves every simultaneous
//!     finisher from that one shared view (one scan; every serve
//!     counts in `views_served_total`),
//!   - every inbox entry carries claim state, and a claim is an atomic
//!     test-and-set, so entries are handled exactly once however many
//!     finishers race,
//!   - the update handler ([`SubagentSupervisor::handle_update`]) only
//!     routes frames: it never resolves and never waits on the permit,
//!     so later frames keep landing while a gated action is in flight,
//!   - terminal subagents are compacted: their inbox residual is
//!     archived and their record leaves the active lookup, so a
//!     long-lived parent's active lookup never grows with finished
//!     children (the retained archive is bounded by
//!     [`SUBAGENT_MAX_ARCHIVE`]).
//!
//! Concurrency primitives (`std::sync`) are the module's whole runtime
//! surface, the same discipline `run_events` keeps: no I/O, no clock,
//! no spawning. Every blocking wait is on the module's own condvars
//! (`resolve`'s joiners wait for the in-flight scan, the permit taker
//! waits for the seat), never on wall-clock time.

pub const SOURCE: &str = "spiral";

/// The span kind of a subagent spawn (issue #4682).
pub const KIND_SPAWNED: &str = "subagent_spawned";
/// The span kind of a subagent state move (issue #4682) - `attrs.state`.
pub const KIND_STATE: &str = "subagent_state";
/// The span kind of a subagent finish (issue #4682) - `attrs.status`.
pub const KIND_FINISHED: &str = "subagent_finished";
/// The span kind of a winning inbox-entry claim (issue #4682) - the
/// exactly-once record; a claim not won by its holder writes no span.
pub const KIND_CLAIMED: &str = "inbox_entry_claimed";

/// The span attribute carrying the subagent identity, `parent.child`.
pub const ATTR_SUBAGENT: &str = "subagent";
/// The span attribute carrying a subagent lifecycle state name.
pub const ATTR_STATE: &str = "state";
/// The span attribute carrying a subagent finish status name.
pub const ATTR_STATUS: &str = "status";
/// The span attribute carrying the claimed inbox entry's id.
pub const ATTR_ENTRY: &str = "entry";

/// The number of archived terminal-subagent inboxes the supervisor
/// retains (issue #4682, pitfall 4): the archive beyond this cap drops
/// its oldest records - the cumulative counters never reset, so the
/// accounting stays exact while the retained list stays bounded.
pub const SUBAGENT_MAX_ARCHIVE: usize = 64;

use crate::span::{span_id, ItemRef, Span, Stage};
use serde_json::{json, Map as JsonMap, Value as Json};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

// ------------------------------------------------------------- identity

/// The identity of one subagent under its parent run (issue #4682):
/// the parent run's number and the child's own run number. The shape
/// the shared lookup keys on and the spans carry (`1.2` - run 1's
/// second child).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct SubagentId {
    /// The parent run's number.
    pub parent_run: u64,
    /// The child's own run number within the parent's stream.
    pub child_run: u64,
}

impl SubagentId {
    /// The identity from its two run numbers.
    pub const fn new(parent_run: u64, child_run: u64) -> SubagentId {
        SubagentId {
            parent_run,
            child_run,
        }
    }

    /// The spans' attribute spelling: `parent.child`.
    pub fn attr(&self) -> String {
        format!("{}.{}", self.parent_run, self.child_run)
    }

    /// Parse the identity back from its `parent.child` spelling.
    pub fn parse(text: &str) -> Option<SubagentId> {
        let (parent, child) = text.split_once('.')?;
        Some(SubagentId {
            parent_run: parent.parse().ok()?,
            child_run: child.parse().ok()?,
        })
    }
}

impl fmt::Display for SubagentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.parent_run, self.child_run)
    }
}

// --------------------------------------------------------------- states

/// A subagent's lifecycle state (issue #4682), serialised in
/// snake_case. The last three are terminal: a subagent reaching one
/// has its inbox compacted out of the active lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentState {
    /// Spawned under the parent run; its inbox accepts frames.
    Spawned,
    /// Working: work is in flight.
    Working,
    /// Finishing: the finish flow is on the shared lookup and the
    /// permit; frames are still accepted until the terminal move.
    Finishing,
    /// Finished successfully (terminal).
    Succeeded,
    /// Finished with a failure (terminal).
    Failed,
    /// Finished cancelled (terminal).
    Cancelled,
}

impl SubagentState {
    /// The state's serialised name - the snake_case spelling the
    /// spans' `state` / `status` attributes and the fold keep.
    pub fn as_name(&self) -> &'static str {
        match self {
            SubagentState::Spawned => "spawned",
            SubagentState::Working => "working",
            SubagentState::Finishing => "finishing",
            SubagentState::Succeeded => "succeeded",
            SubagentState::Failed => "failed",
            SubagentState::Cancelled => "cancelled",
        }
    }

    /// The state a name names - `None` for anything unshipped.
    pub fn parse_name(name: &str) -> Option<SubagentState> {
        let state = match name {
            "spawned" => SubagentState::Spawned,
            "working" => SubagentState::Working,
            "finishing" => SubagentState::Finishing,
            "succeeded" => SubagentState::Succeeded,
            "failed" => SubagentState::Failed,
            "cancelled" => SubagentState::Cancelled,
            _ => return None,
        };
        Some(state)
    }

    /// Whether reaching this state compacts the subagent's inbox out
    /// of the active structures (issue #4682, pitfall 4).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            SubagentState::Succeeded | SubagentState::Failed | SubagentState::Cancelled
        )
    }
}

impl fmt::Display for SubagentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_name())
    }
}

// ---------------------------------------------------------------- inbox

/// One entry in a subagent's inbox (issue #4682): a protocol frame's
/// payload with its id (the dedupe key), its frame kind, the payload
/// and the arrival timestamp. The claim state rides the entry and can
/// only move `unclaimed` -> `claimed` - the atomic transition every
/// exactly-once guarantee is built on.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct InboxEntry {
    /// The entry's id - unique per parent run; a re-delivered id is
    /// reported back ([`UpdateEffect::Deduped`]) and never appended
    /// again.
    pub id: String,
    /// The frame kind the entry carries (`approval_reply`, `result`, ...).
    pub kind: String,
    /// The frame's payload (opaque to the lookup; approval replies are
    /// the entries a permit-gated action applies).
    pub payload: Json,
    /// The arrival timestamp (the caller's clock).
    pub ts: String,
    /// The per-entry claim state (issue #4682, pitfall 5).
    pub claim: EntryClaim,
}

impl InboxEntry {
    /// A fresh, unclaimed payload entry.
    pub fn new(
        id: impl Into<String>,
        kind: impl Into<String>,
        payload: Json,
        ts: impl Into<String>,
    ) -> InboxEntry {
        InboxEntry {
            id: id.into(),
            kind: kind.into(),
            payload,
            ts: ts.into(),
            claim: EntryClaim::Unclaimed,
        }
    }
}

/// The claim state of one inbox entry (issue #4682): `unclaimed` until
/// an atomic test-and-set names its single holder. A claimed entry is
/// never claimable again - two finishers cannot both act on it, and no
/// third pass can pick it up either.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EntryClaim {
    /// No finisher has taken the entry yet.
    Unclaimed,
    /// Claimed by exactly one subagent identity.
    Claimed { holder: SubagentId },
}

// --------------------------------------------------------------- permit

/// One action that requires approval (issue #4682, handoff step 2):
/// the permit is scoped to this action - acquired for its duration,
/// released the moment it is done.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GatedAction {
    /// The finisher applies one approval reply it claimed from the
    /// shared view.
    ApplyApprovalReply { entry: String },
}

impl GatedAction {
    /// The action's stable snake_case name (the seat's diagnostics).
    pub fn name(&self) -> &'static str {
        match self {
            GatedAction::ApplyApprovalReply { .. } => "apply_approval_reply",
        }
    }

    /// The entry the action names, when it names one.
    pub fn entry(&self) -> Option<&str> {
        match self {
            GatedAction::ApplyApprovalReply { entry } => Some(entry),
        }
    }
}

/// The permission permit's seat: at most one `(holder, action)` at a
/// time (issue #4682). `acquire` waits for the seat; `try_acquire`
/// reports the holder and is never a wait. The seat is released when
/// the [`PermitGuard`] drops - the hold lasts exactly the gated
/// action's duration.
#[derive(Debug, Default)]
struct PermissionPermitSeat {
    seat: Mutex<Option<(SubagentId, String)>>,
    woke: Condvar,
}

impl PermissionPermitSeat {
    /// Acquire the seat, waiting on the module's condvar until it is
    /// free (the only wait a permit taker ever does).
    fn acquire(&self, holder: SubagentId, action: &GatedAction) {
        let mut seat = self.seat.lock().unwrap_or_else(|e| e.into_inner());
        while seat.is_some() {
            seat = self.woke.wait(seat).unwrap_or_else(|e| e.into_inner());
        }
        *seat = Some((holder, action.name().to_string()));
    }

    /// Try to acquire the seat without waiting: an error that names
    /// the holder when it is taken (the non-blocking face the
    /// update-handler side and tests read).
    fn try_acquire(&self, holder: SubagentId, action: &GatedAction) -> Result<(), SubagentError> {
        let mut seat = self.seat.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((held, _)) = &*seat {
            return Err(SubagentError::PermitBusy { holder: *held });
        }
        *seat = Some((holder, action.name().to_string()));
        Ok(())
    }

    /// Release the seat; only the holder's own release is honoured.
    fn release(&self, holder: SubagentId) {
        let mut seat = self.seat.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(&*seat, Some((held, _)) if *held == holder) {
            *seat = None;
            drop(seat);
            self.woke.notify_all();
        }
    }

    /// The seat's current holder and action name, `None` when free.
    fn held(&self) -> Option<(SubagentId, String)> {
        self.seat
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|(holder, action)| (*holder, action.clone()))
    }
}

/// A live hold of the permission permit (issue #4682): the guard a
/// finisher's gated action carries from acquire to drop. Deliberately
/// not `Send` - a permit is a thread-local fact, and the holder's
/// identity is the release check's anchor.
pub struct PermitGuard {
    holder: SubagentId,
    seat: Arc<PermissionPermitSeat>,
    /// The type-system's no-`Send` pin.
    _pin: std::marker::PhantomData<*mut ()>,
}

impl PermitGuard {
    /// The holder the guard was acquired for.
    pub fn holder(&self) -> SubagentId {
        self.holder
    }

    /// Whether this guard's holder still owns the seat.
    pub fn is_live(&self) -> bool {
        match self.seat.held() {
            Some((holder, _)) => holder == self.holder,
            None => false,
        }
    }
}

impl Drop for PermitGuard {
    fn drop(&mut self) {
        self.seat.release(self.holder);
    }
}

// --------------------------------------------------------------- frames

/// One protocol frame on the update-handler path (issue #4682,
/// handoff step 5): a delivery into a child's inbox, or a child state
/// move. The handler routes these only - it never resolves and never
/// waits on the permit.
#[derive(Debug, Clone, PartialEq)]
pub enum SubagentFrame {
    /// Deliver one entry into the named subagent's inbox.
    Delivered {
        /// The inbox's owner.
        to: SubagentId,
        /// The entry (fresh, unclaimed).
        entry: InboxEntry,
    },
    /// Move a child's lifecycle state; a terminal move compacts.
    StatusChanged {
        /// The child whose state moves.
        child: SubagentId,
        /// The state it moves to.
        state: SubagentState,
    },
}

/// What the update handler did with one frame (issue #4682).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateEffect {
    /// The entry was appended to the child's inbox.
    Delivered { to: SubagentId, entry: String },
    /// The entry id was already present - deduped, not appended again.
    Deduped { to: SubagentId, entry: String },
    /// The delivery was refused: no live child with that identity
    /// (never spawned, or terminal and compacted).
    RefusedDelivery { to: SubagentId, entry: String },
    /// The state move was applied; `from` is the previous state.
    StateChanged {
        child: SubagentId,
        from: Option<SubagentState>,
        to: SubagentState,
        /// Whether the move was terminal and compaction ran.
        compacted: bool,
    },
}

// ------------------------------------------------------------ the lookup

/// The context one scan hook runs with (issue #4682): the resolution's
/// generation and the permit's seat at scan time. Pitfall one's
/// regression reads the seat through this: a correct finisher's scan
/// sees the seat free (it holds no permit while resolving), while a
/// concurrent flow's seat may legitimately be taken - the two cases
/// are distinguishable by holder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanContext {
    /// The resolution's generation: 1 for the first scan and so on.
    pub generation: u64,
    /// The permit's current seat - `None` when no gated action is in
    /// flight.
    pub permit: Option<(SubagentId, String)>,
}

/// One child's inbox as the fresh scan saw it (issue #4682): the
/// identity and the still-unclaimed entries in arrival order.
#[derive(Debug, Clone, PartialEq)]
pub struct ChildScan {
    /// The subagent identity the inbox belongs to.
    pub child: SubagentId,
    /// The inbox's unclaimed entries, in arrival order.
    pub entries: Vec<InboxEntry>,
}

/// The scan seam (issue #4682): the lookup calls the hook with the
/// context and the fresh snapshot, and serves whatever it returns -
/// the identity default passes the snapshot through, tests intercept
/// to slow, synchronize and observe. Never runs under any lock.
pub type ScanHook = Arc<dyn Fn(ScanContext, Vec<ChildScan>) -> Vec<ChildScan> + Send + Sync>;

/// The entries one resolution serves per subagent identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEntry {
    /// The entry's id.
    pub id: String,
    /// The frame kind.
    pub kind: String,
    /// The child whose inbox holds the entry.
    pub owner: SubagentId,
}

impl ResolvedEntry {
    /// The resolved entry for one inbox entry.
    fn of(entry: &InboxEntry, owner: SubagentId) -> ResolvedEntry {
        ResolvedEntry {
            id: entry.id.clone(),
            kind: entry.kind.clone(),
            owner,
        }
    }
}

/// One resolution's shared view (issue #4682): the generation it was
/// built at and the pending (still-unclaimed) entries across every
/// active child's inbox - the union the lookup serves every finishing
/// subagent from. Each entry names the child whose inbox holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedView {
    /// The generation of the scan this view came from.
    pub generation: u64,
    /// The view's entries, every active child's pending ones.
    pub entries: Vec<ResolvedEntry>,
}

/// One archived terminal-subagent inbox (issue #4682, retention): the
/// record that replaces the child's live inbox in the compacted
/// structures - its claims are complete, its residual is counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedInbox {
    /// The subagent identity whose inbox was archived.
    pub child: SubagentId,
    /// The terminal state it reached.
    pub state: SubagentState,
    /// How many of the inbox's entries were claimed (processed) when
    /// the child terminal-ed.
    pub claimed: usize,
    /// How many unclaimed entries the compaction archived - entries
    /// no finisher claimed, counted out of the active structures.
    pub unclaimed: usize,
}

/// What happens on a spawn (issue #4682).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnEffect {
    /// The child registered with a fresh inbox in `spawned`.
    Spawned { child: SubagentId },
    /// The identity already had a live record - nothing changed.
    AlreadyActive { child: SubagentId },
}

/// What `process_resolved` claimed for one finisher (issue #4682).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutcome {
    /// The entries this finisher claimed (the atomic winners), with
    /// the child whose inbox holds each.
    pub claimed: Vec<ResolvedEntry>,
    /// Entries of the view this finisher could not claim - each was
    /// claimed (or archived) by someone else. Skipped, not lost.
    pub skipped: usize,
}

/// What the composed finish flow did (issue #4682).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishOutcome {
    /// The shared view's generation the finisher resolved against.
    pub generation: u64,
    /// The claimed entries under the permit.
    pub claimed: Vec<ResolvedEntry>,
}

/// The module's failures (issue #4682).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentError {
    /// No live child with that identity (unknown, or terminal and
    /// compacted out).
    UnknownChild(SubagentId),
    /// A lifecycle-order invariant was violated - e.g. a resolution
    /// attempted while the caller's own permit is held.
    Invariant(String),
    /// The permit seat is held by the named holder (from
    /// `try_acquire_permit`: never a wait).
    PermitBusy { holder: SubagentId },
    /// A `process_resolved` without the live permit it requires.
    PermitNotHeld,
}

impl fmt::Display for SubagentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SubagentError::UnknownChild(id) => {
                write!(f, "no live subagent {id} under this parent run")
            }
            SubagentError::Invariant(reason) => write!(f, "invariant violated: {reason}"),
            SubagentError::PermitBusy { holder } => {
                write!(f, "the permission permit is held by subagent {holder}")
            }
            SubagentError::PermitNotHeld => {
                write!(f, "process_resolved requires the live permit guard")
            }
        }
    }
}

impl std::error::Error for SubagentError {}

// ---------------------------------------------------------- the supervisor

/// One child's live record (issue #4682): its lifecycle state and its
/// inbox. Terminal children leave the map at their terminal move.
#[derive(Debug, Clone, PartialEq)]
struct ChildRecord {
    state: SubagentState,
    inbox: Vec<InboxEntry>,
}

/// The resolution state (issue #4682): the dedup machinery - at most
/// one scan in flight, how many finishers wait to join it, and how
/// far the published views have come. Whether the structures changed
/// since the last scan lives on the supervisor's dirty flag (the
/// single source of truth both the frame path and the scans read).
#[derive(Clone, Copy, PartialEq, Eq)]
struct ResolvingState {
    /// The generation of the scan in flight, `None` when idle.
    in_flight: Option<u64>,
    /// The highest published generation.
    published: u64,
    /// Finishers waiting to be told the in-flight scan is done.
    waiting: u64,
}

/// The supervisor's counters (issue #4682): cumulative, never reset,
/// the tests' and the observability's exact accounting.
#[derive(Debug, Default)]
struct Counters {
    archived_total: AtomicU64,
    archived_unclaimed_total: AtomicU64,
    delivered_total: AtomicU64,
    deduped_total: AtomicU64,
    refused_total: AtomicU64,
    scans_total: AtomicU64,
    views_served_total: AtomicU64,
    claims_won_total: AtomicU64,
    claims_missed_total: AtomicU64,
    permit_holds_total: AtomicU64,
}

/// The supervisor's current counters and structure sizes (issue
/// #4682): the tests' evidence surface and the observability face.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SubagentStats {
    /// Live children right now.
    pub active_children: usize,
    /// Resolved views keyed in the active lookup right now - the
    /// pitfall-4 bound: equals `active_children`.
    pub active_lookup_len: usize,
    /// Retained archive records this moment (at most
    /// [`SUBAGENT_MAX_ARCHIVE`]).
    pub archived_len: usize,
    /// Archived inbox records ever kept (beyond the retained cap the
    /// record list drops - the counter does not reset).
    pub archived_total: u64,
    /// Unclaimed entries archived by compactions this parent has seen.
    pub archived_unclaimed_total: u64,
    /// Entries accepted into some inbox this parent has seen.
    pub delivered_total: u64,
    /// Deliveries deduped (an id already present) this parent has seen.
    pub deduped_total: u64,
    /// Deliveries refused (unknown child) this parent has seen.
    pub refused_total: u64,
    /// Scans the lookup ran this parent has seen.
    pub scans_total: u64,
    /// Finishers served from a shared view this parent has seen.
    pub views_served_total: u64,
    /// Finishers waiting to join an in-flight scan right now.
    pub waiting_resolutions: u64,
    /// Claims won (the atomic winners) this parent has seen.
    pub claims_won_total: u64,
    /// Claim attempts that missed (someone else claimed, or the entry
    /// was archived, first) - skipped, never lost.
    pub claims_missed_total: u64,
    /// Permit holds this parent has seen.
    pub permit_holds_total: u64,
}

/// The parent run's subagent supervisor (issue #4682): the owner of
/// every child identity, inbox, the shared child-inbox lookup and the
/// permission permit. One per parent run; sharable across threads
/// (every lock is the module's own, no wall-clock wait anywhere).
///
/// The finishing flow (each step lives on the supervisor):
///   1. `set_state(child, Finishing)` - the frame path stays open,
///   2. `resolve(child)` - the shared, deduplicated refresh, OUTSIDE
///      the permit; simultaneous finishers join one scan,
///   3. `acquire_permit(child, action)` - the permit, held from here
///      to drop only,
///   4. `process_resolved(&guard, child, &view)` - the claims (the
///      exactly-once step) and the gated action on already-resolved
///      data,
///   5. drop the guard, then `set_state(child, terminal)` - the
///      compaction.
///
/// [`finish_flow`](SubagentSupervisor::finish_flow) composes the five
/// steps once, for callers that need no work of their own between
/// them.
pub struct SubagentSupervisor {
    run: u64,
    children: Mutex<BTreeMap<SubagentId, ChildRecord>>,
    views: Mutex<HashMap<SubagentId, ResolvedView>>,
    resolving: Mutex<ResolvingState>,
    resolution_woke: Condvar,
    permit: Arc<PermissionPermitSeat>,
    hook: ScanHook,
    archive: Mutex<Vec<ArchivedInbox>>,
    dirty: AtomicBool,
    counters: Counters,
}

impl SubagentSupervisor {
    /// A supervisor over `parent_run` with the default scan hook - the
    /// identity pass-through of its own snapshot.
    pub fn new(parent_run: u64) -> Self {
        let hook: ScanHook = Arc::new(|_context, snapshot| snapshot);
        Self::with_hook(parent_run, hook)
    }

    /// A supervisor over `parent_run` whose lookup defers its scans to
    /// `hook` (the tests' seam: slow, synchronized, observing). The
    /// hook never runs under a supervisor lock; the snapshot it gets
    /// was copied under the children lock, and its return replaces the
    /// published view wholesale.
    pub fn with_hook(parent_run: u64, hook: ScanHook) -> Self {
        SubagentSupervisor {
            run: parent_run,
            children: Mutex::new(BTreeMap::new()),
            views: Mutex::new(HashMap::new()),
            resolving: Mutex::new(ResolvingState {
                in_flight: None,
                published: 0,
                waiting: 0,
            }),
            resolution_woke: Condvar::new(),
            permit: Arc::new(PermissionPermitSeat {
                seat: Mutex::new(None),
                woke: Condvar::new(),
            }),
            hook,
            archive: Mutex::new(Vec::new()),
            dirty: AtomicBool::new(true),
            counters: Counters::default(),
        }
    }

    /// The parent run the supervisor belongs to.
    pub fn run(&self) -> u64 {
        self.run
    }

    // ---------------------------------------------------------------- spawn

    /// Register a fresh subagent under the parent (issue #4682): a
    /// fresh empty inbox in the `spawned` state, and the lookup marked
    /// for its next refresh. A duplicate identity is a no-op outcome,
    /// never a second record.
    pub fn spawn(&self, child: SubagentId) -> SpawnEffect {
        let mut children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        if children.contains_key(&child) {
            return SpawnEffect::AlreadyActive { child };
        }
        children.insert(
            child,
            ChildRecord {
                state: SubagentState::Spawned,
                inbox: Vec::new(),
            },
        );
        drop(children);
        self.arm_dirty();
        SpawnEffect::Spawned { child }
    }

    // ------------------------------------------------- the update handler

    /// The update handler (issue #4682, handoff step 5): route one
    /// protocol frame. Deliveries land; state moves apply (a terminal
    /// move compacts); nothing here resolves an inbox and nothing here
    /// waits on the permit, so later frames keep processing while a
    /// gated action is in flight (pitfall 3). The only locks it takes
    /// are the children map's, in short, non-blocking critical
    /// sections.
    pub fn handle_update(&self, frame: SubagentFrame) -> Result<UpdateEffect, SubagentError> {
        match frame {
            SubagentFrame::Delivered { to, entry } => self.deliver(to, entry),
            SubagentFrame::StatusChanged { child, state } => {
                let (from, to, compacted) = self.set_state(child, state)?;
                Ok(UpdateEffect::StateChanged {
                    child,
                    from,
                    to,
                    compacted,
                })
            }
        }
    }

    /// Deliver one entry into the child's inbox (issue #4682): the
    /// only inbox write. Dedup by entry id across the whole supervisor
    /// (a re-delivered id is reported back, never appended twice), and
    /// marks the lookup for its next refresh - the dirty flag is the
    /// "resolves once per change" half of the dedup.
    pub fn deliver(
        &self,
        to: SubagentId,
        entry: InboxEntry,
    ) -> Result<UpdateEffect, SubagentError> {
        let id = entry.id.clone();
        let mut children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        if children
            .values()
            .any(|live| live.inbox.iter().any(|held| held.id == id))
        {
            self.counters.deduped_total.fetch_add(1, Ordering::SeqCst);
            return Ok(UpdateEffect::Deduped { to, entry: id });
        }
        let Some(record) = children.get_mut(&to) else {
            drop(children);
            self.counters.refused_total.fetch_add(1, Ordering::SeqCst);
            return Ok(UpdateEffect::RefusedDelivery { to, entry: id });
        };
        record.inbox.push(InboxEntry {
            claim: EntryClaim::Unclaimed,
            ..entry
        });
        drop(children);
        self.counters.delivered_total.fetch_add(1, Ordering::SeqCst);
        self.arm_dirty();
        Ok(UpdateEffect::Delivered { to, entry: id })
    }

    /// Move a child's lifecycle state (issue #4682): the move applies
    /// (the `subagent_state` span is the caller's to append); a
    /// terminal move compacts the child out of the active structures -
    /// the retention half of the supervisor.
    ///
    /// Returns `(from, to, compacted)`. An unknown child is refused.
    pub fn set_state(
        &self,
        child: SubagentId,
        state: SubagentState,
    ) -> Result<(Option<SubagentState>, SubagentState, bool), SubagentError> {
        {
            let mut children = self.children.lock().unwrap_or_else(|e| e.into_inner());
            let Some(record) = children.get_mut(&child) else {
                return Err(SubagentError::UnknownChild(child));
            };
            let from = record.state;
            record.state = state;
            if !state.is_terminal() {
                return Ok((Some(from), state, false));
            }
            // Compaction (issue #4682, retention): the terminal child's
            // inbox residual is counted out and the record leaves the
            // active structures; the shared lookup drops the child's
            // view with it.
            let inbox = std::mem::take(&mut record.inbox);
            children.remove(&child);
            drop(children);
            let claimed = inbox
                .iter()
                .filter(|entry| !matches!(entry.claim, EntryClaim::Unclaimed))
                .count();
            let unclaimed = inbox.len() - claimed;
            let archived = ArchivedInbox {
                child,
                state,
                claimed,
                unclaimed,
            };
            {
                let mut retained = self.archive.lock().unwrap_or_else(|e| e.into_inner());
                retained.push(archived);
                while retained.len() > SUBAGENT_MAX_ARCHIVE {
                    retained.remove(0);
                }
            }
            self.views
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&child);
            self.counters.archived_total.fetch_add(1, Ordering::SeqCst);
            self.counters
                .archived_unclaimed_total
                .fetch_add(unclaimed as u64, Ordering::SeqCst);
            self.arm_dirty();
            Ok((Some(from), state, true))
        }
    }

    // ------------------------------ the shared, deduplicated lookup

    /// The shared child-inbox lookup (issue #4682, handoff step 3):
    /// resolve the active children's inboxes - at most one scan in
    /// flight, simultaneous callers join it, and every one of them is
    /// served a clone of the same published view.
    ///
    /// The refresh happens OUTSIDE the permit: this is the call the
    /// finisher makes BEFORE touching its permit, and the opposite
    /// order is refused outright - a resolution attempted while the
    /// caller's own permit is held is an invariant error (pitfall one
    /// cannot be reached through this type uninstrumented).
    pub fn resolve(&self, child: SubagentId) -> Result<ResolvedView, SubagentError> {
        // Pitfall one's runtime assertion (issue #4682): the seat must
        // not be this finisher's. Any seat at scan time belongs to
        // another flow (concurrent, legitimately held) - the seat
        // rides the `ScanContext` for exactly that distinction.
        if self
            .permit
            .held()
            .is_some_and(|(holder, _)| holder == child)
        {
            return Err(SubagentError::Invariant(
                "inbox resolution while the caller's own permission permit is held".to_string(),
            ));
        }
        let mut resolving = self.resolving.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            // Fast path: the published view already covers every
            // change (nothing went dirty since the last scan) and this
            // child has a place in the published lookup - serve it.
            // The scan count stays flat. The generation rides the
            // published views themselves (the newest stored one), so
            // the serve can never read a views map and a resolution
            // state that disagree.
            if !self.dirty.load(Ordering::SeqCst) {
                let served = {
                    let views = self.views.lock().unwrap_or_else(|e| e.into_inner());
                    views.contains_key(&child).then(|| {
                        let generation = views.values().map(|view| view.generation).max();
                        let entries: Vec<ResolvedEntry> = views
                            .values()
                            .flat_map(|view| view.entries.iter().cloned())
                            .collect();
                        ResolvedView {
                            generation: generation.unwrap_or(resolving.published),
                            entries,
                        }
                    })
                };
                if let Some(view) = served {
                    self.counters
                        .views_served_total
                        .fetch_add(1, Ordering::SeqCst);
                    return Ok(view);
                }
            }
            // Join an in-flight scan (the dedup's second half - the
            // evidence of pitfall two): no joiner ever starts a second
            // scan; it wakes on the publish and re-evaluates.
            if resolving.in_flight.is_some() {
                resolving.waiting += 1;
                while resolving.in_flight.is_some() {
                    resolving = self
                        .resolution_woke
                        .wait(resolving)
                        .unwrap_or_else(|e| e.into_inner());
                }
                resolving.waiting -= 1;
                continue;
            }
            // The child resolved itself away (terminal) while it
            // waited: its lookup is gone by design.
            if !self
                .children
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&child)
            {
                return Err(SubagentError::UnknownChild(child));
            }
            // Nobody is scanning: this caller runs the one scan. The
            // hook runs with no supervisor lock held.
            resolving.in_flight = Some(resolving.published + 1);
            let generation = resolving.published + 1;
            let context = ScanContext {
                generation,
                permit: self.permit.held(),
            };
            drop(resolving);
            self.publish(generation, (self.hook)(context, self.snapshot()));
            resolving = self.resolving.lock().unwrap_or_else(|e| e.into_inner());
            // Fall through: the loop re-evaluates and serves the
            // published view.
        }
    }

    /// The fresh scan's input: every active child's unclaimed inbox
    /// entries, copied under the children lock, with the dirty flag
    /// cleared here (the copy IS the scan; a change landing after it
    /// re-arms the flag for the next resolution).
    fn snapshot(&self) -> Vec<ChildScan> {
        let children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        let scans: Vec<ChildScan> = children
            .iter()
            .map(|(child, record)| ChildScan {
                child: *child,
                entries: record
                    .inbox
                    .iter()
                    .filter(|entry| matches!(entry.claim, EntryClaim::Unclaimed))
                    .cloned()
                    .collect(),
            })
            .collect();
        drop(children);
        self.dirty.store(false, Ordering::SeqCst);
        self.counters.scans_total.fetch_add(1, Ordering::SeqCst);
        scans
    }

    /// Publish one scan's views as `generation` and wake every joiner
    /// (they are served from this one published view - the shared
    /// resolution's contract).
    fn publish(&self, generation: u64, scans: Vec<ChildScan>) {
        // F1 (issue #4682): a compaction can land while the scan's hook
        // runs - between the snapshot this scan took and this publish.
        // A child that compacted mid-scan left the active structures by
        // design; re-inserting its view here would leak it into the
        // active lookup forever (`set_state` of an already-compacted
        // child refuses before compaction, and no path prunes these),
        // so the pitfall-4 bound (`active_lookup_len` equals
        // `active_children`) breaks. Publish only scans whose child is
        // still alive at publish time; a joiner whose child compacted
        // mid-flight gets `UnknownChild` from the liveness re-check.
        {
            let children = self.children.lock().unwrap_or_else(|e| e.into_inner());
            let scans: Vec<&ChildScan> = scans
                .iter()
                .filter(|scan| children.contains_key(&scan.child))
                .collect();
            let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
            for scan in scans {
                let entries: Vec<ResolvedEntry> = scan
                    .entries
                    .iter()
                    .map(|entry| ResolvedEntry::of(entry, scan.child))
                    .collect();
                views.insert(
                    scan.child,
                    ResolvedView {
                        generation,
                        entries,
                    },
                );
            }
        }
        let mut resolving = self.resolving.lock().unwrap_or_else(|e| e.into_inner());
        resolving.published = generation;
        resolving.in_flight = None;
        drop(resolving);
        self.resolution_woke.notify_all();
    }

    // -------------------------------------------------------- the permit

    /// Acquire the permission permit for `child`'s one gated `action`
    /// (issue #4682): waits on the module's condvar while any other
    /// holder owns the seat, then holds it; the returned guard's drop
    /// is the release. The hold lasts exactly the gated action's
    /// duration.
    pub fn acquire_permit(
        &self,
        child: SubagentId,
        action: GatedAction,
    ) -> Result<PermitGuard, SubagentError> {
        if !self
            .children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&child)
        {
            return Err(SubagentError::UnknownChild(child));
        }
        self.permit.acquire(child, &action);
        self.counters
            .permit_holds_total
            .fetch_add(1, Ordering::SeqCst);
        Ok(PermitGuard {
            holder: child,
            seat: Arc::clone(&self.permit),
            _pin: std::marker::PhantomData,
        })
    }

    /// Try to acquire the permit without waiting (issue #4682): an
    /// error naming the holder when the seat is taken - never a wait,
    /// the non-blocking face the frame-adjacent paths read.
    pub fn try_acquire_permit(
        &self,
        child: SubagentId,
        action: GatedAction,
    ) -> Result<PermitGuard, SubagentError> {
        if !self
            .children
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&child)
        {
            return Err(SubagentError::UnknownChild(child));
        }
        self.permit.try_acquire(child, &action)?;
        self.counters
            .permit_holds_total
            .fetch_add(1, Ordering::SeqCst);
        Ok(PermitGuard {
            holder: child,
            seat: Arc::clone(&self.permit),
            _pin: std::marker::PhantomData,
        })
    }

    /// The permit seat's current holder and action name, `None` when
    /// free (pitfall one's observable).
    pub fn permit_seat(&self) -> Option<(SubagentId, String)> {
        self.permit.held()
    }

    // ------------------------------------------------------ the claims

    /// Claim the shared view's entries under the live permit (issue
    /// #4682, handoff step 4): for every entry of the resolved view
    /// this finisher still sees unclaimed in its owner's inbox, the
    /// claim is the atomic winner and the finisher acts on it; every
    /// other entry of the view was claimed (or archived) by someone
    /// else and is skipped - skipped, never lost, never re-processed.
    ///
    /// Requires the live permit guard of the SAME child - the
    /// structural half of "act on already-resolved data, not on a
    /// fresh scan": no claim path exists that does not hold the
    /// permit, and the resolved view was built before the permit was
    /// touched.
    pub fn process_resolved(
        &self,
        guard: &PermitGuard,
        child: SubagentId,
        view: &ResolvedView,
    ) -> Result<ProcessOutcome, SubagentError> {
        if !guard.is_live() || guard.holder() != child {
            return Err(SubagentError::PermitNotHeld);
        }
        let mut children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        let mut claimed: Vec<ResolvedEntry> = Vec::new();
        let mut skipped = 0usize;
        for entry in &view.entries {
            let Some(record) = children.get_mut(&entry.owner) else {
                skipped += 1;
                continue;
            };
            match record.inbox.iter_mut().find(|held| held.id == entry.id) {
                Some(held) => match held.claim {
                    EntryClaim::Unclaimed => {
                        held.claim = EntryClaim::Claimed { holder: child };
                        claimed.push(entry.clone());
                    }
                    EntryClaim::Claimed { .. } => skipped += 1,
                },
                None => skipped += 1,
            }
        }
        drop(children);
        self.counters
            .claims_won_total
            .fetch_add(claimed.len() as u64, Ordering::SeqCst);
        self.counters
            .claims_missed_total
            .fetch_add(skipped as u64, Ordering::SeqCst);
        Ok(ProcessOutcome { claimed, skipped })
    }

    // -------------------------------------------------- the finish flow

    /// The composed finishing flow (issue #4682): mark `finishing`,
    /// resolve the shared view OUTSIDE the permit, acquire the permit,
    /// claim the view's entries exactly once, apply each claim (the
    /// gated action's own work, under the permit's hold), release, and
    /// move the child to `terminal` - the compaction.
    ///
    /// `apply` runs per winning claim while the permit is held; it
    /// never touches the lookup.
    pub fn finish_flow(
        &self,
        child: SubagentId,
        gated: GatedAction,
        terminal: SubagentState,
        apply: impl Fn(&ResolvedEntry),
    ) -> Result<FinishOutcome, SubagentError> {
        if !terminal.is_terminal() {
            return Err(SubagentError::Invariant(
                "the finish flow ends at a terminal state".to_string(),
            ));
        }
        self.set_state(child, SubagentState::Finishing)?;
        // The shared resolution - strictly before the permit (pitfall
        // one): a `resolve` under this child's own permit is an
        // invariant error.
        let view = self.resolve(child)?;
        // The permit, held only for the gated action's duration.
        let guard = self.acquire_permit(child, gated)?;
        let outcome = self.process_resolved(&guard, child, &view)?;
        for entry in &outcome.claimed {
            apply(entry);
        }
        drop(guard);
        self.set_state(child, terminal)?;
        Ok(FinishOutcome {
            generation: view.generation,
            claimed: outcome.claimed,
        })
    }

    // ------------------------------------------------------- observability

    /// The supervisor's counters and structure sizes (issue #4682).
    /// The supervisor's counters and structure sizes (issue #4682).
    /// The locks are taken in the same order the module's other
    /// multi-lock path takes (`resolving` first, then the children,
    /// the views and the archive), so a live scan can never deadlock a
    /// stats read.
    pub fn stats(&self) -> SubagentStats {
        let resolving = self.resolving.lock().unwrap_or_else(|e| e.into_inner());
        let children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        let views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        let archive = self.archive.lock().unwrap_or_else(|e| e.into_inner());
        let counters = &self.counters;
        SubagentStats {
            active_children: children.len(),
            active_lookup_len: views.len(),
            archived_len: archive.len(),
            archived_total: counters.archived_total.load(Ordering::SeqCst),
            archived_unclaimed_total: counters.archived_unclaimed_total.load(Ordering::SeqCst),
            delivered_total: counters.delivered_total.load(Ordering::SeqCst),
            deduped_total: counters.deduped_total.load(Ordering::SeqCst),
            refused_total: counters.refused_total.load(Ordering::SeqCst),
            scans_total: counters.scans_total.load(Ordering::SeqCst),
            views_served_total: counters.views_served_total.load(Ordering::SeqCst),
            waiting_resolutions: resolving.waiting,
            claims_won_total: counters.claims_won_total.load(Ordering::SeqCst),
            claims_missed_total: counters.claims_missed_total.load(Ordering::SeqCst),
            permit_holds_total: counters.permit_holds_total.load(Ordering::SeqCst),
        }
    }

    /// The retained archive records (issue #4682): at most
    /// [`SUBAGENT_MAX_ARCHIVE`], oldest first; older ones dropped by
    /// the cap (their accounting stays in the totals).
    pub fn archived(&self) -> Vec<ArchivedInbox> {
        self.archive
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Mark the structures changed: the next resolution scans (the
    /// "once per change" arm).
    fn arm_dirty(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------- spans

/// Build a subagent-lifecycle span (issue #4682): the shared shape
/// every subagent record keeps - stage run, source `spiral`, the
/// parent run's number as the span's run, and the identity riding
/// `attrs.subagent`.
fn subagent_span(
    kind: &str,
    tag: String,
    id: SubagentId,
    item: &ItemRef,
    factory_version: &str,
    ts: &str,
) -> Span {
    let mut attrs = JsonMap::new();
    attrs.insert(ATTR_SUBAGENT.into(), json!(id.attr()));
    Span::new(
        span_id(SOURCE, &format!("{kind}:{tag}:{}", id.attr())),
        ts.to_string(),
        Some(item.clone()),
        Some(id.parent_run),
        Stage::Run,
        kind.to_string(),
        SOURCE.to_string(),
        factory_version.to_string(),
        attrs,
    )
}

/// Build a subagent spawn span (issue #4682).
pub fn subagent_spawned_span(
    id: SubagentId,
    item: &ItemRef,
    factory_version: &str,
    ts: &str,
) -> Span {
    subagent_span(
        KIND_SPAWNED,
        "spawn".to_string(),
        id,
        item,
        factory_version,
        ts,
    )
}

/// Build a subagent state-move span (issue #4682).
pub fn subagent_state_span(
    id: SubagentId,
    state: SubagentState,
    item: &ItemRef,
    factory_version: &str,
    ts: &str,
) -> Span {
    let mut span = subagent_span(
        KIND_STATE,
        state.as_name().to_string(),
        id,
        item,
        factory_version,
        ts,
    );
    span.attrs.insert(ATTR_STATE.into(), json!(state.as_name()));
    span
}

/// Build a subagent finish span (issue #4682) - `status` is the
/// terminal state name.
pub fn subagent_finished_span(
    id: SubagentId,
    status: SubagentState,
    item: &ItemRef,
    factory_version: &str,
    ts: &str,
) -> Span {
    let mut span = subagent_span(
        KIND_FINISHED,
        "finish".to_string(),
        id,
        item,
        factory_version,
        ts,
    );
    span.attrs
        .insert(ATTR_STATUS.into(), json!(status.as_name()));
    span
}

/// Build a winning-claim span (issue #4682) - one per entry, the
/// store's dedupe makes a doubled claim record unspellable.
pub fn inbox_entry_claimed_span(
    id: SubagentId,
    entry_id: &str,
    item: &ItemRef,
    factory_version: &str,
    ts: &str,
) -> Span {
    let mut span = subagent_span(
        KIND_CLAIMED,
        format!("claim:{entry_id}"),
        id,
        item,
        factory_version,
        ts,
    );
    span.attrs.insert(ATTR_ENTRY.into(), json!(entry_id));
    span
}

/// The subagent identity and state one lifecycle span carries (issue
/// #4682): the fold's reader. `None` for anything that is not a
/// `spiral`-sourced subagent lifecycle record - a foreign span can
/// never pose as one.
pub fn lifecycle_of_span(span: &Span) -> Option<(SubagentId, SubagentState)> {
    if span.source != SOURCE {
        return None;
    }
    let id = SubagentId::parse(&attr_text(span, ATTR_SUBAGENT)?)?;
    let state = match span.kind.as_str() {
        KIND_SPAWNED => SubagentState::Spawned,
        KIND_STATE => SubagentState::parse_name(&attr_text(span, ATTR_STATE)?)?,
        KIND_FINISHED => SubagentState::parse_name(&attr_text(span, ATTR_STATUS)?)?,
        _ => return None,
    };
    Some((id, state))
}

/// The entry id a winning-claim span names (issue #4682), when it is
/// one.
pub fn claimed_entry_of_span(span: &Span) -> Option<(SubagentId, String)> {
    if span.source != SOURCE || span.kind != KIND_CLAIMED {
        return None;
    }
    let id = SubagentId::parse(&attr_text(span, ATTR_SUBAGENT)?)?;
    Some((id, attr_text(span, ATTR_ENTRY)?.to_string()))
}

/// The first non-empty text attribute, or `None`.
fn attr_text(span: &Span, key: &str) -> Option<String> {
    match span.attrs.get(key) {
        Some(Json::String(text)) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

// ------------------------------------------------------------------ fold

/// The per-subagent view the work-item fold keeps (issue #4682): the
/// identity's `parent.child` spelling, the folded lifecycle state and
/// the newest record's timestamp - the trace store's subagent face,
/// folded exactly like the work-item states, alongside them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubagentView {
    /// The identity, `parent.child`.
    pub id: String,
    /// The parent run's number.
    pub parent: u64,
    /// The child's own run number.
    pub child: u64,
    /// The folded lifecycle state (the newest record wins).
    pub state: SubagentState,
    /// The newest record's timestamp; `None` for a fold with no
    /// readable stamp (never serialised).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ts: Option<String>,
}

/// Fold the subagent lifecycle records out of one item's spans (issue
/// #4682): a fresh empty fold, the shape `state::fold` seeds its
/// per-subagent bookkeeping with.
pub fn subagent_book() -> BTreeMap<SubagentId, SubagentView> {
    BTreeMap::new()
}

/// Apply one span to the fold's subagent bookkeeping (issue #4682):
/// lifecycle records update the named subagent's state and stamp;
/// records the fold does not know leave the bookkeeping unchanged.
pub fn fold_subagent_span(book: &mut BTreeMap<SubagentId, SubagentView>, span: &Span) {
    if let Some((id, state)) = lifecycle_of_span(span) {
        let view = book.entry(id).or_insert_with(|| SubagentView {
            id: id.attr(),
            parent: id.parent_run,
            child: id.child_run,
            state,
            last_ts: None,
        });
        view.state = state;
        view.last_ts = Some(span.ts.clone());
    }
}
