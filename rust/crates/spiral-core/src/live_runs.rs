//! The live run view (issue #1516): the fleet sidebar's live-run rows.
//!
//! This module is pure derivation over the lifecycle fold's outputs —
//! `pair_runs` and `assignment_map` (spiral-core/src/lifecycle.rs) —
//! and the ownership read's confirmed answer. It owns no I/O, no
//! clock, no window: time arrives as a parameter, the ownership
//! confirmation arrives as a parameter, and every row it yields is
//! derived from data the fold already produced. The UI paints these
//! rows and turns clicks into messages; nothing here filters or sorts
//! anything the view does not name.
//!
//! # The ownership gate
//!
//! A live row appears only when this viewing session has a **confirmed
//! ownership reading** for that run. Until the session's ownership read
//! has been answered — even an empty answer counts as answered — no
//! row renders: a pending read is not a confirmation ("no exclusions
//! yet" is not "nothing to exclude"). The gate is [`OwnershipRead`]
//! plus [`owned_live_rows`]: the fold refuses rows while the read is
//! pending, and when answered it keeps exactly the runs the read
//! confirms (and nothing else).
//!
//! # Row identity
//!
//! The row's identity is the run's own — its `run_id` and the work
//! item it belongs to — as [`assignment_map`] already spells it. The
//! view adds no run identity of its own; a row that cannot be tied to
//! a work item (no `repo#issue` key) never renders.

use serde_json::Value;

/// One live run row in the fleet sidebar.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct LiveRunRow {
    /// The run's identity as the lifecycle fold spells it: the
    /// `run_id` from `assignment_map`'s in-flight entry.
    pub run_id: String,
    /// The work item the run belongs to (`repo#issue`), the
    /// `assignment_map` key.
    pub item: String,
    /// The repo half of [`Self::item`].
    pub repo: String,
    /// The issue half of [`Self::item`].
    pub issue: String,
    /// The run's start as ISO text, from the fold (`started_iso`).
    pub started_iso: String,
    /// Seconds since the run started, from the fold (`elapsed_s`).
    /// `None` when the fold recorded no start.
    pub elapsed_s: Option<u64>,
    /// The pinned ownership member (issue #210) — who funds the run
    /// and the turn it rode. `None` when the run carries none.
    pub agent: Option<String>,
    /// The runner fleet the run resolved onto (issue #184). `None`
    /// on a fleet-less run.
    pub runner: Option<String>,
}

/// The session's ownership read (issue #1516): whether the viewing
/// session has a confirmed answer about which runs it owns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OwnershipRead {
    /// The read has not been answered yet — the request is pending.
    /// No live row may render: a pending read is not a confirmation.
    #[default]
    Pending,
    /// The read was answered and confirms the given runs (their
    /// `repo#issue` keys). An empty answer is an answer: it confirms
    /// nothing, so no row renders — but the gate is open.
    Confirmed(Vec<String>),
}

impl OwnershipRead {
    /// The keys this read confirms; `None` while pending.
    pub fn confirmed_keys(&self) -> Option<&[String]> {
        match self {
            Self::Pending => None,
            Self::Confirmed(keys) => Some(keys),
        }
    }
}

/// The live run rows from the lifecycle fold's paired runs (issue
/// #1516): filter the in-flight runs and gate by the session's
/// ownership read.
///
/// `runs` is the `Vec<Value>` [`crate::lifecycle::pair_runs`] returned
/// (each run has `run_id`, `repo`, `issue`, `owner`, `in_flight`,
/// etc.); `ownership` is the session's read. While the read is
/// [`OwnershipRead::Pending`] the result is empty — a pending read
/// never renders a row. When answered, only runs whose `repo#issue`
/// key the read confirms survive; an empty confirmation yields no rows
/// either.
///
/// Runs that are not in-flight, or whose entry carries no usable
/// `run_id`, are skipped: the row's identity is the run's own, and a
/// run without one cannot be named.
pub fn owned_live_rows_from_runs(runs: &[Value], ownership: &OwnershipRead) -> Vec<LiveRunRow> {
    let Some(confirmed) = ownership.confirmed_keys() else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for run in runs {
        let in_flight = run
            .get("in_flight")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !in_flight {
            continue;
        }
        let Some(run_id) = run.get("run_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(repo) = run.get("repo").and_then(Value::as_str) else {
            continue;
        };
        let Some(issue) = run
            .get("issue")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
        else {
            continue;
        };
        let key = format!("{}#{}", repo, issue);
        if !confirmed.iter().any(|c| c == &key) {
            continue;
        }
        let started_iso = run
            .get("started_iso")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let elapsed_s = run.get("elapsed_s").and_then(Value::as_u64).or_else(|| {
            run.get("elapsed_s")
                .and_then(Value::as_f64)
                .map(|f| f as u64)
        });
        let agent = run.get("agent").and_then(Value::as_str).map(str::to_string);
        let runner = run
            .get("runner")
            .and_then(Value::as_str)
            .map(str::to_string);
        rows.push(LiveRunRow {
            run_id: run_id.to_string(),
            item: key,
            repo: repo.to_string(),
            issue,
            started_iso,
            elapsed_s,
            agent,
            runner,
        });
    }
    rows
}

/// The live run rows the fold yields (issue #1516): the in-flight
/// runs from `assignment_map`'s output, gated by the session's
/// ownership read.
///
/// `assignments` is the `Value::Object` [`crate::lifecycle::assignment_map`]
/// returned (keyed `repo#issue`); `ownership` is the session's read.
/// While the read is [`OwnershipRead::Pending`] the result is empty —
/// a pending read never renders a row. When answered, only runs whose
/// key the read confirms survive; an empty confirmation yields no
/// rows either.
///
/// Runs whose entry carries no usable `run_id` are skipped: the row's
/// identity is the run's own, and a run without one cannot be named.
pub fn owned_live_rows(assignments: &Value, ownership: &OwnershipRead) -> Vec<LiveRunRow> {
    let Some(confirmed) = ownership.confirmed_keys() else {
        // The read is pending: no exclusions are known, so nothing may
        // render. A pending read is not a confirmation.
        return Vec::new();
    };
    let Some(map) = assignments.as_object() else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for (key, entry) in map {
        if !confirmed.iter().any(|c| c == key) {
            // Not confirmed by this session's read — no row.
            continue;
        }
        let Some(run_id) = entry.get("run_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(repo) = entry.get("repo").and_then(Value::as_str) else {
            continue;
        };
        let Some(issue) = entry.get("issue").and_then(Value::as_str) else {
            continue;
        };
        let started_iso = entry
            .get("started_iso")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let elapsed_s = entry.get("elapsed_s").and_then(Value::as_u64).or_else(|| {
            entry
                .get("elapsed_s")
                .and_then(Value::as_f64)
                .map(|f| f as u64)
        });
        let agent = entry
            .get("agent")
            .and_then(Value::as_str)
            .map(str::to_string);
        let runner = entry
            .get("runner")
            .and_then(Value::as_str)
            .map(str::to_string);
        rows.push(LiveRunRow {
            run_id: run_id.to_string(),
            item: key.clone(),
            repo: repo.to_string(),
            issue: issue.to_string(),
            started_iso,
            elapsed_s,
            agent,
            runner,
        });
    }
    rows
}

/// The open-run resolution chain's answer (issue #1516): what the
/// fold says about clicking a live row or a stale pane/tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenRun {
    /// The run is live in this window and the row was clicked: open
    /// the live pane for the item.
    LivePane(String),
    /// The run is not live (or the pane is stale): open the run's
    /// record instead of dropping the click.
    Record(String),
    /// The run is live but owned by another window (issue #362's
    /// single-instance world has no such owner today; the variant
    /// exists so the routing is never a silent no-op): route the open
    /// to the owning window.
    RouteToOwner { owner: String, item: String },
}

/// Resolve an open request for one work item (issue #1516): the
/// fallback chain the issue names — live pane first, run record when
/// the pane is stale or absent, routing when another window owns the
/// run.
///
/// `rows` are the confirmed live rows; `owner` is the window that
/// owns the item's run, if any (today: `None` everywhere — the app is
/// single-instance, issue #362 — but the chain must not assume it).
pub fn resolve_open(rows: &[LiveRunRow], item: &str, owner: Option<&str>) -> OpenRun {
    if let Some(row) = rows.iter().find(|r| r.item == item) {
        return match owner {
            Some(owner) if owner != "self" => OpenRun::RouteToOwner {
                owner: owner.to_string(),
                item: item.to_string(),
            },
            _ => OpenRun::LivePane(row.run_id.clone()),
        };
    }
    OpenRun::Record(item.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assignments() -> Value {
        json!({
            "spiral#1516": {
                "run_id": "run-1",
                "issue": "1516",
                "repo": "spiral",
                "event": "run_started",
                "action": "start",
                "started_iso": "2026-12-25T10:00:00Z",
                "elapsed_s": 300,
                "agent": "claude",
                "turn": 2,
                "runner": "mac-studio",
                "model": "qwen",
                "environment": "prod",
            },
            "spiral#99": {
                "run_id": "run-2",
                "issue": "99",
                "repo": "spiral",
                "event": "run_started",
                "action": "start",
                "started_iso": "2026-12-25T10:05:00Z",
                "elapsed_s": 60,
                "agent": null,
                "turn": null,
                "runner": null,
                "model": null,
                "environment": null,
            },
        })
    }

    #[test]
    fn pending_read_yields_no_rows() {
        let rows = owned_live_rows(&assignments(), &OwnershipRead::Pending);
        assert!(rows.is_empty(), "a pending read must render nothing");
    }

    #[test]
    fn empty_confirmation_yields_no_rows() {
        let rows = owned_live_rows(&assignments(), &OwnershipRead::Confirmed(vec![]));
        assert!(rows.is_empty(), "an empty confirmation confirms nothing");
    }

    #[test]
    fn confirmed_read_yields_only_confirmed_runs() {
        let rows = owned_live_rows(
            &assignments(),
            &OwnershipRead::Confirmed(vec!["spiral#1516".to_string()]),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].run_id, "run-1");
        assert_eq!(rows[0].item, "spiral#1516");
        assert_eq!(rows[0].repo, "spiral");
        assert_eq!(rows[0].issue, "1516");
        assert_eq!(rows[0].started_iso, "2026-12-25T10:00:00Z");
        assert_eq!(rows[0].elapsed_s, Some(300));
        assert_eq!(rows[0].agent.as_deref(), Some("claude"));
        assert_eq!(rows[0].runner.as_deref(), Some("mac-studio"));
    }

    #[test]
    fn run_without_id_is_skipped() {
        let map = json!({
            "spiral#1516": { "run_id": null, "repo": "spiral", "issue": "1516" },
        });
        let rows = owned_live_rows(
            &map,
            &OwnershipRead::Confirmed(vec!["spiral#1516".to_string()]),
        );
        assert!(rows.is_empty());
    }

    #[test]
    fn open_resolve_live_pane_first() {
        let rows = owned_live_rows(
            &assignments(),
            &OwnershipRead::Confirmed(vec!["spiral#1516".to_string()]),
        );
        assert_eq!(
            resolve_open(&rows, "spiral#1516", None),
            OpenRun::LivePane("run-1".into())
        );
    }

    #[test]
    fn open_resolve_falls_back_to_record_when_stale() {
        let rows = owned_live_rows(
            &assignments(),
            &OwnershipRead::Confirmed(vec!["spiral#1516".to_string()]),
        );
        // Not in the confirmed live rows (stale pane): open the record.
        assert_eq!(
            resolve_open(&rows, "spiral#404", None),
            OpenRun::Record("spiral#404".into())
        );
    }

    #[test]
    fn open_resolve_routes_to_owner() {
        let rows = owned_live_rows(
            &assignments(),
            &OwnershipRead::Confirmed(vec!["spiral#1516".to_string()]),
        );
        assert_eq!(
            resolve_open(&rows, "spiral#1516", Some("other-window")),
            OpenRun::RouteToOwner {
                owner: "other-window".to_string(),
                item: "spiral#1516".to_string(),
            }
        );
    }

    #[test]
    fn owned_live_rows_from_runs_filters_in_flight_and_confirmed() {
        let runs = vec![
            json!({
                "run_id": "run-1",
                "repo": "spiral",
                "issue": 1516,
                "owner": "masoudghanbarii",
                "in_flight": true,
                "started_iso": "2026-12-25T10:00:00Z",
                "elapsed_s": 300,
                "agent": "claude",
                "runner": "mac-studio",
            }),
            json!({
                "run_id": "run-2",
                "repo": "spiral",
                "issue": 99,
                "owner": "masoudghanbarii",
                "in_flight": true,
                "started_iso": "2026-12-25T10:05:00Z",
                "elapsed_s": 60,
            }),
            json!({
                "run_id": "run-3",
                "repo": "other",
                "issue": 42,
                "owner": "someone",
                "in_flight": false,
                "started_iso": "2026-12-25T09:00:00Z",
            }),
        ];
        let rows = owned_live_rows_from_runs(
            &runs,
            &OwnershipRead::Confirmed(vec!["spiral#1516".to_string()]),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].run_id, "run-1");
        assert_eq!(rows[0].item, "spiral#1516");
        assert_eq!(rows[0].repo, "spiral");
        assert_eq!(rows[0].issue, "1516");
        assert_eq!(rows[0].elapsed_s, Some(300));
        assert_eq!(rows[0].agent.as_deref(), Some("claude"));
        assert_eq!(rows[0].runner.as_deref(), Some("mac-studio"));
    }

    #[test]
    fn owned_live_rows_from_runs_pending_yields_nothing() {
        let runs = vec![json!({
            "run_id": "run-1",
            "repo": "spiral",
            "issue": 1516,
            "in_flight": true,
        })];
        let rows = owned_live_rows_from_runs(&runs, &OwnershipRead::Pending);
        assert!(rows.is_empty());
    }
}
