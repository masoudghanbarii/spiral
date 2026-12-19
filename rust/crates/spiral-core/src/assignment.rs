//! spiral-core::assignment — agent assignment and rotation (issue #107).
//!
//! The intake queues jobs; the runner used to run every one of them on a
//! single coding agent. This module is the rotation-aware assignment
//! layer between the two: an ordered, operator-maintained list of
//! eligible agents (each carrying the credential id of its connected
//! subscription), handed out round-robin as jobs are dequeued — the
//! dequeued run pins to the selected agent for its whole duration, so
//! cost attribution and credential ownership follow the member, not a
//! single shared login.
//!
//! The module is pure domain logic (ADR-0001 D2): state in, state out,
//! no I/O and no clock. The durable half — the `assignment/` store with
//! its mkdir row lock, schema stamp and atomic 0600 writes — lives in
//! `spiral_store::assignment_store`; the runner-side pin in
//! `spiral_exec::runner`. Nothing here files, timestamps or spawns.
//!
//! # The turn contract
//!
//! One rotation turn = one pointer advance past the selected agent.
//! Exactly one turn per real task, no matter how the work arrives:
//!
//! - **Round-robin.** [`RotationState::next_task_agent`] scans from the
//!   pointer for the first *eligible* member (still a member, still
//!   connected), selects it, and parks the pointer just past it. An
//!   eligible agent is handed out once per full sweep — a fleet shares
//!   workload evenly without a shared login's stalls.
//! - **Re-validation at dispatch.** The pointer scan never returns a
//!   member that has been removed or disconnected meanwhile: membership
//!   is re-checked on every dispatch, so a member removed while a job
//!   sits queued is never assigned a new run.
//! - **Deduplication.** A call names its delivery GUID. A delivery the
//!   rotation has already processed returns [`Ok(None)`]: the retry
//!   that the webhook dedupe's in-memory layer missed (a restarted
//!   intake forgets its seen-deliveries) cannot spend a second turn.
//!   The seen set is bounded ([`SEEN_CAPACITY`], oldest evicted) and
//!   persisted with the state.
//! - **Taskless runs share the next turn.** A run with no real task
//!   (warm-up, health check) reserves — never consumes — the agent the
//!   next real task would have had ([`RotationState::taskless_agent`]);
//!   the first real task then rides that same reservation
//!   ([`RotationState::next_task_agent`]), so taskless work costs zero
//!   turns and the sequence stays aligned with actual work.
//! - **The turn counter.** Every consumed turn advances
//!   [`RotationState.turn`] exactly once, and the
//!   [`Assignment`] hands back the turn number it rode (issue #210):
//!   the run's spans, the state fold, the queue snapshot and the
//!   assignment map can all say *which member ran, on which turn*, so
//!   the alternation is visible instead of guessed. Duplicates consume
//!   nothing and move the counter never; a taskless reservation names
//!   the turn it will become and the consuming task's number matches.
//!   Dispatches never advance the revision — the counter is the
//!   dispatch's own, the revision stays the mutations'.
//!
//! # Mutations
//!
//! [`add_member`], [`remove_member`] and [`reorder_members`] validate at
//! mutation time (non-empty result, connected subscription), refuse
//! empty selections with a descriptive error, never rewrite a
//! rotation from a stale snapshot (each carries the revision its
//! caller saw; the durable layer re-checks it against the fresh state),
//! and bump the revision exactly once on success.

use serde::{Deserialize, Serialize};

/// The seen-deliveries' bound (issue #107): retries arrive within
/// minutes, webhook redeliveries within hours; a 7-day intake retention
/// over GitHub traffic never approaches this many names, so the ring's
/// oldest eviction in practice never evicts a still-possible retry.
pub const SEEN_CAPACITY: usize = 4096;

/// The rotation's schema, stamped by the durable layer (the pure state
/// itself carries no version — the store's envelope decides whether a
/// file this build may read).
pub const SCHEMA: u64 = 1;

// ------------------------------------------------------------ members

/// One agent of the rotation list: the identifier the run records, the
/// credential that pins the run's ownership, and whether the agent's
/// subscription connection is currently intact (issue #107).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMember {
    /// The agent's identifier (the fleet member's name, unique in the
    /// list) — what the run carries and what mutation verbs name.
    pub agent_id: String,
    /// The credential identifier that owns the run: the lease the run
    /// requests rides this credential, and every cost row of the run
    /// attributes to it.
    pub credential: String,
    /// Whether the member's connected subscription is intact. Only
    /// connected members are eligible; a member that disconnects is
    /// skipped at dispatch time, never assigned a run.
    pub subscription_connected: bool,
}

impl AgentMember {
    /// A connected member (the shape every operator add carries).
    pub fn connected(agent_id: &str, credential: &str) -> Self {
        Self {
            agent_id: agent_id.to_string(),
            credential: credential.to_string(),
            subscription_connected: true,
        }
    }
}

/// The run-to-agent pin a dispatch hands back (issue #107): the agent
/// the run is assigned to, the credential the run's lease and cost
/// rows ride, and the rotation turn the pin rode (issue #210) — the
/// record surfaces as `agent`/`turn` wherever the trail names the run.
/// A clone — the pure state keeps only the pointer's move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    /// The selected agent's identifier.
    pub agent_id: String,
    /// The selected agent's credential identifier.
    pub credential: String,
    /// The rotation turn the pin rode (issue #210): one past every
    /// earlier real task's turn, exactly — the number the run's
    /// attribution surfaces.
    pub turn: u64,
}

/// The taskless run's reservation (issue #107): the agent the next real
/// task would have had, kept aside while the taskless run borrows the
/// turn. The first real task consumes it — same agent, one pointer
/// advance — so the warm-up never costs a turn of its own. A reservation
/// dies with its agent (removed or disconnected meanwhile): the
/// consuming task falls back to the plain round-robin scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservedTurn {
    /// The reserved agent's identifier.
    pub agent_id: String,
}

// -------------------------------------------------------------- state

/// The rotation state (issue #107): the ordered member list, the
/// round-robin pointer, the revision the mutations' snapshots are cut
/// against, the pending taskless reservation, and the seen-deliveries
/// ring the duplicate guard reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotationState {
    /// The members in round-robin order (never empty in a working
    /// rotation — the mutations refuse the list ever emptying out).
    pub members: Vec<AgentMember>,
    /// The point the next dispatch scan starts from: the index of the
    /// member the next turn (absent a reservation) selects modulo the
    /// list's length.
    pub pointer: usize,
    /// The revision the mutations' optimistic concurrency rides: bumped
    /// exactly once per accepted mutation, never by dispatches.
    pub revision: u64,
    /// The pending taskless reservation, if any (issue #107: the first
    /// real task consumes it — same agent, one pointer advance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved: Option<ReservedTurn>,
    /// The turn counter (issue #210): how many real tasks have taken a
    /// rotation turn so far. It advances exactly once per
    /// [`RotationState::next_task_agent`] selection (the taskless
    /// reservation shares the first task's turn and never advances
    /// it) — the number every [`Assignment`] hands back. Serde
    /// default: a pre-#210 document loads with the counter at zero and
    /// the next turn is numbered `1`, exactly as if the history before
    /// it had been counted.
    #[serde(default)]
    pub turn: u64,
    /// The processed delivery GUIDs, oldest first, bounded at
    /// [`SEEN_CAPACITY`]: the persistent duplicate guard (the intake's
    /// in-memory one forgets on restart).
    #[serde(default)]
    pub seen: Vec<String>,
}

/// Why the assignment layer refused (issue #107). Every variant is a
/// documented refusal: nothing here silently succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignmentError {
    /// An empty selection was submitted — an empty reorder, or a
    /// mutation that would leave the rotation without members. The
    /// state is untouched.
    EmptySelection,
    /// A member was named that the list does not carry (or an order
    /// missed a member, or named one twice — the doc text says which).
    UnknownMember(String),
    /// The agent was added without a connected subscription.
    NotConnected(String),
    /// A member with an empty id or empty credential was submitted.
    InvalidMember(String),
    /// The member is already in the list.
    DuplicateMember(String),
    /// The mutation named a revision other than the state's: the
    /// caller's snapshot is stale, and applying it could discard
    /// another operator's change. No rewrite ever wins over a newer
    /// revision.
    StaleRevision {
        /// The revision the caller's snapshot was cut against.
        expected: u64,
        /// The state's current revision.
        actual: u64,
    },
    /// The rotation carries no eligible member (empty list, or none
    /// connected): nothing can be assigned, nothing was recorded.
    EmptyRotation,
    /// A delivery GUID was required and missing: without it the
    /// duplicate guard cannot run, so nothing is selected and nothing
    /// is recorded.
    InvalidEvent,
}

impl std::fmt::Display for AssignmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AssignmentError::EmptySelection => {
                write!(
                    f,
                    "empty rotation selection refused: the member list must not be empty"
                )
            }
            AssignmentError::UnknownMember(agent) => {
                write!(f, "unknown member `{agent}`: not in the rotation list")
            }
            AssignmentError::NotConnected(agent) => {
                write!(
                    f,
                    "member `{agent}` refused: the subscription is not connected \
                     — only connected members may join the rotation"
                )
            }
            AssignmentError::InvalidMember(agent) => {
                write!(
                    f,
                    "member `{agent}` refused: the agent id and credential must be non-empty"
                )
            }
            AssignmentError::DuplicateMember(agent) => {
                write!(f, "member `{agent}` is already in the rotation list")
            }
            AssignmentError::StaleRevision { expected, actual } => {
                write!(
                    f,
                    "stale rotation snapshot refused: the mutation names revision {expected} \
                     but the state is at revision {actual} — reread and resubmit"
                )
            }
            AssignmentError::EmptyRotation => {
                write!(
                    f,
                    "no eligible agent: the rotation list is empty or no member is connected"
                )
            }
            AssignmentError::InvalidEvent => {
                write!(
                    f,
                    "empty delivery id: the duplicate guard needs the delivery GUID"
                )
            }
        }
    }
}

impl RotationState {
    /// An empty rotation: no members, no turns taken, revision 0. The
    /// default state of an uninitialized store — the runner treats it
    /// as "no rotation configured" and dispatches unpinned.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Whether the rotation is configured (has members). An unconfigured
    /// rotation is the no-op posture: dispatches stay unpinned rather
    /// than failing.
    pub fn is_configured(&self) -> bool {
        !self.members.is_empty()
    }

    /// The members in round-robin order.
    pub fn members(&self) -> &[AgentMember] {
        &self.members
    }

    /// The revision the mutations' snapshots are cut against.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    // ------------------------------------------------ mutations

    /// Add a member to the end of the rotation (issue #107). Validates
    /// at mutation time: non-empty id and credential, a connected
    /// subscription, no duplicate — then checks the snapshot's revision
    /// and bumps it. An unconnected member is refused outright: the
    /// layer maintains *eligible* agents, not a wish list.
    pub fn add_member(
        &mut self,
        member: AgentMember,
        expected_revision: u64,
    ) -> Result<(), AssignmentError> {
        if member.agent_id.is_empty() || member.credential.is_empty() {
            return Err(AssignmentError::InvalidMember(member.agent_id));
        }
        if !member.subscription_connected {
            return Err(AssignmentError::NotConnected(member.agent_id));
        }
        if self.members.iter().any(|m| m.agent_id == member.agent_id) {
            return Err(AssignmentError::DuplicateMember(member.agent_id));
        }
        self.check_revision(expected_revision)?;
        self.members.push(member);
        self.revision += 1;
        Ok(())
    }

    /// Remove a member (issue #107). The resulting list must not be
    /// empty — a rotation that has no members selects no runs — so the
    /// last member is removed only ever by clearing the whole rotation
    /// (the operator rewrites the list, not an emptying remove). A
    /// pending reservation of the removed agent dies with it: the next
    /// real task falls back to the plain scan. The pointer folds to
    /// stay inside the shorter list.
    pub fn remove_member(
        &mut self,
        agent_id: &str,
        expected_revision: u64,
    ) -> Result<(), AssignmentError> {
        let index = self
            .members
            .iter()
            .position(|m| m.agent_id == agent_id)
            .ok_or_else(|| AssignmentError::UnknownMember(agent_id.to_string()))?;
        if self.members.len() == 1 {
            return Err(AssignmentError::EmptySelection);
        }
        self.check_revision(expected_revision)?;
        self.members.remove(index);
        if self
            .reserved
            .as_ref()
            .is_some_and(|r| r.agent_id == agent_id)
        {
            self.reserved = None;
        }
        self.pointer = if self.pointer >= self.members.len() {
            0
        } else {
            self.pointer
        };
        self.revision += 1;
        Ok(())
    }

    /// Reorder the members (issue #107): the submitted order names
    /// every current member exactly once — an empty order, an order that
    /// misses a member, names an outsider or repeats one is refused with
    /// the list untouched. A reorder restarts the sweep at the new
    /// order's head (deterministic: operators see the pointer's move)
    /// and bumps the revision.
    pub fn reorder_members(
        &mut self,
        order: &[String],
        expected_revision: u64,
    ) -> Result<(), AssignmentError> {
        if order.is_empty() {
            return Err(AssignmentError::EmptySelection);
        }
        if order.len() != self.members.len() {
            return Err(AssignmentError::UnknownMember(format!(
                "the order names {} member(s), the rotation carries {}",
                order.len(),
                self.members.len()
            )));
        }
        for name in order {
            if !self.members.iter().any(|m| &m.agent_id == name) {
                return Err(AssignmentError::UnknownMember(name.clone()));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for name in order {
            if !seen.insert(name.clone()) {
                return Err(AssignmentError::UnknownMember(format!(
                    "`{name}` is named twice — the order must name every member exactly once"
                )));
            }
        }
        self.check_revision(expected_revision)?;
        let by_id: std::collections::BTreeMap<&str, &AgentMember> = self
            .members
            .iter()
            .map(|m| (m.agent_id.as_str(), m))
            .collect();
        self.members = order
            .iter()
            .filter_map(|name| by_id.get(name.as_str()).map(|m| (*m).clone()))
            .collect();
        self.pointer = 0;
        self.revision += 1;
        Ok(())
    }

    fn check_revision(&self, expected_revision: u64) -> Result<(), AssignmentError> {
        if self.revision != expected_revision {
            return Err(AssignmentError::StaleRevision {
                expected: expected_revision,
                actual: self.revision,
            });
        }
        Ok(())
    }

    // ------------------------------------------------ dispatches

    /// The next real task's agent (issue #107). The duplicate guard
    /// runs first: a delivery already processed returns `Ok(None)` and
    /// nothing moves — a redelivered event never spends a second turn.
    /// Otherwise the first eligible member from the pointer is selected
    /// (a pending taskless reservation takes that one turn: the real
    /// task shares it with the warm-up), the pointer parks just past
    /// the selection, the turn counter advances once (issue #210), and
    /// the delivery is recorded. Dispatches never bump the revision —
    /// only operator mutations do — but the pointer and the turn still
    /// persist: the durable layer rewrites the state every advance, so
    /// a restart picks the sweep up where it stopped.
    pub fn next_task_agent(
        &mut self,
        delivery: &str,
    ) -> Result<Option<Assignment>, AssignmentError> {
        if delivery.is_empty() {
            return Err(AssignmentError::InvalidEvent);
        }
        if self.seen.iter().any(|id| id == delivery) {
            // The duplicate guard (issue #107): the delivery was
            // processed once already — skip entirely, no second turn,
            // no second number. The counter stays exactly where it
            // was.
            return Ok(None);
        }
        // The reserved turn (taskless share, issue #107): the first
        // real task after a warm-up rides the warm-up's reservation —
        // the consume below advances the turn once, so the taskless
        // pair's turn number is exactly the one the reservation named.
        if let Some(assignment) = self.consume_reservation() {
            self.record_seen(delivery);
            return Ok(Some(assignment));
        }
        let Some((index, agent)) = self.select_from_pointer() else {
            // Nothing eligible: refuse whole — nothing selected, no
            // turn numbered, and the delivery is NOT recorded, so a
            // retry after a member reconnects assigns normally.
            return Err(AssignmentError::EmptyRotation);
        };
        let agent_id = agent.agent_id.clone();
        let credential = agent.credential.clone();
        self.turn += 1;
        let assignment = Assignment {
            agent_id,
            credential,
            turn: self.turn,
        };
        self.park_pointer_past(index);
        self.record_seen(delivery);
        Ok(Some(assignment))
    }

    /// The taskless run's agent (issue #107): warm-up and health-check
    /// runs claim no turn — they reserve the agent the next real task
    /// would have had. The first taskless run creates the reservation;
    /// later taskless runs share it. A duplicate delivery again returns
    /// `Ok(None)`, and an unassignable state again refuses without
    /// recording.
    pub fn taskless_agent(
        &mut self,
        delivery: &str,
    ) -> Result<Option<Assignment>, AssignmentError> {
        if delivery.is_empty() {
            return Err(AssignmentError::InvalidEvent);
        }
        if self.seen.iter().any(|id| id == delivery) {
            return Ok(None);
        }
        // Join an existing reservation — the warm-up shares the reserved
        // turn the first taskless run created (the real task still gets
        // exactly one turn for the pair).
        if let Some(reserved) = &self.reserved {
            if self.is_eligible(&reserved.agent_id) {
                let member = self
                    .members
                    .iter()
                    .find(|m| m.agent_id == reserved.agent_id)
                    .cloned()
                    .expect("reservation names an eligible member");
                self.record_seen(delivery);
                return Ok(Some(Assignment {
                    agent_id: member.agent_id,
                    credential: member.credential,
                    // The reserved turn's number (issue #210): the one
                    // the first real task will confirm — shared, never
                    // spent twice by the pair's taskless lead-in.
                    turn: self.turn + 1,
                }));
            }
            // The reserved agent left (removed or disconnected): the
            // reservation dies and this taskless run re-reserves below.
            self.reserved = None;
        }
        // Reserve — never consume — the next real task's turn: the scan
        // runs, the pointer stays exactly where it was and the turn
        // counter stays unadvanced (the number below is the one the
        // consuming task will find).
        let Some((_index, agent)) = self.select_from_pointer() else {
            return Err(AssignmentError::EmptyRotation);
        };
        let assignment = Assignment {
            agent_id: agent.agent_id.clone(),
            credential: agent.credential.clone(),
            turn: self.turn + 1,
        };
        self.reserved = Some(ReservedTurn {
            agent_id: agent.agent_id.clone(),
        });
        self.record_seen(delivery);
        Ok(Some(assignment))
    }

    // ------------------------------------------------ internals

    /// The first eligible member at-or-after the pointer, wrapping
    /// once, with its absolute index. `None` when no member is
    /// connected (or the list is empty).
    fn select_from_pointer(&self) -> Option<(usize, &AgentMember)> {
        let len = self.members.len();
        if len == 0 {
            return None;
        }
        (0..len)
            .map(|offset| (self.pointer + offset) % len)
            .find_map(|index| {
                let member = &self.members[index];
                member.subscription_connected.then_some((index, member))
            })
    }

    /// The pointer parked just past the selected member (issue #107:
    /// one turn per real task — the next sweep starts at the member
    /// after the one just handed out).
    fn park_pointer_past(&mut self, index: usize) {
        self.pointer = (index + 1) % self.members.len();
    }

    /// The pending reservation, if its agent is still eligible:
    /// consumed here (cleared, pointer advanced past it once, the turn
    /// counted exactly once) so the warm-up and the first real task
    /// together cost exactly one turn. A dead reservation (removed or
    /// disconnected agent) falls back to the plain scan —
    /// re-validation, never a hand-off to a member that no longer
    /// exists.
    fn consume_reservation(&mut self) -> Option<Assignment> {
        let reserved = self
            .reserved
            .take()
            .filter(|r| self.is_eligible(&r.agent_id))?;
        let index = self
            .members
            .iter()
            .position(|m| m.agent_id == reserved.agent_id)
            .expect("the reservation's agent is an eligible member");
        self.park_pointer_past(index);
        self.turn += 1;
        let member = &self.members[index];
        Some(Assignment {
            agent_id: member.agent_id.clone(),
            credential: member.credential.clone(),
            turn: self.turn,
        })
    }

    /// Whether the agent is still a member with a connected
    /// subscription: the dispatch-time re-validation the issue asks
    /// for — removal and disconnection are re-checked every selection.
    fn is_eligible(&self, agent_id: &str) -> bool {
        self.members
            .iter()
            .any(|m| m.agent_id == agent_id && m.subscription_connected)
    }

    /// Record the delivery in the bounded ring, evicting the oldest at
    /// the capacity (issue #107's persistent duplicate guard).
    fn record_seen(&mut self, delivery: &str) {
        if self.seen.len() >= SEEN_CAPACITY {
            self.seen.remove(0);
        }
        self.seen.push(delivery.to_string());
    }
}
