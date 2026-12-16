//! The fleet scheduler (issue #242): priority, dependency ordering,
//! per-group concurrency caps and retry budgets as one pure decision
//! pass over the work items the waiting line carries.
//!
//! The daemon's queues served strictly first-in-first-out: the intake's
//! gates admitted events flatly (cooldown, the hourly cap, the count
//! ceiling), and every queued job ran in arrival order whatever the
//! issue behind it was worth, waited on, or had already failed. The
//! scheduler sits between the intake and that line as one pure pass:
//! given the waiting items, the folded fleet (whose state and retry
//! counters the trace store already tracks) and the operator's
//! `[scheduling]` configuration from the factory definition, it ranks
//! the line by priority, defers the items whose dependency
//! declarations still name unresolved blockers, refuses the dispatch of
//! a group at its concurrency cap, and parks the items whose retry
//! budget is spent.
//!
//! Every pass is span-recorded ([`decided_span`]): the one
//! `scheduling_decided` span carries which items were considered, the
//! dispatch order, the deferred items with their reasons, the parked
//! items with their retry counters and the per-group usage — the dash
//! read the serve API re-serves. The pass holds no clock and reads no
//! store (ADR-0001 D2): the caller folds the views in and stamps the
//! span out. The same plan content always spans the same
//! id ([`decided_span`]'s id is the hash of the plan), so a quiet queue
//! re-planning identical decisions deduplicates in the store for free —
//! the decision stream stays readable without being spammed.

use crate::span::{span_id, ItemRef, Span, Stage};
use crate::state::{ItemState, ItemView};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map};
use std::collections::{BTreeMap, BTreeSet};

/// The retry budget's default ceiling ([`SchedulingConfig::retry_limit`]
/// unset): the same number the `[budgets]` table's `retries_per_item`
/// ships with, so a `[scheduling]` section that never says so behaves
/// like the rest of the fleet's retry handling.
pub const DEFAULT_RETRY_LIMIT: u32 = 3;

// ------------------------------------------------------------- the config

/// One group's membership and its cap: the items whose labels intersect
/// the group's list may not exceed `max_runs` simultaneous runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SchedulingGroup {
    /// The label names whose items belong to the group. Empty is
    /// refused by the factory's validate — a group nothing can join
    /// holds nothing, honestly configured-but-empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// The group's concurrent-run ceiling: in-flight plus already
    /// dispatched stays under it.
    pub max_runs: usize,
}

/// The `[scheduling]` table (issue #242): priority weights, dependency
/// declarations, per-group concurrency caps and retry limits, as the
/// operator wrote them. Every field is optional — an absent field is
/// "no such behaviour configured", and a fully absent table is exactly
/// the pre-scheduler fleet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct SchedulingConfig {
    /// The priority weights, label name → weight: an item's priority is
    /// the highest weight of the labels it carries, `0` for an item
    /// that carries none. Higher dispatches first.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub priorities: BTreeMap<String, i64>,
    /// The dependency declarations, item reference → blocker references
    /// (`owner/repo#n`): an item with one unresolved blocker dispatches
    /// not — see [`item_resolved`] for what "resolved" reads as.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub dependencies: BTreeMap<String, Vec<String>>,
    /// The concurrency groups, group name → membership and cap.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, SchedulingGroup>,
    /// The item retry ceiling the scheduler parks past. `None` is the
    /// module default ([`DEFAULT_RETRY_LIMIT`]); the factory's validate
    /// holds any value inside the invariants ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_limit: Option<u32>,
    /// The per-label retry limits: a label present here overrides the
    /// default for the items that carry it (the highest matching
    /// override wins, the reading stays deterministic).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub retry_limits: BTreeMap<String, u32>,
}

impl SchedulingConfig {
    /// The priority of an item that carries these labels: the highest
    /// mapped weight among them, `0` when none is mapped.
    pub fn priority_of(&self, labels: &[String]) -> i64 {
        labels
            .iter()
            .filter_map(|label| self.priorities.get(label))
            .copied()
            .max()
            .unwrap_or(0)
    }

    /// The retry limit an item with these labels runs under: the
    /// highest matching per-label override, else the configured limit,
    /// else the module default.
    pub fn retry_limit_of(&self, labels: &[String]) -> u32 {
        labels
            .iter()
            .filter_map(|label| self.retry_limits.get(label))
            .copied()
            .max()
            .or(self.retry_limit)
            .unwrap_or(DEFAULT_RETRY_LIMIT)
    }

    /// The first group (name, definition) whose labels intersect the
    /// item's — the BTreeMap's key order keeps the reading
    /// deterministic. `None` when the item belongs to no group: groups
    /// cap their members only.
    pub fn group_of(&self, labels: &[String]) -> Option<(&str, &SchedulingGroup)> {
        self.groups.iter().find_map(|(name, group)| {
            let hits = group
                .labels
                .iter()
                .any(|label| labels.iter().any(|mine| mine == label));
            hits.then_some((name.as_str(), group))
        })
    }

    /// Whether the section narrows anything: `true` when no field is
    /// named, so the definition is exactly the pre-scheduler fleet.
    pub fn is_absent(&self) -> bool {
        self.priorities.is_empty()
            && self.dependencies.is_empty()
            && self.groups.is_empty()
            && self.retry_limit.is_none()
            && self.retry_limits.is_empty()
    }

    /// The section's rule (issue #242): every label non-empty and
    /// never repeated inside a group's list, every dependency key and
    /// blocker an `owner/repo#n` reference, no item depending on
    /// itself, every group capped at one or more, and every retry
    /// limit inside the invariants ceiling the factory hands in. The
    /// messages name the field the way the other sections' checks do.
    pub fn validation_errors(&self, retries_ceiling: u64) -> Vec<String> {
        let mut errors = Vec::new();
        for label in self.priorities.keys() {
            if label.trim().is_empty() {
                errors.push("factory.toml: scheduling.priorities carries an empty label".into());
            }
        }
        for (item, blockers) in &self.dependencies {
            if !parseable_ref(item) {
                errors.push(format!(
                    "factory.toml: scheduling.dependencies key {item:?} is not an \
                     owner/repo#issue reference"
                ));
            }
            for blocker in blockers {
                if !parseable_ref(blocker) {
                    errors.push(format!(
                        "factory.toml: scheduling.dependencies for {item:?} names \
                         {blocker:?} — not an owner/repo#issue reference"
                    ));
                }
                if blocker == item {
                    errors.push(format!(
                        "factory.toml: scheduling.dependencies for {item:?} names \
                         itself — nothing can precede itself"
                    ));
                }
            }
        }
        for (name, group) in &self.groups {
            if name.trim().is_empty() {
                errors.push("factory.toml: scheduling.groups carries an empty group name".into());
            }
            if group.labels.is_empty() {
                errors.push(format!(
                    "factory.toml: scheduling.groups.{name}.labels is empty — a \
                     group nothing can join caps nothing, name a label"
                ));
            }
            if group.max_runs < 1 {
                errors.push(format!(
                    "factory.toml: scheduling.groups.{name}.max_runs is {} — a \
                     group that can never run caps nothing, use 1 or more",
                    group.max_runs
                ));
            }
            for label in &group.labels {
                if label.trim().is_empty() {
                    errors.push(format!(
                        "factory.toml: scheduling.groups.{name} carries an \
                         empty label"
                    ));
                }
            }
            let mut seen: Vec<&str> = Vec::new();
            for label in &group.labels {
                if seen.contains(&label.as_str()) {
                    errors.push(format!(
                        "factory.toml: scheduling.groups.{name} carries the \
                         label {label:?} twice"
                    ));
                }
                seen.push(label);
            }
        }
        // The dependency graph's cycles (issue #242): a cycle can never
        // resolve — both sides wait for each other forever — so a
        // configuration that holds one is named, not silently dead.
        if let Some(cycle) = self.dependency_cycle() {
            errors.push(format!(
                "factory.toml: scheduling.dependencies holds a cycle: {}",
                cycle.join(" -> ")
            ));
        }
        let limits: Vec<(&str, u32)> = self
            .retry_limits
            .iter()
            .map(|(label, limit)| (label.as_str(), *limit))
            .chain(self.retry_limit.iter().map(|limit| ("", *limit)))
            .collect();
        for (label, limit) in limits {
            // `u32 as u64` is lossless, so the ceiling read stays exact.
            if u64::from(limit) > retries_ceiling {
                let where_ = if label.is_empty() {
                    "scheduling.retry_limit".to_string()
                } else {
                    format!("scheduling.retry_limits for {label:?}")
                };
                errors.push(format!(
                    "{where_} is {limit}, above the invariants.toml ceiling \
                     {retries_ceiling}"
                ));
            }
        }
        errors
    }

    /// The dependency graph's first cycle, as the item path around it —
    /// `None` on an acyclic configuration. Only declared items can
    /// close a cycle (a blocker outside the graph can still resolve),
    /// so the walk runs item to item; the deterministic order keeps
    /// the same cycle spelling the same message.
    fn dependency_cycle(&self) -> Option<Vec<String>> {
        let keys: BTreeSet<&String> = self.dependencies.keys().collect();
        let mut path: Vec<String> = Vec::new();
        let mut on_path: BTreeSet<String> = BTreeSet::new();
        let mut done: BTreeSet<String> = BTreeSet::new();
        fn walk(
            item: &str,
            dependencies: &BTreeMap<String, Vec<String>>,
            keys: &BTreeSet<&String>,
            path: &mut Vec<String>,
            on_path: &mut BTreeSet<String>,
            done: &mut BTreeSet<String>,
            cycle: &mut Option<Vec<String>>,
        ) {
            if cycle.is_some() || done.contains(item) {
                return;
            }
            done.insert(item.to_string());
            path.push(item.to_string());
            on_path.insert(item.to_string());
            if let Some(blockers) = dependencies.get(item) {
                for blocker in blockers {
                    if !keys.contains(blocker) {
                        continue;
                    }
                    if on_path.contains(blocker) {
                        let start = path.iter().position(|step| step == blocker).unwrap_or(0);
                        let mut round = path[start..].to_vec();
                        round.push(blocker.clone());
                        *cycle = Some(round);
                        return;
                    }
                    walk(blocker, dependencies, keys, path, on_path, done, cycle);
                    if cycle.is_some() {
                        return;
                    }
                }
            }
            path.pop();
            on_path.remove(item);
        }
        let mut cycle: Option<Vec<String>> = None;
        for item in keys.iter() {
            walk(
                item.as_str(),
                &self.dependencies,
                &keys,
                &mut path,
                &mut on_path,
                &mut done,
                &mut cycle,
            );
            if cycle.is_some() {
                return cycle;
            }
        }
        cycle
    }
}

/// Whether the text parses as an `owner/repo#issue` item reference: the
/// [`ItemRef`] read the spans and the API serve.
fn parseable_ref(text: &str) -> bool {
    text.parse::<ItemRef>().is_ok()
}

// ------------------------------------------------------- the plan's input

/// The scheduler's snapshot of one work item: the reference, the labels
/// its queued event carried, the retry counter and the last activity,
/// and the folded state the trace store already tracks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SchedItem {
    /// `owner/repo#issue`.
    pub item: String,
    /// The queued event's label names (the first-carried read of the
    /// fold's `labels`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Failed verdicts so far — the fold's retries counter.
    #[serde(default)]
    pub retries: usize,
    /// The newest span's timestamp; the tie-break reads older items
    /// first (an unreadable stamp counts as the oldest).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<String>,
    /// The folded state; `None` when the item has no readable one yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<ItemState>,
    /// The fold's force-start flag (issue #141 read through, issue
    /// #242): the operator asked for this run. A forced item bypasses
    /// every gate — not parked, not deferred, not capped — the
    /// scheduler never overrides an explicit order.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
    /// The runner fleet the item's work resolves onto (issue #184), the
    /// fold's own record (`attrs.runner` of the queued or start span).
    /// `None` when nothing named one: a fleet-less job is capped under
    /// no declared fleet — exactly its pre-#184 posture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
}

impl SchedItem {
    /// The scheduler's item of a folded view. `None` when the view
    /// carries no item reference (a fleet-level fold row).
    pub fn of_view(item: &ItemRef, view: &ItemView) -> SchedItem {
        SchedItem {
            item: item.to_string(),
            labels: view.labels.clone(),
            retries: view.retries,
            last_activity: view.last_ts.clone(),
            state: view.state,
            force: view.force_started,
            runner: view.runner.clone(),
        }
    }
}

/// A scheduled dispatch: the item, the priority the plan read and the
/// group that capped it (the group membership the item's labels
/// carried), in the plan's dispatch order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedDispatch {
    pub item: String,
    pub priority: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// One deferred or parked verdict: the item and the reason, in the
/// words the span and the snapshot serve later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedVerdict {
    pub item: String,
    pub reason: String,
}

/// One parked item on its spent retry budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedPark {
    pub item: String,
    pub retries: usize,
    pub limit: u32,
}

/// One plan pass over the waiting line (issue #242): the scheduled
/// dispatches in order, the deferrals with their reasons, the parks on
/// spent budgets, the per-group usage and the count considered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// How many waiting items the pass read.
    pub considered: usize,
    /// The item references the pass saw running (the caller's in-flight
    /// read plus the folded in-flight items, echoed for the audit).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub running: Vec<String>,
    /// The scheduled dispatches, in dispatch order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatch: Vec<SchedDispatch>,
    /// The deferred items and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defer: Vec<SchedVerdict>,
    /// The parked items and their spent budgets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub park: Vec<SchedPark>,
    /// The per-group usage after this pass's dispatches (every
    /// configured group, `0` included — the snapshot reads it plain).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub group_usage: BTreeMap<String, usize>,
    /// The per-fleet usage after this pass's dispatches (issue #184):
    /// one entry per declared capped fleet — `0` included, the same
    /// plain read the groups' snapshot carries — the in-flight count
    /// the pass started with plus the jobs it scheduled onto the fleet.
    /// Empty when no fleet cap is configured at all, so a cap-less
    /// deployment's plans serialise byte-identically.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fleet_usage: BTreeMap<String, usize>,
}

impl Plan {
    /// The dispatch rank of an item reference: its position in the
    /// plan's dispatch order, `usize::MAX` when the item is not
    /// scheduled (a deferral, a park, or an unknown arrival). The queue
    /// reorder sorts on this.
    pub fn rank_of(&self, item: &str) -> usize {
        self.dispatch
            .iter()
            .position(|d| d.item == item)
            .unwrap_or(usize::MAX)
    }

    /// The deferrals' item set: the pop gate's skip list.
    pub fn deferred(&self) -> BTreeSet<String> {
        self.defer.iter().map(|v| v.item.clone()).collect()
    }
}

// -------------------------------------------------------------- the plan

/// Whether one blocker is resolved: its item is gone from the fleet
/// read (`None`) it never is — fail-closed waits. The resolved states
/// are the deliver phases (merged, released, live, closed), a parked
/// item (its budget was spent — the deadlock a resolved reading
/// prevents), and a failed item whose retries have reached the limit
/// the issue's own handoff names ("failed with retry exhausted").
fn item_resolved(blocker: Option<&SchedItem>, config: &SchedulingConfig) -> bool {
    match blocker {
        None => false,
        Some(item) => match item.state {
            Some(ItemState::Merged)
            | Some(ItemState::Released)
            | Some(ItemState::Live)
            | Some(ItemState::Closed)
            | Some(ItemState::Parked) => true,
            Some(ItemState::Failed) => item.retries >= config.retry_limit_of(&item.labels) as usize,
            _ => false,
        },
    }
}

/// One plan pass (issue #242): rank the waiting line, defer the
/// dependency-blocked, cap the groups and the fleets, park the
/// retry-spent.
///
/// `waiting` is the line the scheduler plans (the runner pass reads the
/// waiting jobs' items from the fold); `fleet` is the folded state of
/// every item the trace store tracks — the blockers' states and retry
/// counters read from here — and `running` names the item references
/// that are in flight right now (the caller's queue's current run; the
/// folded `Building`/`Verifying`/`ReviewPending` items outside the
/// waiting line join the count, the fold being where a parallel
/// executor's flight shows). `config` is the scheduler's own table,
/// and `fleet_caps` the declared fleets' concurrent-run ceilings
/// (issue #184, the `[[runner_fleets]].max_concurrent` reads): a
/// waiting job whose resolved fleet is at its ceiling is deferred, not
/// emitted — in-flight counts before the pass, the pass's own
/// dispatches after it.
pub fn plan(
    waiting: &[SchedItem],
    fleet: &BTreeMap<String, SchedItem>,
    running: &[String],
    config: &SchedulingConfig,
    fleet_caps: &BTreeMap<String, usize>,
) -> Plan {
    let mut plan = Plan {
        considered: waiting.len(),
        running: running.to_vec(),
        dispatch: Vec::new(),
        defer: Vec::new(),
        park: Vec::new(),
        group_usage: config.groups.keys().map(|name| (name.clone(), 0)).collect(),
        fleet_usage: fleet_caps.keys().map(|name| (name.clone(), 0)).collect(),
    };

    // The waiting items, deduplicated by reference (one item may wait
    // in several admission rounds — the planner plans the item once).
    let wait_refs: BTreeSet<&String> = waiting.iter().map(|w| &w.item).collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut items: Vec<&SchedItem> = Vec::new();
    for waiting_item in waiting {
        if seen.insert(waiting_item.item.clone()) {
            items.push(waiting_item);
        }
    }

    // The in-flight set: the caller's running references, plus the
    // folded items outside the waiting line whose state names a run
    // going (an in-flight run's fold reads Build phases; a queued fold
    // that is not in this line waits somewhere the scheduler does not
    // plan, and is neither).
    let mut in_flight: BTreeSet<String> = running.iter().cloned().collect();
    for (reference, item) in fleet {
        if wait_refs.contains(reference) {
            continue;
        }
        if matches!(
            item.state,
            Some(ItemState::Building) | Some(ItemState::Verifying) | Some(ItemState::ReviewPending)
        ) {
            in_flight.insert(reference.clone());
        }
    }

    // The groups' starting usage: what is in flight counts against the
    // cap before this pass dispatches anything. A running item whose
    // labels read no group (a label-less run) caps nothing. The fleets'
    // starting usage (issue #184) reads the same way, but only the
    // *capped* fleets get entries — an uncapped fleet caps nothing and
    // naming it would change the pre-#184 plan's serialisation for no
    // cap's sake.
    for reference in &in_flight {
        let Some(item) = fleet.get(reference) else {
            continue;
        };
        if let Some((name, _)) = config.group_of(&item.labels) {
            *plan.group_usage.entry(name.to_string()).or_insert(0) += 1;
        }
        if let Some(runner) = item
            .runner
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .filter(|name| fleet_caps.contains_key(*name))
        {
            *plan.fleet_usage.entry(runner.to_string()).or_insert(0) += 1;
        }
    }

    // Pass one: park the retry-spent, defer the dependency-blocked.
    // A force-started item (issue #141 read through, issue #242) skips
    // the gates — the operator's explicit run is never parked or
    // deferred by the scheduler.
    let mut candidates: Vec<&SchedItem> = Vec::new();
    for item in items {
        if item.force {
            candidates.push(item);
            continue;
        }
        let limit = config.retry_limit_of(&item.labels);
        if item.retries >= limit as usize {
            plan.park.push(SchedPark {
                item: item.item.clone(),
                retries: item.retries,
                limit,
            });
            continue;
        }
        let blockers = config.dependencies.get(&item.item);
        let unresolved: Vec<String> = blockers
            .map(|deps| deps.as_slice())
            .unwrap_or(&[])
            .iter()
            .filter(|blocker| !item_resolved(fleet.get(*blocker), config))
            .cloned()
            .collect();
        if !unresolved.is_empty() {
            plan.defer.push(SchedVerdict {
                item: item.item.clone(),
                reason: format!("unresolved dependencies: {}", unresolved.join(", ")),
            });
            continue;
        }
        candidates.push(item);
    }

    // Pass two: the eligible line, ranked — priority desc, then the
    // tie-breaks (the older activity first, then the reference, both
    // deterministic) — walked against the caps.
    candidates.sort_by(|a, b| {
        let priority_a = config.priority_of(&a.labels);
        let priority_b = config.priority_of(&b.labels);
        priority_b
            .cmp(&priority_a)
            .then_with(|| {
                let activity_a = crate::scorecard::rfc3339_utc_to_epoch(
                    a.last_activity.as_deref().unwrap_or_default(),
                );
                let activity_b = crate::scorecard::rfc3339_utc_to_epoch(
                    b.last_activity.as_deref().unwrap_or_default(),
                );
                match (activity_a, activity_b) {
                    (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
                    (None, None) => std::cmp::Ordering::Equal,
                    // An unreadable stamp counts as the oldest.
                    (None, Some(_)) => std::cmp::Ordering::Less,
                    (Some(_), None) => std::cmp::Ordering::Greater,
                }
            })
            .then_with(|| a.item.cmp(&b.item))
    });
    for item in candidates {
        let priority = config.priority_of(&item.labels);
        let group = config
            .group_of(&item.labels)
            .map(|(name, _)| name.to_string());
        // The job's own fleet stamp (issue #184): the declared fleet the
        // pass may emit it to — a name no declaration caps is fleet-free.
        let fleet_name = item
            .runner
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .filter(|name| fleet_caps.contains_key(*name))
            .map(String::from);
        // A forced item also passes the cap — the operator's order is
        // not a group's line.
        if let Some(group) = group.as_ref().filter(|_| !item.force) {
            let Some(group_def) = config.groups.get(group) else {
                continue;
            };
            let cap = group_def.max_runs;
            let used = plan.group_usage.get(group).copied().unwrap_or(0);
            if used >= cap {
                plan.defer.push(SchedVerdict {
                    item: item.item.clone(),
                    reason: format!("group '{group}' at cap ({used}/{cap})"),
                });
                continue;
            }
            *plan.group_usage.entry(group.clone()).or_insert(0) += 1;
        }
        // The fleet's ceiling (issue #184): a declared `max_concurrent`
        // consulted exactly as the groups are — in-flight counts before
        // the pass, this pass's dispatches after it, and a force-started
        // job passes as always. The verdict names the fleet, so the
        // decision record (and the human reading it) sees the runner
        // pool that held the job back.
        if let Some(runner) = fleet_name.as_ref().filter(|_| !item.force) {
            let cap = fleet_caps.get(runner).copied().unwrap_or(0);
            let used = plan.fleet_usage.get(runner).copied().unwrap_or(0);
            if used >= cap {
                plan.defer.push(SchedVerdict {
                    item: item.item.clone(),
                    reason: format!("fleet '{runner}' at cap ({used}/{cap})"),
                });
                continue;
            }
            *plan.fleet_usage.entry(runner.clone()).or_insert(0) += 1;
        }
        plan.dispatch.push(SchedDispatch {
            item: item.item.clone(),
            priority,
            group,
        });
    }
    plan
}

// ---------------------------------------------------------- the spans

/// The span one plan pass records (issue #242, the observability
/// criterion): one fleet-level `scheduling_decided` record whose attrs
/// name everything the pass did — the considered count, the in-flight
/// reads, the dispatch order, the deferrals with their reasons, the
/// parks with their spent budgets, and the per-group usage. The id is
/// the hash of the plan's content: the same decisions span the same id,
/// so a re-planned quiet queue deduplicates in the store and the
/// decision stream stays bounded by the decisions it actually makes.
pub fn decided_span(plan: &Plan, ts: &str, factory: &str) -> Span {
    let signature = serde_json::to_string(plan).unwrap_or_default();
    let mut attrs = Map::new();
    attrs.insert("considered".into(), json!(plan.considered));
    attrs.insert("running".into(), json!(plan.running));
    attrs.insert(
        "dispatched".into(),
        json!(plan
            .dispatch
            .iter()
            .map(|d| d.item.as_str())
            .collect::<Vec<_>>()),
    );
    attrs.insert(
        "deferred".into(),
        json!(plan
            .defer
            .iter()
            .map(|v| json!({"item": v.item, "reason": v.reason}))
            .collect::<Vec<_>>()),
    );
    attrs.insert(
        "parked".into(),
        json!(plan
            .park
            .iter()
            .map(|p| json!({
                "item": p.item,
                "retries": p.retries,
                "limit": p.limit,
            }))
            .collect::<Vec<_>>()),
    );
    attrs.insert("group_usage".into(), json!(plan.group_usage));
    // The per-fleet usage (issue #184): consulted only where caps are
    // declared — an empty map serialises nowhere, so a cap-less
    // deployment's decision span is byte-identical to the pre-#184 one.
    if !plan.fleet_usage.is_empty() {
        attrs.insert("fleet_usage".into(), json!(plan.fleet_usage));
    }
    Span::new(
        span_id("spiral", &format!("scheduling_decided|{signature}")),
        ts.to_string(),
        None,
        None,
        Stage::Plan,
        "scheduling_decided",
        "spiral",
        factory,
        attrs,
    )
}

/// The span one parked item records (issue #242): the fold's `parked`
/// kind — the same kind the executor's park rides — so the item folds
/// to [`ItemState::Parked`] and the exclusion the pass just planned
/// shows in the state table. The id rides the same raw the executor's
/// park uses, so a pass and the reactor's park decision never double
/// the record: the store's idempotent append keeps one.
pub fn parked_span(item: &ItemRef, retries: usize, limit: u32, ts: &str, factory: &str) -> Span {
    let mut attrs = Map::new();
    attrs.insert("item".into(), json!(item.to_string()));
    attrs.insert("retries".into(), json!(retries));
    attrs.insert("limit".into(), json!(limit));
    attrs.insert(
        "note".into(),
        json!(format!(
            "scheduling: retry budget spent ({retries}/{limit})"
        )),
    );
    Span::new(
        span_id("spiral", &format!("parked:park:{item}")),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Plan,
        "parked",
        "spiral",
        factory,
        attrs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ItemRef;

    /// The tests' schedule read (the call sites predate the fleet caps):
    /// the uncapped plan — no declared ceiling consults, exactly the
    /// pre-#184 posture the non-cap tests pin.
    fn schedule(
        waiting: &[SchedItem],
        fleet: &BTreeMap<String, SchedItem>,
        running: &[String],
        config: &SchedulingConfig,
    ) -> Plan {
        super::plan(waiting, fleet, running, config, &BTreeMap::new())
    }

    /// The factory-side read of a test item ref.
    fn ref_of(text: &str) -> String {
        let item: ItemRef = text.parse().expect("owner/repo#issue");
        item.to_string()
    }

    fn item(text: &str) -> SchedItem {
        SchedItem {
            item: ref_of(text),
            ..SchedItem::default()
        }
    }

    fn fleet(items: &[SchedItem]) -> BTreeMap<String, SchedItem> {
        items.iter().map(|i| (i.item.clone(), i.clone())).collect()
    }

    fn config(texts: &[(&str, i64)]) -> SchedulingConfig {
        SchedulingConfig {
            priorities: texts
                .iter()
                .map(|(label, weight)| (label.to_string(), *weight))
                .collect(),
            ..SchedulingConfig::default()
        }
    }

    /// A waiting item with labels.
    fn waiting(text: &str, labels: &[&str]) -> SchedItem {
        SchedItem {
            labels: labels.iter().map(|label| label.to_string()).collect(),
            ..item(text)
        }
    }

    /// A waiting item with a retry counter and a state.
    fn failed_item(text: &str, retries: usize, state: ItemState) -> SchedItem {
        SchedItem {
            retries,
            state: Some(state),
            ..item(text)
        }
    }

    /// The dependency-blocked item is not dispatched (issue #242's
    /// criterion 8): its verdict lands in the plan's deferrals with the
    /// blocker named, and once every blocker reaches a resolved state
    /// the same plan dispatches it.
    #[test]
    fn the_dependency_blocked_item_is_not_dispatched() {
        let config = SchedulingConfig {
            dependencies: BTreeMap::from([(
                ref_of("a/b#3"),
                vec![ref_of("a/b#1"), ref_of("a/b#2")],
            )]),
            ..SchedulingConfig::default()
        };
        let blocked = item("a/b#3");
        let open = item("a/b#1");
        // The one blocker still open: the item dispatches not.
        let plan = schedule(
            &[item("a/b#5"), blocked.clone()],
            &fleet(&[open.clone(), item("a/b#4")]),
            &[],
            &config,
        );
        assert!(plan.dispatch.iter().all(|d| d.item != blocked.item));
        let defer = plan
            .defer
            .iter()
            .find(|v| v.item == blocked.item)
            .expect("the blocked item defers");
        assert!(
            defer.reason.contains(&ref_of("a/b#1")),
            "the reason names the unresolved blocker: {}",
            defer.reason
        );
        assert!(
            !defer.reason.contains(&ref_of("a/b#4")),
            "an unrelated item never rides the reason: {}",
            defer.reason
        );

        // The blockers merge: the same configuration dispatches.
        let mut merged = item("a/b#1");
        merged.state = Some(ItemState::Merged);
        let mut merged_too = item("a/b#2");
        merged_too.state = Some(ItemState::Merged);
        let fleet = fleet(&[merged.clone(), merged_too, item("a/b#4")]);
        let released_plan = schedule(std::slice::from_ref(&blocked), &fleet, &[], &config);
        assert_eq!(
            released_plan
                .dispatch
                .iter()
                .map(|d| d.item.as_str())
                .collect::<Vec<_>>(),
            vec![blocked.item.as_str()],
            "with the blocker merged the item dispatches"
        );
        assert!(released_plan.defer.is_empty());
    }

    /// The retry-spent item parks and is excluded (issue #242's
    /// criterion 9): its budget's spent, the plan parks it with the
    /// counter and limit named, and nothing schedules it again.
    #[test]
    fn the_retry_exhausted_item_parks_and_is_excluded() {
        let config = config(&[]);
        let at_budget = failed_item("a/b#7", 3, ItemState::Failed);
        let plan = schedule(
            &[item("a/b#8"), at_budget.clone()],
            &fleet(&[]),
            &[],
            &config,
        );
        let park = plan
            .park
            .iter()
            .find(|p| p.item == at_budget.item)
            .expect("the retry-spent item parks");
        assert_eq!(park.retries, 3);
        assert_eq!(park.limit, super::DEFAULT_RETRY_LIMIT);
        assert!(
            plan.dispatch.iter().all(|d| d.item != at_budget.item),
            "a parked item never schedules again"
        );
        assert!(
            plan.rank_of(&at_budget.item) == usize::MAX,
            "the park is outside the dispatch order"
        );

        // The per-label override reads too: a stricter limit parks at
        // one failure.
        let strict = SchedulingConfig {
            retry_limits: BTreeMap::from([("flaky".to_string(), 1u32)]),
            ..SchedulingConfig::default()
        };
        let flaky = failed_item("a/b#9", 1, ItemState::Failed);
        let flaky = SchedItem {
            labels: vec!["flaky".to_string()],
            ..flaky
        };
        let plan = schedule(std::slice::from_ref(&flaky), &BTreeMap::new(), &[], &strict);
        assert!(
            plan.park.iter().any(|p| p.item == flaky.item),
            "one failure past the label's limit parks"
        );
        // And a relaxed override keeps the item scheduled one more.
        let relaxed = SchedulingConfig {
            retry_limits: BTreeMap::from([("steady".to_string(), 9u32)]),
            ..SchedulingConfig::default()
        };
        let steady = failed_item("a/b#10", 3, ItemState::Failed);
        let steady = SchedItem {
            labels: vec!["steady".to_string()],
            ..steady
        };
        let plan = schedule(
            std::slice::from_ref(&steady),
            &BTreeMap::new(),
            &[],
            &relaxed,
        );
        assert!(plan.park.is_empty(), "a relaxed limit keeps the budget");
        assert_eq!(plan.dispatch.len(), 1);
    }

    /// A group at its cap receives no additional dispatch (issue #242's
    /// criterion 10): the in-flight membership counts against the cap,
    /// one item dispatches, its peers defer with the cap named, and the
    /// usage reads the plan's arithmetic.
    #[test]
    fn the_group_cap_refuses_the_next_dispatch() {
        let config = SchedulingConfig {
            groups: BTreeMap::from([(
                "web".to_string(),
                SchedulingGroup {
                    labels: vec!["web".to_string()],
                    max_runs: 1,
                },
            )]),
            ..SchedulingConfig::default()
        };
        // The currently-running member counts against the cap: its
        // peer defers with the cap named, and the usage reads 1/1.
        let running = waiting("a/b#20", &["web"]);
        let peer = waiting("a/b#21", &["web"]);
        let plan = schedule(
            std::slice::from_ref(&peer),
            &fleet(std::slice::from_ref(&running)),
            std::slice::from_ref(&running.item),
            &config,
        );
        assert!(
            plan.dispatch.is_empty(),
            "at the cap nothing dispatches: {:?}",
            plan.dispatch
        );
        let defer = plan.defer.first().expect("the capped peer defers");
        assert_eq!(defer.item, peer.item);
        assert!(
            defer.reason.contains("at cap"),
            "the cap rides the reason: {}",
            defer.reason
        );
        assert_eq!(plan.group_usage.get("web"), Some(&1));

        // With spare capacity the waiting peer dispatches: the same
        // configuration at max 2 takes the peer and an unrelated item.
        let config = SchedulingConfig {
            groups: BTreeMap::from([(
                "web".to_string(),
                SchedulingGroup {
                    labels: vec!["web".to_string()],
                    max_runs: 2,
                },
            )]),
            ..SchedulingConfig::default()
        };
        let plan = schedule(
            std::slice::from_ref(&peer),
            &fleet(std::slice::from_ref(&running)),
            std::slice::from_ref(&running.item),
            &config,
        );
        assert_eq!(plan.dispatch.len(), 1, "the spare capacity dispatches");
        assert_eq!(plan.dispatch[0].item, peer.item);
        assert_eq!(
            plan.group_usage.get("web"),
            Some(&2),
            "in flight + dispatched"
        );

        // Without a running member, one of two peers dispatches and the
        // second defers; an unrelated item dispatches along.
        let config = SchedulingConfig {
            groups: BTreeMap::from([(
                "web".to_string(),
                SchedulingGroup {
                    labels: vec!["web".to_string()],
                    max_runs: 1,
                },
            )]),
            ..SchedulingConfig::default()
        };
        let plan = schedule(
            &[peer.clone(), waiting("a/b#22", &["web"]), item("a/b#23")],
            &BTreeMap::new(),
            &[],
            &config,
        );
        assert_eq!(plan.dispatch.len(), 2, "one web item plus the free one");
        assert!(
            plan.dispatch
                .iter()
                .filter(|d| d.group.as_deref() == Some("web"))
                .count()
                == 1
        );
        assert!(plan.defer.iter().any(|v| v.item == item("a/b#22").item));
        assert_eq!(plan.group_usage.get("web"), Some(&1));
    }

    /// A force-started item bypasses the gates (issue #141 read
    /// through, issue #242): parked-budget, dependency-blocked and
    /// group-capped all pass for a forced item, and the plan dispatches
    /// it — the operator's explicit order is never overridden.
    #[test]
    fn the_force_started_item_bypasses_the_gates() {
        let config = SchedulingConfig {
            dependencies: BTreeMap::from([(ref_of("a/b#31"), vec![ref_of("a/b#30")])]),
            groups: BTreeMap::from([(
                "web".to_string(),
                SchedulingGroup {
                    labels: vec!["web".to_string()],
                    max_runs: 1,
                },
            )]),
            ..SchedulingConfig::default()
        };
        // The one member already in flight at the cap; the blocker open;
        // the budget spent. Every gate would hold an unforced item.
        let mut forced = SchedItem {
            labels: vec!["web".to_string()],
            retries: DEFAULT_RETRY_LIMIT as usize,
            state: Some(ItemState::Failed),
            force: true,
            ..item("a/b#31")
        };
        // The forced item's own labels place it in the capped group,
        // with a dependency declared, at its retry limit — force wins.
        forced.force = true;
        let open = item("a/b#30");
        let running = waiting("a/b#32", &["web"]);
        let plan = schedule(
            &[forced.clone()],
            &fleet(&[open.clone(), running.clone()]),
            std::slice::from_ref(&running.item),
            &config,
        );
        assert_eq!(
            plan.dispatch
                .iter()
                .map(|d| d.item.as_str())
                .collect::<Vec<_>>(),
            vec![forced.item.as_str()],
            "the forced item dispatches through every gate"
        );
        assert!(plan.defer.is_empty());
        assert!(plan.park.is_empty());
        // An unforced twin keeps its gates.
        forced.force = false;
        let held = schedule(
            &[forced.clone()],
            &fleet(&[open.clone(), running.clone()]),
            std::slice::from_ref(&running.item),
            &config,
        );
        assert!(held.dispatch.is_empty());
        assert!(held.park.iter().any(|p| p.item == forced.item));
    }

    /// The decisions are observable (issue #242's criterion 11): the
    /// decided span carries every verdict, the same plan spans the same
    /// id (the store's dedupe), and a changed plan spans a new one.
    #[test]
    fn the_decided_span_records_every_decision() {
        let config = SchedulingConfig {
            priorities: BTreeMap::from([("high".to_string(), 10)]),
            dependencies: BTreeMap::from([(ref_of("a/b#2"), vec![ref_of("a/b#3")])]),
            groups: BTreeMap::from([(
                "one".to_string(),
                SchedulingGroup {
                    labels: vec!["one".to_string()],
                    max_runs: 4,
                },
            )]),
            retry_limit: Some(2),
            ..SchedulingConfig::default()
        };
        let high = waiting("a/b#1", &["high", "one"]);
        let low = waiting("a/b#4", &[]);
        let blocked = item("a/b#2");
        let open = item("a/b#3");
        let spent = failed_item("a/b#5", 2, ItemState::Failed);
        let plan = schedule(
            &[low.clone(), high.clone(), blocked.clone(), spent.clone()],
            &fleet(std::slice::from_ref(&open)),
            &[],
            &config,
        );
        // The dispatch order reads high first.
        assert_eq!(
            plan.dispatch
                .iter()
                .map(|d| d.item.as_str())
                .collect::<Vec<_>>(),
            vec![high.item.as_str(), low.item.as_str()],
        );
        assert_eq!(plan.considered, 4);
        assert!(plan.defer.iter().any(|v| v.item == blocked.item));
        assert!(plan.park.iter().any(|p| p.item == spent.item));

        // The decided span records every verdict; the same plan spans
        // the same id and a changed plan spans another.
        let span = decided_span(&plan, "2026-12-15T00:00:00Z", "test");
        assert_eq!(span.kind, "scheduling_decided");
        assert_eq!(span.attrs["considered"], json!(4));
        assert_eq!(span.attrs["dispatched"], json!([high.item, low.item]));
        let deferred = span.attrs["deferred"].as_array().expect("a list");
        assert!(deferred
            .iter()
            .any(|entry| entry["item"] == json!(blocked.item)
                && entry["reason"]
                    .as_str()
                    .expect("a reason")
                    .contains(&ref_of("a/b#3"))));
        let parked = span.attrs["parked"].as_array().expect("a list");
        assert_eq!(parked[0]["retries"], json!(2));
        assert_eq!(parked[0]["limit"], json!(2));
        assert_eq!(span.attrs["group_usage"], json!({"one": 1}));
        let again = decided_span(&plan, "2026-12-16T00:00:00Z", "test");
        assert_eq!(span.id, again.id, "the same plan spans the same id");
        assert_ne!(span.ts, again.ts, "only the plan's content hashes");
        let changed = decided_span(
            &schedule(
                std::slice::from_ref(&high),
                &fleet(std::slice::from_ref(&open)),
                &[],
                &config,
            ),
            "2026-12-15T00:00:00Z",
            "test",
        );
        assert_ne!(span.id, changed.id, "a changed plan spans a new id");
        let park = parked_span(
            &spent.item.parse().expect("a ref"),
            2,
            2,
            "2026-12-15T00:00:00Z",
            "test",
        );
        assert_eq!(park.kind, "parked");
        assert_eq!(park.attrs["retries"], json!(2));
    }

    // ------------------------------------------------- the fleet caps (#184)

    /// A runner fleet at its ceiling defers the next job (issue #184's
    /// criterion): the fleet's cap is consulted exactly as the groups'
    /// are — the in-flight membership counts first, one job dispatches,
    /// its fleet-mate defers with the fleet named, and the usage reads
    /// the same arithmetic the groups' does.
    #[test]
    fn the_fleet_cap_refuses_the_next_dispatch() {
        let config = SchedulingConfig::default();
        let caps = BTreeMap::from([("fleet-a".to_string(), 1usize)]);
        let first = SchedItem {
            runner: Some("fleet-a".to_string()),
            ..item("a/b#40")
        };
        let second = SchedItem {
            runner: Some("fleet-a".to_string()),
            ..item("a/b#41")
        };
        let plan = super::plan(
            &[first.clone(), second.clone()],
            &fleet(&[]),
            &[],
            &config,
            &caps,
        );
        assert_eq!(
            plan.dispatch
                .iter()
                .map(|d| d.item.as_str())
                .collect::<Vec<_>>(),
            vec![first.item.as_str()],
            "the first job emits"
        );
        let Some(defer) = plan.defer.iter().find(|v| v.item == second.item) else {
            panic!("the fleet-mate defers");
        };
        assert_eq!(
            defer.reason, "fleet 'fleet-a' at cap (1/1)",
            "the cap names the fleet and the arithmetic: {}",
            defer.reason
        );
        assert_eq!(plan.fleet_usage.get("fleet-a"), Some(&1));

        // A raised cap takes both; the usage reads the pass's work.
        let caps = BTreeMap::from([("fleet-a".to_string(), 2usize)]);
        let plan = super::plan(
            &[first.clone(), second.clone()],
            &fleet(&[]),
            &[],
            &config,
            &caps,
        );
        assert_eq!(plan.dispatch.len(), 2, "both jobs emit at cap 2");
        assert_eq!(plan.fleet_usage.get("fleet-a"), Some(&2));
        assert!(plan.defer.is_empty());
    }

    /// The in-flight run counts against its fleet's cap before the pass
    /// dispatches anything (issue #184): the folded in-flight member's
    /// own runner stamp seeds the usage, so the fleet-mate behind it
    /// defers without the pass emitting anything.
    #[test]
    fn the_in_flight_run_counts_against_its_fleet_cap() {
        let config = SchedulingConfig::default();
        let caps = BTreeMap::from([("fleet-a".to_string(), 1usize)]);
        let running = SchedItem {
            runner: Some("fleet-a".to_string()),
            state: Some(ItemState::Building),
            ..item("a/b#42")
        };
        let waiting = SchedItem {
            runner: Some("fleet-a".to_string()),
            ..item("a/b#43")
        };
        let plan = super::plan(
            std::slice::from_ref(&waiting),
            &fleet(std::slice::from_ref(&running)),
            std::slice::from_ref(&running.item),
            &config,
            &caps,
        );
        assert!(plan.dispatch.is_empty(), "at the cap nothing emits");
        let Some(defer) = plan.defer.first() else {
            panic!("the fleet-mate defers");
        };
        assert!(defer.reason.contains("fleet 'fleet-a'"), "{}", defer.reason);
        assert_eq!(plan.fleet_usage.get("fleet-a"), Some(&1));
    }

    /// A force-started item passes the fleet cap too (issue #184): the
    /// operator's order is not a fleet's line, exactly as it is not a
    /// group's — the consult is skipped whole (gate and consumption
    /// alike), so the forced job emits beside its fleet-mate while an
    /// unforced pair at the same cap holds one back (the first test).
    #[test]
    fn a_forced_item_passes_the_fleet_cap() {
        let config = SchedulingConfig::default();
        let caps = BTreeMap::from([("fleet-a".to_string(), 1usize)]);
        let forced = SchedItem {
            runner: Some("fleet-a".to_string()),
            force: true,
            ..item("a/b#44")
        };
        let peer = SchedItem {
            runner: Some("fleet-a".to_string()),
            ..item("a/b#45")
        };
        let plan = super::plan(
            &[forced.clone(), peer.clone()],
            &fleet(&[]),
            &[],
            &config,
            &caps,
        );
        assert_eq!(
            plan.dispatch
                .iter()
                .map(|d| d.item.as_str())
                .collect::<Vec<_>>(),
            vec![forced.item.as_str(), peer.item.as_str()],
            "the forced emit passes, and the group gate's shape keeps the \
             peer free (nothing consumed)"
        );
        assert!(plan.defer.is_empty());
    }

    /// An uncapped (or fleet-less) job plans the pre-#184 line (issue
    /// #184's additive rule): no cap consults, the usage map stays
    /// empty, and the decided span carries no fleet key at all — a
    /// cap-less deployment's decisions serialise byte-identically.
    #[test]
    fn an_uncapped_fleet_caps_nothing_and_serialises_not_at_all() {
        let config = SchedulingConfig::default();
        let stamped = SchedItem {
            runner: Some("uncapped".to_string()),
            ..item("a/b#46")
        };
        let fleetless = item("a/b#47");
        let plan = super::plan(
            &[stamped.clone(), fleetless.clone()],
            &fleet(&[]),
            &[],
            &config,
            &BTreeMap::new(),
        );
        assert_eq!(plan.dispatch.len(), 2, "both jobs emit");
        assert!(plan.fleet_usage.is_empty(), "no cap, no usage named");

        // A cap declared on another fleet only: the uncapped fleet's
        // in-flight run stays out of the usage map — but the declared
        // fleet itself reads plain (the groups' snapshot shape, 0
        // included).
        let caps = BTreeMap::from([("fleet-a".to_string(), 1usize)]);
        let running = SchedItem {
            runner: Some("uncapped".to_string()),
            state: Some(ItemState::Building),
            ..item("a/b#48")
        };
        let plan = super::plan(
            std::slice::from_ref(&stamped),
            &fleet(std::slice::from_ref(&running)),
            std::slice::from_ref(&running.item),
            &config,
            &caps,
        );
        assert_eq!(plan.dispatch.len(), 1, "the uncapped fleet binds not");
        assert_eq!(
            plan.fleet_usage.get("fleet-a"),
            Some(&0),
            "the declared-but-unconsulted fleet reads plain"
        );
        assert!(!plan.fleet_usage.contains_key("uncapped"));

        // The decided span names the usage only where caps are declared
        // — an empty map serialises nowhere.
        let quiet = decided_span(&plan, "2026-12-15T00:00:00Z", "test");
        assert_eq!(quiet.attrs["fleet_usage"], json!({"fleet-a": 0}));
        let caps_less = super::plan(
            std::slice::from_ref(&stamped),
            &fleet(&[]),
            &[],
            &config,
            &BTreeMap::new(),
        );
        let quiet = decided_span(&caps_less, "2026-12-15T00:00:00Z", "test");
        assert!(
            !quiet.attrs.contains_key("fleet_usage"),
            "a cap-less plan's span carries no fleet key"
        );
        let capped_plan = super::plan(
            &[SchedItem {
                runner: Some("fleet-a".to_string()),
                ..item("a/b#49")
            }],
            &fleet(&[]),
            &[],
            &config,
            &caps,
        );
        let loud = decided_span(&capped_plan, "2026-12-15T00:00:00Z", "test");
        assert_eq!(loud.attrs["fleet_usage"], json!({"fleet-a": 1}));
    }

    /// The section's rule (issue #242's criterion): an invalid
    /// `[scheduling]` section names its problems — the empty label,
    /// the unparseable dependency reference, the blocker outside the
    /// factory's targets being allowed (any repo), the self-dependency
    /// and the cycle, the ceiling-crossing retry limit — and a clean
    /// configuration names none.
    #[test]
    fn the_invalid_configuration_names_its_problems() {
        // The empty label.
        let config = SchedulingConfig {
            priorities: BTreeMap::from([("  ".to_string(), 5)]),
            ..SchedulingConfig::default()
        };
        let errors = config.validation_errors(5);
        assert!(
            errors.iter().any(|e| e.contains("empty label")),
            "the empty label is named: {errors:?}"
        );
        // The unparseable dependency key and blocker.
        let config = SchedulingConfig {
            dependencies: BTreeMap::from([
                ("not-a-ref".to_string(), vec![]),
                (ref_of("a/b#1"), vec!["also/wrong".to_string()]),
            ]),
            ..SchedulingConfig::default()
        };
        let errors = config.validation_errors(5);
        assert!(errors.iter().any(|e| e.contains("not-a-ref")));
        assert!(errors.iter().any(|e| e.contains("also/wrong")));
        // The self-dependency.
        let config = SchedulingConfig {
            dependencies: BTreeMap::from([(ref_of("a/b#1"), vec![ref_of("a/b#1")])]),
            ..SchedulingConfig::default()
        };
        let errors = config.validation_errors(5);
        assert!(
            errors.iter().any(|e| e.contains("names itself")),
            "the self-dependency is named: {errors:?}"
        );
        // The two-item cycle.
        let config = SchedulingConfig {
            dependencies: BTreeMap::from([
                (ref_of("a/b#1"), vec![ref_of("a/b#2")]),
                (ref_of("a/b#2"), vec![ref_of("a/b#1")]),
            ]),
            ..SchedulingConfig::default()
        };
        let errors = config.validation_errors(5);
        assert!(
            errors.iter().any(|e| e.contains("cycle")),
            "the cycle is named: {errors:?}"
        );
        // The retry limit over the invariants ceiling.
        let config = SchedulingConfig {
            retry_limit: Some(6),
            retry_limits: BTreeMap::from([("hot".to_string(), 7)]),
            ..SchedulingConfig::default()
        };
        let errors = config.validation_errors(5);
        assert!(errors.iter().any(|e| e.contains("retry_limit")));
        assert!(errors.iter().any(|e| e.contains("hot")));
        // A repeated label inside one group.
        let config = SchedulingConfig {
            groups: BTreeMap::from([(
                "web".to_string(),
                SchedulingGroup {
                    labels: vec!["web".to_string(), "web".to_string()],
                    max_runs: 1,
                },
            )]),
            ..SchedulingConfig::default()
        };
        let errors = config.validation_errors(5);
        assert!(
            errors.iter().any(|e| e.contains("twice")),
            "the repeated label is named: {errors:?}"
        );
        // The clean configuration (the factory's shipped example).
        let config = SchedulingConfig {
            priorities: BTreeMap::from([("urgent".to_string(), 10)]),
            dependencies: BTreeMap::from([(ref_of("a/b#2"), vec![ref_of("a/b#1")])]),
            groups: BTreeMap::from([(
                "web".to_string(),
                SchedulingGroup {
                    labels: vec!["web".to_string()],
                    max_runs: 2,
                },
            )]),
            retry_limit: Some(3),
            retry_limits: BTreeMap::from([("flaky".to_string(), 2)]),
        };
        assert!(config.validation_errors(5).is_empty());
    }
}
