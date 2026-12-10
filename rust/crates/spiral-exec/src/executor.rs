//! spiral-exec::executor — the acting half of the reactor loop (ADR-0001
//! D5's effects line, issue #26, V2). [`decide`](spiral_core::decide)
//! proposes [`Action`]s; [`execute`] performs one under the capability's
//! mode and writes the attempt to the trace store, so the next pass —
//! after a restart, too — never repeats it:
//!
//!   - mode Off decides nothing: no effect, no span.
//!   - mode Shadow is the D10 rehearsal: the decision is recorded as an
//!     `action_shadow` span, and no effect is performed.
//!   - mode On performs the effect; it lands as `action_done`, or as
//!     `action_failed` (with `attrs.error`) when it did not. A key that
//!     failed three times gets one `action_abandoned` span and is not
//!     tried again.
//!
//! Idempotency (ADR-0001 D5) lives on the action key: any span of kind
//! [`ACTION_DONE`](spiral_core::decide::ACTION_DONE),
//! [`ACTION_SHADOW`](spiral_core::decide::ACTION_SHADOW) or
//! [`ACTION_ABANDONED`](spiral_core::decide::ACTION_ABANDONED) whose
//! `attrs` carry the key) closes it, and the executor re-checks that
//! against the store whatever the caller decided.
//!
//! Every action span is stage `verify`, source `spiral`, carries the
//! factory version, belongs to the action's work item, and has `attrs` of
//! `key`, `capability` and the action's own fields. Its `id` is
//! `span_id("spiral", "<kind>:<key>:<attempt>")`.
//!
//! `spiral-core` stays free of I/O; the store and the GitHub writes are
//! this crate's job (ADR-0001 D2).

use crate::github::GitHub;
use serde_json::{json, Map, Value};
use spiral_core::decide::{
    is_settled_kind, Action, ACTION_ABANDONED, ACTION_DONE, ACTION_FAILED, ACTION_SHADOW,
};
use spiral_core::factory::Mode;
use spiral_core::span::{span_id, Span, Stage};
use spiral_store::trace::TraceStore;

/// How many `action_failed` spans a key may collect before the executor
/// abandons it (ADR-0001 D8's retry budget, one per action key for now;
/// issue #26).
pub const RETRY_LIMIT: u64 = 3;

/// What one [`execute`] call did. `Skipped` covers the quiet outcomes the
/// caller does not distinguish in the pass report: mode Off, and a key
/// that was already settled or abandoned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing happened: mode Off, or the key is already settled.
    Skipped,
    /// Mode Shadow: the decision is recorded, no effect was performed.
    Shadow,
    /// Mode On: the effect succeeded and `action_done` is written.
    Done,
    /// Mode On: the effect failed; `action_failed` (and, on the third
    /// failure, `action_abandoned`) is written.
    Failed,
}

/// Perform one action under `mode`, or record it, and return the outcome
/// (ADR-0001 D5, issue #26). The store holds the key's history: a settled
/// key (`action_done`, `action_shadow` or `action_abandoned` on it) is
/// never executed or shadowed again, a key with [`RETRY_LIMIT`] failures
/// is abandoned once and put away. `now`, passed in as the house rule
/// goes (ADR-0001 D2), is the span timestamp; `factory_version` stamps
/// the span.
///
/// A span that cannot be appended is logged on stderr and the pass
/// carries on — the outcome reads as if it had been written; the next
/// pass re-checks the (unwritten) key. Such an I/O failure is a store
/// problem, not an action result, and one pass losing a span is the kind
/// of miss the idempotency design assumes.
pub fn execute(
    action: &Action,
    mode: Mode,
    store: &TraceStore,
    gh: &dyn GitHub,
    now: &str,
    factory_version: &str,
) -> Outcome {
    let state = key_state(store, action);
    match mode {
        // Off acts on nothing at all (ADR-0001 D10): no effect, no span.
        Mode::Off => Outcome::Skipped,

        // Shadow records the rehearsal decision and performs no effect
        // (ADR-0001 D10). The span is the promotion evidence of D10.
        Mode::Shadow => {
            if state.settled {
                return Outcome::Skipped;
            }
            append(
                store,
                action_span(
                    ACTION_SHADOW,
                    state.attempts() + 1,
                    action,
                    now,
                    factory_version,
                ),
            );
            Outcome::Shadow
        }

        Mode::On => {
            if state.settled || state.failures >= RETRY_LIMIT {
                return Outcome::Skipped;
            }
            let attempt = state.attempts() + 1;
            match perform(action, gh) {
                Ok(()) => {
                    append(
                        store,
                        action_span(ACTION_DONE, attempt, action, now, factory_version),
                    );
                    Outcome::Done
                }
                Err(e) => {
                    // The attempt number is the count before this
                    // failure, plus one; the third failure abandons the
                    // key, and the marker counts the attempt it closes.
                    let failures = state.failures + 1;
                    append(
                        store,
                        action_span_with_error(
                            ACTION_FAILED,
                            attempt,
                            action,
                            &e,
                            now,
                            factory_version,
                        ),
                    );
                    if failures >= RETRY_LIMIT {
                        append(
                            store,
                            action_span(ACTION_ABANDONED, failures, action, now, factory_version),
                        );
                    }
                    Outcome::Failed
                }
            }
        }
    }
}

/// Perform the effect of one action through the `GitHub` writes (issue
/// #26: `set_status` is V2's only effect).
fn perform(action: &Action, gh: &dyn GitHub) -> Result<(), crate::github::GhError> {
    match action {
        Action::SetStatus {
            repo,
            sha,
            context,
            state,
            description,
            ..
        } => gh.set_status(repo, sha, context, state.name(), description),
    }
}

/// The store's word about one action key: which failures it has collected
/// and whether a settled kind already closed it.
struct KeyState {
    /// Count of `action_failed` spans on the key.
    failures: u64,
    /// True when `action_done`, `action_shadow` or `action_abandoned`
    /// already sits on the key.
    settled: bool,
}

impl KeyState {
    /// Failed attempts so far; a new span's id counts them plus one.
    fn attempts(&self) -> u64 {
        self.failures
    }
}

/// Read the key's history back from the action's own item trace — action
/// spans belong to their action's work item, which is where the idempotency
/// check (ADR-0001 D5) and the failure count live.
fn key_state(store: &TraceStore, action: &Action) -> KeyState {
    let mut state = KeyState {
        failures: 0,
        settled: false,
    };
    let Some(item) = action_item(action) else {
        return state;
    };
    let key = action.key();
    for span in store.read_item(&item).spans {
        if span.attrs.get("key").and_then(Value::as_str) != Some(key.as_str()) {
            continue;
        }
        if is_settled_kind(&span.kind) {
            state.settled = true;
        } else if span.kind == ACTION_FAILED {
            state.failures += 1;
        }
    }
    state
}

/// The action's work item, `Some` for every V2 action.
fn action_item(action: &Action) -> Option<spiral_core::span::ItemRef> {
    match action {
        Action::SetStatus { item, .. } => Some(item.clone()),
    }
}

/// One action span: stage `verify`, source `spiral`, the factory version,
/// the action's work item, and `attrs` of `key`, `capability` and the
/// action's fields (issue #26).
fn action_span(
    kind: &str,
    attempt: u64,
    action: &Action,
    now: &str,
    factory_version: &str,
) -> Span {
    let key = action.key();
    let mut attrs = Map::new();
    attrs.insert("key".into(), json!(key));
    attrs.insert("capability".into(), json!(action.capability().name()));
    match action {
        Action::SetStatus {
            item,
            repo,
            sha,
            context,
            state,
            description,
        } => {
            attrs.insert("item".into(), json!(item));
            attrs.insert("repo".into(), json!(repo));
            attrs.insert("sha".into(), json!(sha));
            attrs.insert("context".into(), json!(context));
            attrs.insert("state".into(), json!(state.name()));
            attrs.insert("description".into(), json!(description));
        }
    }
    Span::new(
        span_id("spiral", &format!("{kind}:{key}:{attempt}")),
        now.to_string(),
        action_item(action),
        None,
        Stage::Verify,
        kind,
        "spiral",
        factory_version,
        attrs,
    )
}

/// An `action_failed` span carries `attrs.error` — the effect's typed
/// error, read back as its `Display` form (issue #26).
fn action_span_with_error(
    kind: &str,
    attempt: u64,
    action: &Action,
    error: &crate::github::GhError,
    now: &str,
    factory_version: &str,
) -> Span {
    let mut span = action_span(kind, attempt, action, now, factory_version);
    span.attrs.insert("error".into(), json!(error.to_string()));
    span
}

/// Append one span, or log the store error and carry on (see
/// [`execute`]): one pass losing a span is the miss idempotency assumes.
fn append(store: &TraceStore, span: Span) {
    if let Err(e) = store.append(&span) {
        eprintln!("spiral executor: could not append {} span: {e}", span.kind);
    }
}
