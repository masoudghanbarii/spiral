//! spiral_core::decide — the pure decision half of the reactor loop
//! (ADR-0001 D5, issue #26, V2). `spiral run` ingests and folds; here the
//! folded [`ItemView`]s become the [`Action`]s the executor performs, and
//! each acting capability's [`Mode`] is resolved from its evidence
//! (ADR-0001 D10: shadow before on, promoted by evidence).
//!
//! [`decide`] is the fold-to-actions step it describes:
//!
//! ```text
//! next_actions = decide(state, factory, now)   spiral-core (this module)
//! effects      = execute(next_actions)         spiral-exec
//! ```
//!
//! [`effective_mode`] is the D10 promotion rule as a pure function; it
//! reads the evidence spans (`action_shadow` / `contradiction`) of one
//! capability and returns the mode the executor acts under. A
//! `contradiction` span demotes a promoted capability back to shadow.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::factory::{Factory, Mode};
use crate::span::{ItemRef, Span};
use crate::state::{ItemState, ItemView};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::fmt;

/// The commit-status context spiral sets while a pull request is being
/// verified (ADR-0001 D6.4). The builder-side CI holds a merge while this
/// status is pending; the verifier's verdict completes it (V3).
pub const VERIFY_CONTEXT: &str = "spiral/verify";

/// The description of the pending status (issue #26): set when a pull
/// request opens, completed by the verifier's verdict later.
pub const VERIFY_DESCRIPTION: &str = "waiting for verification";

/// The span kind of a performed action (mode On, effect succeeded).
pub const ACTION_DONE: &str = "action_done";
/// The span kind of a shadowed action decision (mode Shadow, no effect).
pub const ACTION_SHADOW: &str = "action_shadow";
/// The span kind of an action the effect failed for (mode On).
pub const ACTION_FAILED: &str = "action_failed";
/// The span kind appended once when a key has failed three times; the key
/// is not tried again.
pub const ACTION_ABANDONED: &str = "action_abandoned";
/// The span kind whose presence after shadow decisions demotes them
/// (ADR-0001 D10).
pub const CONTRADICTION: &str = "contradiction";

/// Whether `kind` settles an action key: a key with one of these spans is
/// never decided or executed again. Used by the run pass to build the key
/// set [`decide`] skips and by the executor's own guard.
pub fn is_settled_kind(kind: &str) -> bool {
    matches!(kind, ACTION_DONE | ACTION_SHADOW | ACTION_ABANDONED)
}

/// One acting capability (ADR-0001 D10), serialised in lowercase. The
/// capability names the `factory.toml` `[modes]` field its base mode
/// comes from, and the `attrs.capability` value the evidence spans carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Capability {
    /// The verification loop: set, complete and report commit statuses.
    Verify,
    /// The release loop (ADR-0001 D7): later phase.
    Release,
    /// The rollback loop: later phase.
    Rollback,
    /// The improvement loop (ADR-0001 D15): later phase.
    Improve,
}

impl Capability {
    /// The lowercase name: the `factory.toml` mode key and the
    /// `attrs.capability` value the action spans carry.
    pub fn name(&self) -> &'static str {
        match self {
            Capability::Verify => "verify",
            Capability::Release => "release",
            Capability::Rollback => "rollback",
            Capability::Improve => "improve",
        }
    }
}

/// The state of a commit status — gh's vocabulary, serialised in
/// lowercase: `pending`, `success`, `failure`, `error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StatusState {
    /// The check exists and is running.
    Pending,
    /// The check passed.
    Success,
    /// The check failed.
    Failure,
    /// The check could not run correctly (gh's neutral `error`).
    Error,
}

impl StatusState {
    /// The lowercase gh vocabulary form the keys and spans carry.
    pub fn name(&self) -> &'static str {
        match self {
            StatusState::Pending => "pending",
            StatusState::Success => "success",
            StatusState::Failure => "failure",
            StatusState::Error => "error",
        }
    }
}

impl fmt::Display for StatusState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One effect the executor can perform (ADR-0001 D5, issue #26). V2 has
/// one variant; the release, rollback and improvement capabilities of the
/// later phases add theirs here, each with its own key shape.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Set one commit status of `repo` on `sha` (ADR-0001 D6.4). This is
    /// the only effect of V2; the verifier's verdict (V3) completes it.
    SetStatus {
        /// The work item the status is about.
        item: ItemRef,
        /// The repository, `owner/name`.
        repo: String,
        /// The commit the status attaches to.
        sha: String,
        /// The status context (`spiral/verify`).
        context: String,
        /// The state to set.
        state: StatusState,
        /// The short line shown next to the check on GitHub.
        description: String,
    },
}

impl Action {
    /// The capability this action exercises (ADR-0001 D10): a
    /// [`Action::SetStatus`] is part of the verify loop.
    pub fn capability(&self) -> Capability {
        match self {
            Action::SetStatus { .. } => Capability::Verify,
        }
    }

    /// The idempotency key (ADR-0001 D5): everything about the effect
    /// except who asked for it, so a restart never repeats it and the
    /// evidence spans of a key belong to exactly one effect. The
    /// `SetStatus` key is `status:<repo>:<sha>:<context>:<state>`.
    pub fn key(&self) -> String {
        match self {
            Action::SetStatus {
                repo,
                sha,
                context,
                state,
                ..
            } => format!("status:{repo}:{sha}:{context}:{}", state.name()),
        }
    }
}

/// The base [`Mode`] of `capability` in `factory`'s `[modes]` table
/// (ADR-0001 D10) — the input [`effective_mode`] reconciles with the
/// capability's evidence.
pub fn base_mode(factory: &Factory, capability: Capability) -> Mode {
    match capability {
        Capability::Verify => factory.modes.verify,
        Capability::Release => factory.modes.release,
        Capability::Rollback => factory.modes.rollback,
        Capability::Improve => factory.modes.improve,
    }
}

/// Reconcile the factory's base mode with the capability's evidence
/// (ADR-0001 D10):
///
/// - `Off` and `On` are returned unchanged — the owner decided, and no
///   evidence promotes or demotes that.
/// - `Shadow` looks at the spans of kind [`ACTION_SHADOW`] or
///   [`CONTRADICTION`] whose `attrs.capability` matches, in `ts` order,
///   and counts the [`ACTION_SHADOW`] spans after the last
///   [`CONTRADICTION`] (all of them when none contradicted). `On` when
///   that count is at least `promote_after`, `Shadow` otherwise; `after =
///   0` promotes immediately.
///
/// Unparsable timestamps sort first and otherwise ties break on the span
/// id, the store reader's order; the count does not depend on which equal
/// timestamps came first because both kinds feed it the same way.
pub fn effective_mode(
    base: Mode,
    capability: Capability,
    spans: &[Span],
    promote_after: u64,
) -> Mode {
    match base {
        Mode::Off | Mode::On => return base,
        Mode::Shadow => {}
    }

    let mut evidence: Vec<&Span> = spans
        .iter()
        .filter(|span| {
            (span.kind == ACTION_SHADOW || span.kind == CONTRADICTION)
                && span.attrs.get("capability").and_then(Value::as_str) == Some(capability.name())
        })
        .collect();
    evidence.sort_by(|a, b| a.ts_key().cmp(&b.ts_key()).then_with(|| a.id.cmp(&b.id)));

    // Spans after the last contradiction: `Some(pos)` excludes spans up
    // to and including it — the contradiction resets the count to zero
    // there (ADR-0001 D10).
    let shadows = match evidence.iter().rposition(|s| s.kind == CONTRADICTION) {
        Some(pos) => evidence[pos + 1..]
            .iter()
            .filter(|s| s.kind == ACTION_SHADOW)
            .count(),
        None => evidence.iter().filter(|s| s.kind == ACTION_SHADOW).count(),
    };

    if shadows as u64 >= promote_after {
        Mode::On
    } else {
        Mode::Shadow
    }
}

/// The folded work items become the actions of this pass (ADR-0001 D5,
/// issue #26): every item in [`ItemState::Verifying`] with a head SHA
/// emits a pending [`Action::SetStatus`] in [`VERIFY_CONTEXT`] — the
/// "verification is running" marker the verifier's verdict will complete —
/// unless its key already settled (`done_keys`: keys with an
/// `action_done`, `action_shadow` or `action_abandoned` span). Items in
/// any other state suggest nothing.
///
/// The `factory` argument is the decision signature (ADR-0001 D5:
/// `decide(state, factory, now)`); the release, rollback and improvement
/// decisions of the later phases read it here. The pending verify status
/// itself is factory-independent today.
pub fn decide(
    views: &[(ItemRef, ItemView)],
    done_keys: &HashSet<String>,
    _factory: &Factory,
) -> Vec<Action> {
    let mut actions = Vec::new();
    for (item, view) in views {
        if view.state != Some(ItemState::Verifying) {
            continue;
        }
        let Some(sha) = view.head_sha.as_deref().filter(|sha| !sha.is_empty()) else {
            continue;
        };
        let action = Action::SetStatus {
            item: item.clone(),
            repo: format!("{}/{}", item.owner, item.repo),
            sha: sha.to_string(),
            context: VERIFY_CONTEXT.to_string(),
            state: StatusState::Pending,
            description: VERIFY_DESCRIPTION.to_string(),
        };
        if done_keys.contains(&action.key()) {
            continue;
        }
        actions.push(action);
    }
    actions
}
