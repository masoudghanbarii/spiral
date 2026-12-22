//! The live active-agent source of truth (issue #1709).
//!
//! One canonical snapshot — [`RunningAgentSource`] — folds the work-item
//! state fold (`ItemState::Building` / `ItemState::Verifying` carry an
//! agent actively working) plus the lifecycle stream health into the set of
//! agents that are running right now, each identified by
//! `(agent_id, run_id, started_at, phase)` and stamped with a monotonically
//! increasing revision. Every surface — the egui fleet indicator, the agent
//! sheet, the CLI in-flight tables, the JSON API — reads this one snapshot,
//! so the inline count and the detail view can never disagree (pitfall 1 of
//! #1709): they are the same `revision`.

use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The lifecycle payload keys the running-agent fold reads: `in_flight`
/// (the runs whose agent process is still open) and `stream.health` (the
/// liveness of the ingestion stream — a dead stream means the fold's view
/// of "running" is stale and is flagged as such, never silently trusted).
const KEY_IN_FLIGHT: &str = "in_flight";
const KEY_STREAM: &str = "stream";
const KEY_HEALTH: &str = "health";

/// One running agent: the identity tuple every surface renders.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RunningAgent {
    /// The work item's reference (`owner/repo#issue`) — the agent's id.
    pub agent_id: String,
    /// The run number the agent is working on.
    pub run_id: u64,
    /// ISO timestamp of the run's start, when the source recorded one.
    pub started_at: Option<String>,
    /// The folded phase of the work item: `building` or `verifying`.
    pub phase: String,
    /// Elapsed seconds since start, when both endpoints exist.
    pub elapsed_s: Option<f64>,
}

/// The canonical snapshot: the running-agent set plus the revision that
/// identifies it. Two readers holding the same revision hold the same set.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RunningSnapshot {
    /// Monotonically increasing revision: every fold that changes the set
    /// (or is asked to refresh) bumps it; readers compare revisions, never
    /// timestamps.
    pub revision: u64,
    /// The running agents, ordered by `agent_id` then `run_id` for a
    /// stable rendering.
    pub agents: Vec<RunningAgent>,
    /// The stream's health string (`ok` / `stale` / `down`) — a snapshot
    /// taken while the stream is not `ok` says so, so no surface can
    /// present a dead fleet as a quiet one.
    pub stream_health: String,
    /// Unix seconds when this snapshot was built (informational; the
    /// revision is the identity).
    pub built_at: f64,
}

impl Default for RunningSnapshot {
    fn default() -> Self {
        Self {
            revision: 0,
            agents: Vec::new(),
            stream_health: "no-data".to_string(),
            built_at: 0.0,
        }
    }
}

impl RunningSnapshot {
    /// The number of running agents — the one number the count indicator
    /// shows and the sheet header repeats.
    pub fn count(&self) -> usize {
        self.agents.len()
    }

    /// The JSON wire form: `{"revision": N, "count": N, "agents": [...],
    /// "stream_health": "...", "built_at": t}`. Every downstream surface
    /// (HTTP endpoint, egui sheet payload, CLI table) serializes exactly
    /// this object so they cannot diverge.
    pub fn to_json(&self) -> Value {
        json!({
            "revision": self.revision,
            "count": self.count(),
            "agents": self.agents,
            "stream_health": self.stream_health,
            "built_at": self.built_at,
        })
    }
}

/// The single source of truth. Call [`RunningAgentSource::snapshot`] to
/// fold current data; the source keeps the revision counter so consecutive
/// snapshots of unchanged data still advance the revision (readers poll the
/// revision, and a stable set with a moving revision is a valid "nothing
/// changed since your last read" answer).
#[derive(Debug, Default)]
pub struct RunningAgentSource {
    revision: u64,
}

impl RunningAgentSource {
    /// A fresh source: revision 0, nothing folded yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold the lifecycle payload (the `/api/lifecycle` shape: `in_flight`
    /// runs and `stream.health`) plus the work-item states
    /// (`(agent_id, state)` pairs from the state fold) into the current
    /// snapshot, bumping the revision.
    ///
    /// `states` is every work item's folded view in any order; only items
    /// whose state is `Building` or `Verifying` carry a running agent.
    /// `in_flight` runs (from the lifecycle payload) contribute their
    /// `run_id`, `started_ts`/`started_iso`, and `elapsed_s`; a work item
    /// that is running but has no in-flight run yet still appears (its
    /// phase comes from the fold), because the agent may not have spawned.
    pub fn snapshot(
        &mut self,
        now: f64,
        lifecycle: &Value,
        states: &[(String, String)], // (agent_id, phase) pairs
    ) -> RunningSnapshot {
        self.revision += 1;
        self.fold(now, lifecycle, states)
    }

    /// The pure fold (no revision bookkeeping); `self.revision` is read
    /// as-is so [`Self::snapshot_with_revision`] can pin it.
    fn fold(
        &mut self,
        now: f64,
        lifecycle: &Value,
        states: &[(String, String)],
    ) -> RunningSnapshot {
        let revision = self.revision;

        let stream_health = lifecycle
            .get(KEY_STREAM)
            .and_then(|s| s.get(KEY_HEALTH))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();

        // Index the in-flight runs by the work item they name: the
        // lifecycle rows carry `item` (owner/repo#issue) or `repo`+`issue`
        // separately.
        let mut by_agent: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
        if let Some(rows) = lifecycle.get(KEY_IN_FLIGHT).and_then(Value::as_array) {
            for row in rows {
                let key = run_agent_key(row);
                if let Some(key) = key {
                    by_agent.entry(key).or_default().push(row);
                }
            }
        }

        let mut agents: Vec<RunningAgent> = Vec::new();
        for (agent_id, phase) in states {
            let mut started_at = None;
            let mut run_id = 0u64;
            let mut elapsed_s = None;
            // Prefer the newest in-flight run of this agent (runs are
            // listed oldest-first by the lifecycle build; take the last).
            if let Some(rows) = by_agent.get(agent_id).map(Vec::as_slice) {
                if let Some(row) = rows.last() {
                    if let Some(v) = row.get("run").and_then(Value::as_u64) {
                        run_id = v;
                    }
                    started_at = row
                        .get("started_iso")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| {
                            row.get("started_ts")
                                .and_then(Value::as_f64)
                                .map(|t| format!("{}", t))
                        });
                    elapsed_s = row.get("elapsed_s").and_then(Value::as_f64);
                }
            }
            agents.push(RunningAgent {
                agent_id: agent_id.clone(),
                run_id,
                started_at,
                phase: phase.clone(),
                elapsed_s,
            });
        }

        // In-flight runs whose item is not in `states` (the state fold has
        // not seen it yet) still count: the agent process is open, the
        // phase is unknown-but-running.
        for (agent_id, rows) in &by_agent {
            if states.iter().any(|(id, _)| id == agent_id) {
                continue;
            }
            if let Some(row) = rows.last() {
                agents.push(RunningAgent {
                    agent_id: agent_id.clone(),
                    run_id: row.get("run").and_then(Value::as_u64).unwrap_or(0),
                    started_at: row
                        .get("started_iso")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    phase: "unknown".to_string(),
                    elapsed_s: row.get("elapsed_s").and_then(Value::as_f64),
                });
            }
        }

        agents.sort_by(|a, b| (&a.agent_id, a.run_id).cmp(&(&b.agent_id, b.run_id)));

        RunningSnapshot {
            revision,
            agents,
            stream_health,
            built_at: now,
        }
    }

    /// The current revision (readers compare it to detect change).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Fold like [`Self::snapshot`] but with an externally supplied
    /// revision — the server keeps one process-wide counter so the
    /// endpoint's revision sequence is monotonic across requests even
    /// though each request folds a fresh source.
    pub fn snapshot_with_revision(
        &mut self,
        revision: u64,
        now: f64,
        lifecycle: &Value,
        states: &[(String, String)],
    ) -> RunningSnapshot {
        self.revision = revision;
        // Fold without the bump: the caller owns the revision.
        let snapshot = self.fold(now, lifecycle, states);
        self.revision = revision;
        snapshot
    }
}

/// The empty lifecycle payload for a fold with no daemon logs (the app
/// runs beside the daemon, not against it): no in-flight rows, and the
/// stream flagged `no-data` so the snapshot says "no stream" instead of
/// claiming the fold's view is live.
pub fn empty_lifecycle() -> Value {
    json!({
        "in_flight": [],
        "stream": {"health": "no-data"},
    })
}

/// The work-item key of a lifecycle `in_flight` row: `item` when present,
/// else `repo#issue`.
fn run_agent_key(row: &Value) -> Option<String> {
    if let Some(item) = row.get("item").and_then(Value::as_str) {
        return Some(item.to_string());
    }
    let repo = row.get("repo").and_then(Value::as_str)?;
    let issue = row.get("issue")?;
    let issue = issue
        .as_u64()
        .map(|v| v.to_string())
        .or_else(|| issue.as_str().map(str::to_string))?;
    Some(format!("{}#{}", repo, issue))
}

/// The phase word of an [`ItemState`](crate::state::ItemState) for the
/// snapshot: `building` / `verifying` for the running states, `None` for
/// everything else (an item not running has no running agent).
pub fn phase_of_state(state: crate::state::ItemState) -> Option<&'static str> {
    use crate::state::ItemState;
    match state {
        ItemState::Building => Some("building"),
        ItemState::Verifying => Some("verifying"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lifecycle(rows: Vec<Value>) -> Value {
        json!({
            "in_flight": rows,
            "stream": {"health": "ok"},
        })
    }

    #[test]
    fn count_and_snapshot_come_from_one_revision() {
        // Pitfall 1 regression: the count (len of agents) and the detail
        // set are the same snapshot — one revision, one fold.
        let mut src = RunningAgentSource::new();
        let lc = lifecycle(vec![
            json!({"item": "o/r#1", "run": 7, "started_iso": "2026-01-01T00:00:00Z"}),
            json!({"item": "o/r#2", "run": 8}),
        ]);
        let states = vec![
            ("o/r#1".to_string(), "building".to_string()),
            ("o/r#2".to_string(), "verifying".to_string()),
        ];
        let snap = src.snapshot(100.0, &lc, &states);
        assert_eq!(snap.count(), 2);
        assert_eq!(snap.agents[0].agent_id, "o/r#1");
        assert_eq!(snap.agents[0].run_id, 7);
        assert_eq!(snap.agents[0].phase, "building");
        assert_eq!(snap.agents[1].agent_id, "o/r#2");
        assert_eq!(snap.agents[1].run_id, 8);
        assert_eq!(snap.revision, 1);
        // A mid-fold mutation: a third agent starts; the next snapshot
        // carries revision 2 and the new agent — count and set never
        // disagree because they are the same object.
        let states2 = vec![
            ("o/r#1".to_string(), "building".to_string()),
            ("o/r#2".to_string(), "verifying".to_string()),
            ("o/r#3".to_string(), "building".to_string()),
        ];
        let snap2 = src.snapshot(101.0, &lc, &states2);
        assert_eq!(snap2.revision, 2);
        // #3 is in the state fold (running per the fold) but has no
        // in-flight run row yet: it still appears — an agent the fold says
        // is working counts even before its process spawned.
        assert_eq!(snap2.count(), 3);
        assert!(snap2
            .agents
            .iter()
            .any(|a| a.agent_id == "o/r#3" && a.phase == "building"));
    }

    #[test]
    fn in_flight_without_state_still_counts() {
        let mut src = RunningAgentSource::new();
        let lc = lifecycle(vec![json!({"repo": "o", "issue": 5, "run": 3})]);
        let snap = src.snapshot(1.0, &lc, &[]);
        assert_eq!(snap.count(), 1);
        assert_eq!(snap.agents[0].agent_id, "o#5");
        assert_eq!(snap.agents[0].phase, "unknown");
    }

    #[test]
    fn stream_health_flows_into_the_snapshot() {
        let mut src = RunningAgentSource::new();
        let lc = json!({"in_flight": [], "stream": {"health": "down"}});
        let snap = src.snapshot(1.0, &lc, &[]);
        assert_eq!(snap.stream_health, "down");
    }
}
