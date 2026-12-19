//! spiral_core::user_state — the client side of the persistent
//! user-state store (issue #297): every decision the app makes about
//! backend-authoritative preferences, made here and pure (ADR-0001 D2).
//!
//! The backend store is the canonical source of truth; the app's
//! `settings.json` is the offline cache. The protocol has exactly three
//! moments, each one function of this module — no change-tracking is
//! scattered across components (the store's read-all / write-one
//! surface is the only interface):
//!
//! - **fetch** ([`fetch_outcome`]) — on startup the app asks the
//!   backend for the full user-state map. Backend values win; the
//!   locally-queued offline writes replay on top through
//!   compare-and-swap; local choices the backend has never seen upload.
//! - **write-through** ([`write_through`]) — the fold that changed the
//!   settings ships the diff as upserts; each one carries the caller's
//!   compare-and-swap token (the backend moment it last saw) when
//!   known, so a concurrent writer's newer value is detected, never
//!   silently overwritten.
//! - **reconcile** ([`saved_outcome`]) — the backend's answer per
//!   upsert: acknowledge the moment, resolve a conflict by
//!   last-write-wins (the newer side wins; a newer backend value folds
//!   back into the settings, a newer local value ships an unconditional
//!   override), or park the write in the offline queue for the tick's
//!   replay ([`replay_upserts`]) when the backend did not answer.
//!
//! Timestamps are unix milliseconds throughout: JSON-safe integers the
//! store stamps, the compare-and-swap tokens compare, and the app's
//! equality-holding message types carry.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::app::Settings;

/// The namespace the desktop app's preferences live under (issue #297).
pub const APP_NAMESPACE: &str = "app";

/// How often the fold retries the offline queue (unix seconds gate on
/// `Msg::Tick`): a bounded cadence, not a busy loop.
pub const REPLAY_INTERVAL_SECONDS: u64 = 30;

/// The offline queue's cap (issue #297): oldest entries leave first.
/// A bounded queue keeps a long disconnection from growing a settings
/// file without end.
pub const QUEUE_CAP: usize = 64;

/// One pending write of the offline cache's queue (issue #297): the
/// app's settings file persists it across restarts until the backend
/// takes it. `value` is the compact JSON text of the preference (it
/// keeps the settings document's `Eq` shape — the exact bytes are
/// replayed, never a re-derivation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct QueuedWrite {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: String,
    /// The write's own moment (unix milliseconds) — the stamp the
    /// last-write-wins reconciliation compares.
    #[serde(default)]
    pub ts: u64,
}

/// One upsert the client asks the backend for (issue #297): the value
/// travels as JSON text (`{"namespace": …, "key": …, "value": <json>,
/// "cas": <ts>}` at the store), and `cas` is the optional
/// compare-and-swap token — the backend moment the caller last saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Upsert {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: String,
    /// The write's own moment (unix milliseconds).
    #[serde(default)]
    pub ts: u64,
    /// The caller's compare-and-swap token, when it knows the backend
    /// moment; `None` creates or overwrites outright.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cas: Option<u64>,
}

/// One entry of the backend's answer to the read-all (issue #297):
/// `value` as compact JSON text (the merge diffs text, never objects).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RemoteEntry {
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub ts: u64,
}

/// One upsert's outcome as the worker parsed it from the store's
/// answer (issue #297): `Written` (with the new backend moment),
/// `Conflict` (the stored moment and value, for the reconciliation),
/// `Busy` (a held row lock — retryable), or `Refused` (the store said
/// no; the reason is the message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpsertAnswer {
    Written { ts: u64 },
    Conflict { ts: u64, value: String },
    Busy,
    Refused(String),
}

/// One reconciled write (issue #297): the upsert the client sent and
/// the store's answer for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutcome {
    pub write: Upsert,
    pub answer: UpsertAnswer,
}

/// The app's sync bookkeeping (issue #297), held on
/// [`crate::app::AppState`]: the backend moment each key last rested at
/// (the compare-and-swap basis), the last replay attempt, and the
/// conflicts seen (the diagnostics line the issue asks for). `fetched`
/// is true once a read-all answer landed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserStateSync {
    pub last_synced: BTreeMap<String, u64>,
    pub last_attempt: u64,
    pub conflicts: u32,
    pub fetched: bool,
}

/// The settings as the sync's wire view: (key, compact JSON text) per
/// synced field, canonical order — the onboarding and preference flags
/// (issue #297), the notifications opt-in (issue #298) plus
/// `model_efforts` (issue #105; the runner
/// cross-checks the same file, so one map, one spelling). The
/// machine-local git identity rides no namespace: it is the machine's
/// config, not a user preference. Text, not `Value`s: the merge diffs
/// and stores exact bytes.
#[must_use]
pub fn settings_entries(settings: &Settings) -> Vec<(String, String)> {
    let values: [(&'static str, Value); 9] = [
        (
            "onboarding_done",
            serde_json::to_value(settings.onboarding_done).unwrap_or(Value::Null),
        ),
        (
            "shell",
            serde_json::to_value(settings.shell.as_str()).unwrap_or(Value::Null),
        ),
        (
            "shell_custom",
            serde_json::to_value(settings.shell_custom).unwrap_or(Value::Null),
        ),
        (
            "cursor",
            serde_json::to_value(settings.cursor).unwrap_or(Value::Null),
        ),
        (
            "import_profiles",
            serde_json::to_value(settings.import_profiles).unwrap_or(Value::Null),
        ),
        (
            "project",
            serde_json::to_value(settings.project.clone()).unwrap_or(Value::Null),
        ),
        (
            "shell_integration",
            serde_json::to_value(settings.shell_integration).unwrap_or(Value::Null),
        ),
        (
            "model_efforts",
            serde_json::to_value(settings.model_efforts.clone()).unwrap_or(Value::Null),
        ),
        (
            "notifications_enabled",
            serde_json::to_value(settings.notifications_enabled).unwrap_or(Value::Null),
        ),
    ];
    let mut out = Vec::with_capacity(values.len());
    for (key, value) in values {
        let text = serde_json::to_string(&value).unwrap_or_else(|_| "null".to_string());
        out.push((key.to_string(), text));
    }
    out
}

/// What folding one backend entry into the settings did (issue #297).
#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteApply {
    /// The key is the sync's and the value folded in.
    Applied,
    /// The key exists remotely but is not the sync's vocabulary: leave
    /// it (and the settings) exactly as they are.
    Unknown,
    /// The key is the sync's but the value does not type-check: the
    /// settings keep their local value and the backend learns the
    /// local one again (the repair upload).
    Mismatch,
}

/// Fold one remote value text into the settings (issue #297). Only the
/// sync's keys are touched; anything else answers
/// [`RemoteApply::Unknown`] and nothing changes.
fn apply_remote(settings: &mut Settings, key: &str, value_text: &str) -> RemoteApply {
    let value: serde_json::Value = match serde_json::from_str(value_text) {
        Ok(value) => value,
        Err(_) => return RemoteApply::Mismatch,
    };
    match key {
        "onboarding_done" => match serde_json::from_value::<bool>(value) {
            Ok(v) => {
                settings.onboarding_done = v;
                RemoteApply::Applied
            }
            Err(_) => RemoteApply::Mismatch,
        },
        "shell" => match serde_json::from_value::<String>(value) {
            Ok(v) => {
                settings.shell = v;
                RemoteApply::Applied
            }
            Err(_) => RemoteApply::Mismatch,
        },
        "shell_custom" => match serde_json::from_value::<bool>(value) {
            Ok(v) => {
                settings.shell_custom = v;
                RemoteApply::Applied
            }
            Err(_) => RemoteApply::Mismatch,
        },
        "cursor" => match serde_json::from_value(value) {
            Ok(v) => {
                settings.cursor = v;
                RemoteApply::Applied
            }
            Err(_) => RemoteApply::Mismatch,
        },
        "import_profiles" => match serde_json::from_value::<bool>(value) {
            Ok(v) => {
                settings.import_profiles = v;
                RemoteApply::Applied
            }
            Err(_) => RemoteApply::Mismatch,
        },
        "project" => match serde_json::from_value::<Option<std::path::PathBuf>>(value) {
            Ok(v) => {
                settings.project = v;
                RemoteApply::Applied
            }
            Err(_) => RemoteApply::Mismatch,
        },
        "shell_integration" => match serde_json::from_value::<bool>(value) {
            Ok(v) => {
                settings.shell_integration = v;
                RemoteApply::Applied
            }
            Err(_) => RemoteApply::Mismatch,
        },
        "notifications_enabled" => match serde_json::from_value::<bool>(value) {
            Ok(v) => {
                settings.notifications_enabled = v;
                RemoteApply::Applied
            }
            Err(_) => RemoteApply::Mismatch,
        },
        _ => RemoteApply::Unknown,
    }
}

/// What one read-all answers (issue #297): the merged settings (backend
/// wins, with the moments recorded), the upserts to send now, and what
/// remains of the offline queue.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FetchOutcome {
    pub settings: Settings,
    pub upserts: Vec<Upsert>,
    pub queue: Vec<QueuedWrite>,
    pub last_synced: BTreeMap<String, u64>,
    pub conflicts: u32,
    /// Synced keys whose backend value did not type-check: the local
    /// value uploads to repair the store. Empty is the everyday case.
    pub repairs: BTreeSet<String>,
}

/// Fold one read-all of the user-state map into the app state (issue
/// #297). The order is the protocol's:
///
/// 1. Backend values win — every map entry under [`APP_NAMESPACE`]
///    whose key is the sync's folds into the settings, and the fold
///    records the backend moment it rested at.
/// 2. Offline writes replay on top (they are the client's own later
///    intent): each queued write ships again with a compare-and-swap
///    token of the just-read backend moment. A queue entry whose key
///    already holds a *newer* backend value loses by timestamp and
///    leaves the queue (the conflict is counted).
/// 3. Local choices the backend has never seen (and repairs after a
///    type mismatch) upload — the differences from the defaults only,
///    so a fresh device seeds the store with choices, not with noise.
#[must_use]
pub fn fetch_outcome(
    settings: &Settings,
    queue: &[QueuedWrite],
    remote: &[RemoteEntry],
    now: u64,
) -> FetchOutcome {
    // The backend's app-namespace view: key -> (value text, moment).
    let backend: BTreeMap<String, (String, u64)> = remote
        .iter()
        .filter(|entry| entry.namespace == APP_NAMESPACE)
        .map(|entry| (entry.key.clone(), (entry.value.clone(), entry.ts)))
        .collect();
    let defaults = default_entries();
    let synced = settings_entries(settings);
    let mut merged = settings.clone();
    let mut outcome = FetchOutcome::default();
    for (key, (value_text, ts)) in &backend {
        match apply_remote(&mut merged, key, value_text) {
            RemoteApply::Applied | RemoteApply::Unknown => {
                outcome.last_synced.insert(key.clone(), *ts);
            }
            RemoteApply::Mismatch => {
                outcome.repairs.insert(key.clone());
            }
        }
    }
    outcome.settings = merged;
    // The offline queue replays, newest stamp first, each with the
    // just-read moment as its token (0 when the backend has never
    // seen the key). The queue itself keeps its stored order — the
    // replay's order is the ask's order only.
    for write in queue.iter().rev() {
        let outcome_queue = match backend.get(&write.key) {
            Some((_, ts)) if *ts > write.ts => {
                // The backend moved past this write: by timestamp it
                // loses, the queue drops it, the conflict is counted.
                outcome.conflicts += 1;
                None
            }
            Some((_, ts)) => Some(Upsert {
                key: write.key.clone(),
                value: write.value.clone(),
                ts: write.ts,
                cas: Some(*ts),
            }),
            None => Some(Upsert {
                key: write.key.clone(),
                value: write.value.clone(),
                ts: write.ts,
                cas: Some(0),
            }),
        };
        if let Some(replay) = outcome_queue {
            outcome.queue.insert(0, write.clone());
            outcome.upserts.push(replay);
        }
    }
    // The local-only uploads: synced keys the backend has never seen,
    // or ones whose stored value the app could not type-check —
    // shipped only when the operator actually chose something.
    for (key, text) in synced {
        if backend.contains_key(&key) && !outcome.repairs.contains(&key) {
            continue;
        }
        if !backend.contains_key(&key) && defaults.get(&key) == Some(&text) {
            continue;
        }
        outcome.upserts.push(Upsert {
            key,
            value: text,
            ts: now,
            cas: None,
        });
    }
    outcome
}

/// The write-through diff (issue #297): the keys whose value the fold
/// just changed, each as an upsert stamped now and carrying the
/// caller's compare-and-swap token when it knows the backend moment.
#[must_use]
pub fn write_through(
    before: &Settings,
    after: &Settings,
    last_synced: &BTreeMap<String, u64>,
    now: u64,
) -> Vec<Upsert> {
    let before_text: BTreeMap<String, String> = settings_entries(before).into_iter().collect();
    let after_text: BTreeMap<String, String> = settings_entries(after).into_iter().collect();
    let mut upserts = Vec::new();
    for (key, text) in &after_text {
        if before_text.get(key) == Some(text) {
            continue;
        }
        upserts.push(Upsert {
            key: key.clone(),
            value: text.clone(),
            ts: now,
            cas: last_synced.get(key).copied(),
        });
    }
    upserts
}

/// The replay ask (issue #297): the offline queue as upserts for the
/// tick's bounded retry, each with the compare-and-swap token of the
/// backend moment the fold last saw (`Some(0)` for a backend that has
/// never answered for the key).
#[must_use]
pub fn replay_upserts(queue: &[QueuedWrite], last_synced: &BTreeMap<String, u64>) -> Vec<Upsert> {
    queue
        .iter()
        .map(|write| Upsert {
            key: write.key.clone(),
            value: write.value.clone(),
            ts: write.ts,
            cas: Some(last_synced.get(&write.key).copied().unwrap_or(0)),
        })
        .collect()
}

/// What reconciling the store's answers does (issue #297), decided
/// once, here: the merged settings (a backend value that won a conflict
/// folds back in), the acknowledged moments, the surviving queue, the
/// unconditional overrides a conflict-loss asks for, and whether the
/// settings file must be re-persisted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SavedOutcome {
    pub settings: Settings,
    pub last_synced: BTreeMap<String, u64>,
    pub queue: Vec<QueuedWrite>,
    /// Unconditional writes a won conflict asks for (the client's own
    /// value, stamped later than the backend's).
    pub overrides: Vec<Upsert>,
    pub conflicts: u32,
    pub queue_changed: bool,
}

/// Park one write in the offline queue (issue #297): the key's earlier
/// entries leave (the newer stamp supersedes them) and the queue keeps
/// its order, the cap dropping the oldest beyond [`QUEUE_CAP`].
fn enqueue(queue: &mut Vec<QueuedWrite>, write: QueuedWrite) -> bool {
    let before: Vec<QueuedWrite> = queue.clone();
    queue.retain(|queued| !(queued.key == write.key && queued.ts <= write.ts));
    queue.push(write);
    while queue.len() > QUEUE_CAP {
        queue.remove(0);
    }
    before != *queue
}

/// Reconcile the store's per-write answers (issue #297). `queue` and
/// `last_synced` are the fold's current view; each answer updates one
/// key:
///
/// - a `Written` acknowledges the new backend moment and drops the
///   queue's writes it superseded;
/// - a `Conflict` is the last-write-wins decision (issue #297): the
///   newer side wins — a newer backend value folds back (and counts
///   the conflict), a newer local value ships as one unconditional
///   override (a plain write carries no token, so the store takes it
///   and no loop can form);
/// - every other answer (a refusal, a held lock, a store the client
///   could not reach at all) parks the write in the offline queue for
///   the tick's replay.
#[must_use]
pub fn saved_outcome(
    settings: &Settings,
    queue: &[QueuedWrite],
    last_synced: &BTreeMap<String, u64>,
    outcomes: &[WriteOutcome],
) -> SavedOutcome {
    let mut outcome = SavedOutcome {
        settings: settings.clone(),
        last_synced: last_synced.clone(),
        queue: queue.to_vec(),
        ..SavedOutcome::default()
    };
    for WriteOutcome { write, answer } in outcomes {
        match answer {
            UpsertAnswer::Written { ts } => {
                // The newest acknowledged moment wins the record (a
                // batch may carry two answers for one key).
                let newer = outcome
                    .last_synced
                    .get(&write.key)
                    .is_none_or(|recorded| ts >= recorded);
                if newer {
                    outcome.last_synced.insert(write.key.clone(), *ts);
                }
                let queued_len = outcome.queue.len();
                outcome
                    .queue
                    .retain(|queued| !(queued.key == write.key && queued.ts <= *ts));
                outcome.queue_changed |= outcome.queue.len() != queued_len;
            }
            UpsertAnswer::Conflict { ts, value } => {
                outcome.conflicts += 1;
                if write.ts > *ts {
                    outcome.overrides.push(Upsert {
                        key: write.key.clone(),
                        value: write.value.clone(),
                        ts: write.ts,
                        cas: None,
                    });
                } else {
                    outcome.last_synced.insert(write.key.clone(), *ts);
                    // The backend's value won: it folds back into the
                    // settings (a synced key only — an unknown key
                    // leaves the settings as they are).
                    match apply_remote(&mut outcome.settings, &write.key, value) {
                        RemoteApply::Applied | RemoteApply::Unknown => {}
                        RemoteApply::Mismatch => {}
                    }
                    let queued_len = outcome.queue.len();
                    outcome
                        .queue
                        .retain(|queued| !(queued.key == write.key && queued.ts <= *ts));
                    outcome.queue_changed |= outcome.queue.len() != queued_len;
                }
            }
            UpsertAnswer::Busy | UpsertAnswer::Refused(_) => {
                let queued = outcome
                    .queue
                    .iter()
                    .any(|queued| queued.key == write.key && queued.ts >= write.ts);
                if !queued {
                    outcome.queue_changed |= enqueue(
                        &mut outcome.queue,
                        QueuedWrite {
                            key: write.key.clone(),
                            value: write.value.clone(),
                            ts: write.ts,
                        },
                    );
                }
            }
        }
    }
    outcome
}

/// The [Settings] defaults as the sync's wire view, by key.
fn default_entries() -> BTreeMap<String, String> {
    settings_entries(&Settings::default()).into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{AppState, Effect, Msg};
    use serde_json::json;

    /// One backend entry under the app namespace.
    fn entry(key: &str, value: serde_json::Value, ts: u64) -> RemoteEntry {
        RemoteEntry {
            namespace: APP_NAMESPACE.into(),
            key: key.into(),
            value: value.to_string(),
            ts,
        }
    }

    /// One queued write (the value as text).
    fn queued(key: &str, value: serde_json::Value, ts: u64) -> QueuedWrite {
        QueuedWrite {
            key: key.into(),
            value: value.to_string(),
            ts,
        }
    }

    /// The outcome's upsert for one key, as (value, cas, ts).
    fn upsert_of<'a>(upserts: &'a [Upsert], key: &str) -> &'a Upsert {
        upserts
            .iter()
            .find(|upsert| upsert.key == key)
            .unwrap_or_else(|| panic!("no upsert for {key}: {upserts:?}"))
    }

    /// The write-through's inputs share their base.
    fn base_settings() -> Settings {
        Settings {
            onboarding_done: true,
            shell: "/bin/bash".into(),
            project: Some("~/spiral".into()),
            ..Settings::default()
        }
    }

    /// The merge: backend values win, the moments they rested at are
    /// recorded, nothing uploads for a map that already agrees.
    #[test]
    fn a_fetched_map_wins_and_records_the_moments() {
        let settings = base_settings();
        let outcome = fetch_outcome(
            &settings,
            &[],
            &[
                entry("onboarding_done", json!(true), 1),
                entry("shell", json!("/bin/fish"), 5),
                entry("project", json!("~/work"), 9),
            ],
            1_000,
        );
        assert_eq!(outcome.settings.shell, "/bin/fish");
        assert_eq!(
            outcome
                .settings
                .project
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            Some("~/work".into())
        );
        assert_eq!(
            outcome.last_synced,
            BTreeMap::from([
                ("onboarding_done".into(), 1),
                ("shell".into(), 5),
                ("project".into(), 9),
            ])
        );
        assert!(outcome.upserts.is_empty(), "{:?}", outcome.upserts);
        assert!(outcome.queue.is_empty());
        assert_eq!(outcome.conflicts, 0);
        assert!(outcome.repairs.is_empty());
    }

    /// A remote key outside the sync's vocabulary changes nothing —
    /// its moment is recorded, the settings keep their values.
    #[test]
    fn an_unknown_remote_key_leaves_the_settings_alone() {
        // The defaults upload nothing of the synced vocabulary, so the
        // unknown keys are the only entries at all.
        let settings = Settings::default();
        let outcome = fetch_outcome(
            &settings,
            &[],
            &[
                entry("identity", json!(["a", "b"]), 7),
                entry("dashboard/panel", json!("wide"), 8),
            ],
            1_000,
        );
        assert_eq!(outcome.settings, settings);
        assert!(outcome.upserts.is_empty());
        assert!(outcome.repairs.is_empty());
        assert_eq!(
            outcome.last_synced,
            BTreeMap::from([("identity".into(), 7), ("dashboard/panel".into(), 8),]),
            "the moments are recorded; the values are not folded"
        );
    }

    /// A backend value that does not type-check leaves the local value
    /// standing and uploads it (the repair), with no token — an
    /// unconditional write settles the store.
    #[test]
    fn a_type_mismatch_is_repaired_by_upload() {
        let settings = base_settings();
        let outcome = fetch_outcome(
            &settings,
            &[],
            &[
                entry("cursor", json!(12345), 3),
                entry("shell", json!(5), 4),
            ],
            1_000,
        );
        assert_eq!(
            outcome.repairs,
            BTreeSet::from(["cursor".into(), "shell".into()])
        );
        // The settings survive whole.
        assert_eq!(outcome.settings, settings);
        assert!(
            !outcome.last_synced.contains_key("cursor")
                && !outcome.last_synced.contains_key("shell"),
            "a repair does not record a moment it never folded: {:?}",
            outcome.last_synced
        );
        let cursor = upsert_of(&outcome.upserts, "cursor");
        assert_eq!(cursor.value, "\"Block\"", "the local value re-uploads");
        assert_eq!(cursor.cas, None, "the repair is unconditional");
        let shell = upsert_of(&outcome.upserts, "shell");
        assert_eq!(shell.value, "\"/bin/bash\"");
    }

    /// The offline queue replays on top of the fetch (they are the
    /// client's own later intent), each with the just-read moment as
    /// its compare-and-swap token.
    #[test]
    fn queued_writes_replay_on_top_with_the_moment_token() {
        let settings = base_settings();
        let queue = vec![
            queued("shell", json!("/bin/zsh"), 50),
            queued("cursor", json!("Bar"), 60),
        ];
        let outcome = fetch_outcome(
            &settings,
            &queue,
            &[entry("shell", json!("/bin/fish"), 40)],
            1_000,
        );
        // The merge folded first (backend wins), then the replays ride.
        let shell = upsert_of(&outcome.upserts, "shell");
        assert_eq!(shell.value, "\"/bin/zsh\"");
        assert_eq!(shell.cas, Some(40), "the just-read moment is the token");
        assert_eq!(shell.ts, 50);
        // A key the backend has never seen replays with the `0` token
        // — the one belief that matches "absent".
        let cursor = upsert_of(&outcome.upserts, "cursor");
        assert_eq!(cursor.value, "\"Bar\"");
        assert_eq!(cursor.cas, Some(0));
        // Both writes stay parked until the store answers, the queue's
        // own order kept (the replay's newest-first ask never
        // rearranges the file).
        assert_eq!(outcome.queue, queue);
    }

    /// A backend that moved past a queued write wins by timestamp:
    /// the queue entry leaves, the conflict is counted, nothing ships.
    #[test]
    fn a_backend_move_past_a_queued_write_drops_the_queue_entry() {
        let settings = base_settings();
        let queue = vec![queued("shell", json!("/bin/zsh"), 50)];
        let outcome = fetch_outcome(
            &settings,
            &queue,
            &[entry("shell", json!("/bin/fish"), 60)],
            1_000,
        );
        assert_eq!(outcome.conflicts, 1);
        assert!(outcome.queue.is_empty());
        assert!(
            !outcome.upserts.iter().any(|upsert| upsert.key == "shell"),
            "{:?}",
            outcome.upserts
        );
    }

    /// The local-only uploads: choices different from the defaults
    /// ship to a store that has never seen them; defaults never upload.
    #[test]
    fn a_first_run_uploads_only_the_non_default_choices() {
        let settings = base_settings();
        let outcome = fetch_outcome(&settings, &[], &[], 1_000);
        let keys: Vec<&str> = outcome
            .upserts
            .iter()
            .map(|upsert| upsert.key.as_str())
            .collect();
        assert_eq!(
            keys,
            vec!["onboarding_done", "shell", "project"],
            "exactly the operator's choices, in the wire view's order: {:?}",
            outcome.upserts
        );
        for upsert in &outcome.upserts {
            assert_eq!(upsert.cas, None, "a first-contact write is unconditional");
            assert_eq!(upsert.ts, 1_000);
        }
        // And a store that already holds them ships nothing.
        let settled = fetch_outcome(
            &settings,
            &[],
            &[
                entry("onboarding_done", json!(true), 1),
                entry("project", json!("~/spiral"), 2),
                entry("shell", json!("/bin/bash"), 3),
            ],
            1_000,
        );
        assert!(settled.upserts.is_empty(), "{:?}", settled.upserts);
    }

    /// The write-through diffs exactly the keys the fold changed, each
    /// carrying the compare-and-swap token of the moment it last saw.
    #[test]
    fn write_through_diffs_the_changed_keys_with_tokens() {
        let before = base_settings();
        let mut after = before.clone();
        after.shell = "/bin/zsh".into();
        after.import_profiles = true;
        let mut last_synced = BTreeMap::new();
        last_synced.insert("shell".to_string(), 20);
        let upserts = write_through(&before, &after, &last_synced, 90);
        assert_eq!(upserts.len(), 2, "{upserts:?}");
        let shell = &upserts[0];
        assert_eq!(shell.key, "import_profiles");
        assert_eq!(shell.value, "true");
        assert_eq!(shell.ts, 90);
        assert_eq!(shell.cas, None, "a key the backend never answered");
        let effort = &upserts[1];
        assert_eq!(effort.key, "shell");
        assert_eq!(effort.value, "\"/bin/zsh\"");
        assert_eq!(effort.ts, 90);
        assert_eq!(effort.cas, Some(20), "the moment last seen is the token");

        // An unchanged fold ships nothing.
        let same = write_through(&before, &before.clone(), &last_synced, 90);
        assert!(same.is_empty());
    }

    /// A `Written` answer acknowledges the backend's moment and drops
    /// the queue's writes it superseded.
    #[test]
    fn a_written_answer_acknowledges_and_drops_superseded_queue() {
        let queue = vec![queued("shell", json!("/bin/zsh"), 50)];
        let outcome = saved_outcome(
            &base_settings(),
            &queue,
            &BTreeMap::from([("shell".into(), 40)]),
            &[WriteOutcome {
                write: Upsert {
                    key: "shell".into(),
                    value: "\"/bin/zsh\"".into(),
                    ts: 50,
                    cas: None,
                },
                answer: UpsertAnswer::Written { ts: 99 },
            }],
        );
        assert!(outcome.queue.is_empty());
        assert!(outcome.queue_changed);
        assert_eq!(outcome.last_synced, BTreeMap::from([("shell".into(), 99)]));
        assert!(outcome.overrides.is_empty());
        assert_eq!(outcome.conflicts, 0);
        assert_eq!(outcome.settings, base_settings(), "nothing folded");
    }

    /// A conflict resolves last-write-wins (issue #297): the backend's
    /// newer value folds back into the settings, the client's newer
    /// value ships as one unconditional override.
    #[test]
    fn a_conflict_resolves_last_write_wins() {
        let base = base_settings();
        // The backend's newer value: it wins and folds back.
        let lost = saved_outcome(
            &base,
            &[],
            &BTreeMap::from([("shell".into(), 40)]),
            &[WriteOutcome {
                write: Upsert {
                    key: "shell".into(),
                    value: "\"/bin/zsh\"".into(),
                    ts: 50,
                    cas: Some(40),
                },
                answer: UpsertAnswer::Conflict {
                    ts: 70,
                    value: "\"/bin/fish\"".into(),
                },
            }],
        );
        assert_eq!(lost.conflicts, 1);
        assert_eq!(
            lost.settings.shell, "/bin/fish",
            "the backend value folds back"
        );
        assert!(lost.overrides.is_empty());
        assert_eq!(lost.last_synced, BTreeMap::from([("shell".into(), 70)]));

        // The client's newer value: it ships again with no token.
        let won = saved_outcome(
            &base,
            &[],
            &BTreeMap::from([("shell".into(), 40)]),
            &[WriteOutcome {
                write: Upsert {
                    key: "shell".into(),
                    value: "\"/bin/zsh\"".into(),
                    ts: 50,
                    cas: Some(40),
                },
                answer: UpsertAnswer::Conflict {
                    ts: 40,
                    value: "\"/bin/fish\"".into(),
                },
            }],
        );
        assert_eq!(won.conflicts, 1);
        assert_eq!(
            won.overrides,
            vec![Upsert {
                key: "shell".into(),
                value: "\"/bin/zsh\"".into(),
                ts: 50,
                cas: None,
            }],
            "the override carries no token — the store takes it"
        );
        assert_eq!(won.settings, base, "nothing folded back");
    }

    /// A write the backend did not answer (a held lock, a refusal, a
    /// serve that was not up) parks in the queue, newest-first per key.
    #[test]
    fn unanswered_writes_park_for_the_replay() {
        let base = base_settings();
        let outcome = saved_outcome(
            &base,
            &[],
            &BTreeMap::new(),
            &[WriteOutcome {
                write: Upsert {
                    key: "shell".into(),
                    value: "\"/bin/zsh\"".into(),
                    ts: 50,
                    cas: None,
                },
                answer: UpsertAnswer::Busy,
            }],
        );
        assert_eq!(outcome.queue, vec![queued("shell", json!("/bin/zsh"), 50)]);
        assert!(outcome.queue_changed);
        assert!(outcome.overrides.is_empty(), "{:?}", outcome.overrides);

        // A newer miss replaces the parked one; an older one does not.
        let newer = saved_outcome(
            &base,
            &outcome.queue.clone(),
            &BTreeMap::new(),
            &[WriteOutcome {
                write: Upsert {
                    key: "shell".into(),
                    value: "\"/bin/fish\"".into(),
                    ts: 70,
                    cas: None,
                },
                answer: UpsertAnswer::Refused("bad_value".into()),
            }],
        );
        assert_eq!(newer.queue, vec![queued("shell", json!("/bin/fish"), 70)]);
        let older = saved_outcome(
            &base,
            &newer.queue.clone(),
            &BTreeMap::new(),
            &[WriteOutcome {
                write: Upsert {
                    key: "shell".into(),
                    value: "\"/bin/bash\"".into(),
                    ts: 40,
                    cas: None,
                },
                answer: UpsertAnswer::Busy,
            }],
        );
        assert_eq!(older.queue, newer.queue);
        assert!(!older.queue_changed, "the old write does not override");
    }

    /// The queue keeps its cap (issue #297): the oldest entries leave
    /// first, a long disconnection never grows the settings file.
    #[test]
    fn the_queue_keeps_its_cap() {
        let base = base_settings();
        let outcomes: Vec<WriteOutcome> = (0..QUEUE_CAP as u64 + 6)
            .map(|n| WriteOutcome {
                write: Upsert {
                    key: format!("key{n}"),
                    value: "1".into(),
                    ts: n,
                    cas: None,
                },
                answer: UpsertAnswer::Busy,
            })
            .collect();
        let outcome = saved_outcome(&base, &[], &BTreeMap::new(), &outcomes);
        assert_eq!(outcome.queue.len(), QUEUE_CAP, "the cap holds");
        assert_eq!(
            outcome.queue.first().map(|write| write.key.as_str()),
            Some("key6"),
            "the oldest left first"
        );
        assert_eq!(
            outcome.queue.last().map(|write| write.key.as_str()),
            Some(format!("key{}", QUEUE_CAP + 5).as_str()),
        );
    }

    /// The replay ask: the queue as upserts, each tokenized by the
    /// moment the fold last saw (0 when the store has never answered).
    #[test]
    fn replay_upserts_carry_the_seen_tokens() {
        let queue = vec![
            queued("shell", json!("/bin/zsh"), 50),
            queued("cursor", json!("Bar"), 60),
        ];
        let last_synced = BTreeMap::from([("shell".into(), 42)]);
        let upserts = replay_upserts(&queue, &last_synced);
        assert_eq!(
            upserts,
            vec![
                Upsert {
                    key: "shell".into(),
                    value: "\"/bin/zsh\"".into(),
                    ts: 50,
                    cas: Some(42),
                },
                Upsert {
                    key: "cursor".into(),
                    value: "\"Bar\"".into(),
                    ts: 60,
                    cas: Some(0),
                },
            ]
        );
    }

    // -- The fold's own arms (ADR-0001 A2: message-in, effects-out) ----

    /// `Msg::UserStateLoaded`: the merge folds, the moments land, and
    /// the settings file is re-persisted only when something changed.
    #[test]
    fn the_loaded_map_merges_and_persists_only_on_change() {
        let mut state = AppState::default();
        let effects = crate::app::update(
            &mut state,
            Msg::UserStateLoaded(vec![entry("shell", json!("/bin/fish"), 5)]),
        );
        assert_eq!(state.settings.shell, "/bin/fish", "the merge folded");
        assert!(state.user_state.fetched, "the answer answered");
        assert_eq!(
            state.user_state.last_synced,
            BTreeMap::from([("shell".into(), 5)])
        );
        assert_eq!(
            effects,
            vec![Effect::SaveSettings(state.settings.clone())],
            "exactly the one settings write, no upserts"
        );

        // The same map again: no effects at all (the dirty-bit
        // avoidance, issue #297).
        let effects = crate::app::update(
            &mut state,
            Msg::UserStateLoaded(vec![entry("shell", json!("/bin/fish"), 5)]),
        );
        assert!(effects.is_empty(), "{effects:?}");
    }

    /// `Msg::UserStateLoaded` with a local-only choice: the upload
    /// ships (an upsert), and no settings write rides (the merge
    /// changed nothing).
    #[test]
    fn the_loaded_map_uploads_the_unseen_choice() {
        let mut state = AppState::default();
        state.settings.onboarding_done = true;
        let effects = crate::app::update(&mut state, Msg::UserStateLoaded(vec![]));
        assert_eq!(
            effects,
            vec![Effect::SaveUserState(vec![Upsert {
                key: "onboarding_done".into(),
                value: "true".into(),
                ts: 0,
                cas: None,
            }])],
            "the choice uploads; the settings file carries no news"
        );
    }

    /// `Msg::UserStateSaved`: an unanswered write parks in the queue
    /// and persists it; an acknowledged one cleans up silently when
    /// the queue had it.
    #[test]
    fn the_saved_answers_reconcile() {
        // Park: the queue fills and the file is re-persisted.
        let mut state = AppState::default();
        let effects = crate::app::update(
            &mut state,
            Msg::UserStateSaved(vec![WriteOutcome {
                write: Upsert {
                    key: "shell".into(),
                    value: "\"/bin/zsh\"".into(),
                    ts: 50,
                    cas: None,
                },
                answer: UpsertAnswer::Busy,
            }]),
        );
        assert_eq!(
            state.settings.offline_queue,
            vec![queued("shell", json!("/bin/zsh"), 50)]
        );
        assert_eq!(
            effects,
            vec![Effect::SaveSettings(state.settings.clone())],
            "the park persists"
        );

        // The answer lands: the queue empties and the file is
        // re-persisted with the cleanup.
        let effects = crate::app::update(
            &mut state,
            Msg::UserStateSaved(vec![WriteOutcome {
                write: Upsert {
                    key: "shell".into(),
                    value: "\"/bin/zsh\"".into(),
                    ts: 50,
                    cas: None,
                },
                answer: UpsertAnswer::Written { ts: 90 },
            }]),
        );
        assert!(state.settings.offline_queue.is_empty());
        assert_eq!(
            state
                .user_state
                .last_synced
                .get("shell")
                .copied()
                .unwrap_or_default(),
            90,
            "the backend's moment is recorded"
        );
        assert_eq!(effects, vec![Effect::SaveSettings(state.settings.clone())]);
    }

    // -- The notifications opt-in rides the sync (issue #298) -------------

    /// The opt-in is the sync's vocabulary: the default map carries
    /// the key (so a fresh device's first fetch repairs nothing), and
    /// the remote value folds into the settings.
    #[test]
    fn the_notifications_opt_in_is_synced_vocabulary() {
        let defaults = default_entries();
        assert_eq!(
            defaults.get("notifications_enabled").map(String::as_str),
            Some("false"),
            "off is the default, and the map carries it"
        );

        // The backend's `true` folds in; a non-boolean value repairs.
        let mut settings = Settings::default();
        assert_eq!(
            apply_remote(
                &mut settings,
                "notifications_enabled",
                &serde_json::to_string(&true).expect("a bool serialises"),
            ),
            RemoteApply::Applied
        );
        assert!(settings.notifications_enabled);
        assert_eq!(
            apply_remote(&mut settings, "notifications_enabled", "\"kind of\""),
            RemoteApply::Mismatch,
            "the value must type-check"
        );
        assert_eq!(
            apply_remote(&mut settings, "unknown_key", "true"),
            RemoteApply::Unknown
        );
    }
}
