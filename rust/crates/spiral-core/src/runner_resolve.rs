//! spiral_core::runner_resolve — per-workspace runner (fleet) resolution
//! with deterministic access validation (issue #208).
//!
//! The orchestrator must dispatch every job to the runner fleet the job's
//! own workspace resolves to — never to whatever a shared definition or
//! a hardcoded default names. Resolution has one explicit priority
//! order, every step visible:
//!
//! 1. the target's explicit selection (`factory.toml`'s `[[target]].
//!    runner`),
//! 2. the workspace's own configuration (the `local.toml`
//!    `[workspace_runners]` override for the repo, else the flat
//!    `runner_default`),
//! 3. the labeled fallback fleet [`FALLBACK_FLEET`] — always the same
//!    constant, never silently relabeled.
//!
//! Access validation runs at every resolution (issue #208): a fleet that
//! declares `members` admits only listed principals (the resolved
//! owner's email — issue #126's spelling); a fleet without members
//! narrows nothing, and an undeclared name restricts nothing — so every
//! fleet the automations already use keeps working, and the check's
//! blast radius is exactly the declarations someone added. A denial is
//! deterministic: the same input denies with the same [`AccessError`]
//! every time, and never falls back to a sibling member or another
//! fleet.
//!
//! Fleet reads go through [`RunnerSelector`], the memoizing resolver:
//! multiple automations sharing one fleet cost one underlying read per
//! process, not one per dispatch.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The workspace's durable half is the `local.toml`
//! runner home (the `[workspace_runners]` map and the flat
//! `runner_default` beside it); the definition half is
//! [`crate::factory::RunnerFleet`].

use crate::factory::Factory;
use crate::factory::RunnerFleet;
use std::collections::BTreeMap;
use std::fmt;

/// The labeled fallback fleet (issue #208): the resolution's step 3. A
/// constant, never a configured value that can drift — the workspace
/// names its own default through `local.toml`, and a resolution that
/// fell past both the target and the workspace lands on THIS name, with
/// the landing logged (`runner_via = fallback` on the queued span, the
/// stderr note at the wiring); what lands on it is on the record every
/// time.
pub const FALLBACK_FLEET: &str = "default";

/// Where a resolved runner came from (issue #208). The span attribute
/// spelling is the lowercase name — `runner_via`, stamped beside
/// `runner` on every queued span, so a changed selection (and mostly a
/// changed fallback) is a visible event, never a silent reassignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerSource {
    /// The target's explicit selection.
    Target,
    /// The workspace's own configuration (its per-repo override or its
    /// flat default).
    Workspace,
    /// The labeled fallback fleet — logged, on the record, every time.
    Fallback,
}

impl RunnerSource {
    /// The span attribute spelling (`runner_via`): `target`, `workspace`
    /// or `fallback`.
    pub fn as_str(self) -> &'static str {
        match self {
            RunnerSource::Target => "target",
            RunnerSource::Workspace => "workspace",
            RunnerSource::Fallback => "fallback",
        }
    }
}

/// One runner resolution (issue #208): the fleet it resolved to, where
/// the selection came from, and the resolution's log — every line the
/// edge may print, so a changed default is a visible event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerResolution {
    /// The resolved fleet name.
    pub runner: String,
    /// Which priority step selected it.
    pub source: RunnerSource,
    /// The resolution's log lines, in order.
    pub log: Vec<String>,
}

/// Resolve the runner for one workspace (issue #208): the target's
/// explicit selection first, then the workspace default, then the
/// labeled fallback — priority order fixed, every fallback logged.
/// Sub-helpers hold each step, so the ordering stays readable.
#[must_use]
pub fn resolve_runner(
    target_runner: Option<&str>,
    workspace_default: Option<&str>,
    fallback_default: &str,
) -> RunnerResolution {
    let mut log = Vec::new();
    if let Some(runner) = explicit_target_selection(target_runner, &mut log) {
        return RunnerResolution {
            runner,
            source: RunnerSource::Target,
            log,
        };
    }
    if let Some(runner) = workspace_selection(workspace_default, &mut log) {
        return RunnerResolution {
            runner,
            source: RunnerSource::Workspace,
            log,
        };
    }
    fallback_selection(fallback_default, log)
}

/// Step 1: the target's explicit selection. `None` when the target
/// names no runner (a blank one never counts).
fn explicit_target_selection(target_runner: Option<&str>, log: &mut Vec<String>) -> Option<String> {
    let name = target_runner.map(str::trim).filter(|name| !name.is_empty());
    name.map(|runner| {
        log.push(format!(
            "runner resolved from the target's explicit selection: {runner}"
        ));
        runner.to_string()
    })
}

/// Step 2: the workspace's own configuration. `None` when the
/// workspace names no default (a blank one never counts).
fn workspace_selection(workspace_default: Option<&str>, log: &mut Vec<String>) -> Option<String> {
    let name = workspace_default
        .map(str::trim)
        .filter(|name| !name.is_empty());
    name.map(|runner| {
        log.push(format!(
            "runner resolved from the workspace default: {runner}"
        ));
        runner.to_string()
    })
}

/// Step 3: the labeled fallback fleet. Always logged — the one
/// resolution step the operator did not choose, so it is visible and
/// never silent.
fn fallback_selection(fallback_default: &str, mut log: Vec<String>) -> RunnerResolution {
    let runner = fallback_default.trim();
    log.push(format!(
        "runner resolved to the labeled fallback fleet: {runner}"
    ));
    RunnerResolution {
        runner: runner.to_string(),
        source: RunnerSource::Fallback,
        log,
    }
}

/// The workspace's default runner for one repo (issue #208): the
/// per-repo `[workspace_runners]` override first (two workspaces with
/// different configured agents sharing one automation each resolve
/// their own runner), else the workspace-flat `runner_default`. `None`
/// is no workspace default — the resolver steps past it to the labeled
/// fallback.
#[must_use]
pub fn workspace_default_for(
    workspaces: &BTreeMap<String, String>,
    repo: &str,
    global_default: &str,
) -> Option<String> {
    let blank = |value: &str| value.trim().is_empty();
    match workspaces.get(repo) {
        Some(entry) if !blank(entry) => return Some(entry.trim().to_string()),
        _ => {}
    }
    match global_default.trim() {
        "" => None,
        runner => Some(runner.to_string()),
    }
}

/// Why one runner resolution was refused (issue #208). `code` is the
/// span-attribute spelling — stable, so a repeated resolution failure
/// carries the identical reason (and the identical trace signature)
/// every time; no member of a restricted fleet is ever substituted for
/// a denied one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessError {
    /// The fleet is restricted, and the resolution carries no principal
    /// to check against (the target names no owner at all — a target
    /// referencing a restricted fleet directly is caught at compile
    /// time; this is the workspace-default's miss).
    NoPrincipal(String),
    /// The fleet is restricted, and the principal is not a member.
    NotAMember { fleet: String, principal: String },
}

impl AccessError {
    /// The stable reason code: `no_principal`, `not_a_member`.
    pub fn code(&self) -> &'static str {
        match self {
            AccessError::NoPrincipal(_) => "no_principal",
            AccessError::NotAMember { .. } => "not_a_member",
        }
    }

    /// The fleet that refused the dispatch (issue #208): both reasons
    /// name it, so the denial's span can carry the fleet beside the
    /// reason.
    pub fn fleet(&self) -> &str {
        match self {
            AccessError::NoPrincipal(fleet) => fleet,
            AccessError::NotAMember { fleet, .. } => fleet,
        }
    }
}

impl fmt::Display for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AccessError::NoPrincipal(fleet) => write!(
                f,
                "the fleet {fleet:?} is restricted, and the resolution carries no principal"
            ),
            AccessError::NotAMember { fleet, principal } => {
                write!(
                    f,
                    "the principal {principal:?} is no member of fleet {fleet:?}"
                )
            }
        }
    }
}

/// The access check for one fleet row (issue #208): `None` is an
/// undeclared name — never a restriction, so the labeled fallback and
/// the fleets of the pre-#208 automations stay reachable. A fleet with
/// no `members` narrows nothing; a restricted one admits only its
/// members.
fn check_fleet(fleet: Option<&RunnerFleet>, principal: Option<&str>) -> Result<(), AccessError> {
    let Some(fleet) = fleet else {
        return Ok(());
    };
    if fleet.members.is_empty() {
        return Ok(());
    }
    let principal = principal.map(str::trim).filter(|value| !value.is_empty());
    let Some(principal) = principal else {
        return Err(AccessError::NoPrincipal(fleet.name.clone()));
    };
    if fleet.members.iter().any(|member| member == principal) {
        return Ok(());
    }
    Err(AccessError::NotAMember {
        fleet: fleet.name.clone(),
        principal: principal.to_string(),
    })
}

/// The access verdict over a whole fleet map (issue #208): the pure
/// half; an undeclared runner never restricts.
pub fn authorize_fleet(
    fleets: &BTreeMap<String, RunnerFleet>,
    runner: &str,
    principal: Option<&str>,
) -> Result<(), AccessError> {
    check_fleet(fleets.get(runner), principal)
}

/// The memoizing resolver the edges hold (issue #208): every fleet
/// read goes through [`RunnerSelector::fleet`], the cache answers the
/// repeats — multiple automations sharing one fleet trigger one
/// underlying read per process, not one per dispatch. `lookups` counts
/// the underlying reads, so a test (and a dashboard read) can prove
/// the dedup.
pub struct RunnerSelector<L: FnMut(&str) -> Option<RunnerFleet>> {
    lookup: L,
    fleets: BTreeMap<String, Option<RunnerFleet>>,
    /// The underlying reads so far — the dedup's evidence.
    pub lookups: u64,
}

impl<L: FnMut(&str) -> Option<RunnerFleet>> RunnerSelector<L> {
    /// A selector over one lookup; the lookup is the only caller of
    /// the fleet's storage.
    pub fn new(lookup: L) -> Self {
        RunnerSelector {
            lookup,
            fleets: BTreeMap::new(),
            lookups: 0,
        }
    }

    /// The fleet named — memoized. `None` for an undeclared name (the
    /// fallback fleet included). One underlying read per name per
    /// process, however many automations ask.
    pub fn fleet(&mut self, name: &str) -> Option<RunnerFleet> {
        if let Some(cached) = self.fleets.get(name) {
            return cached.clone();
        }
        self.lookups += 1;
        let fleet = (self.lookup)(name);
        self.fleets.insert(name.to_string(), fleet.clone());
        fleet
    }

    /// The access check, memoized (issue #208).
    pub fn authorize(&mut self, runner: &str, principal: Option<&str>) -> Result<(), AccessError> {
        let fleet = self.fleet(runner);
        check_fleet(fleet.as_ref(), principal)
    }

    /// Resolve and authorize in one step (issue #208): the resolver's
    /// priority ordering, then the access check through the cache. A
    /// refused resolution resolves to nothing — the caller denies the
    /// dispatch deterministically with [`AccessError::code`], never
    /// stepping to another fleet or a sibling member.
    pub fn resolve_and_authorize(
        &mut self,
        target_runner: Option<&str>,
        workspace_default: Option<&str>,
        fallback_default: &str,
        principal: Option<&str>,
    ) -> Result<RunnerResolution, (RunnerResolution, AccessError)> {
        let resolution = resolve_runner(target_runner, workspace_default, fallback_default);
        match self.authorize(&resolution.runner, principal) {
            Ok(()) => Ok(resolution),
            Err(error) => Err((resolution, error)),
        }
    }
}

/// The dispatch-side selections (issue #208): the factory half of the
/// resolution, carried to the runner side of the house. `targets` is
/// the explicit per-target fleet selection, `owners` the targets'
/// accountable owner emails (issue #126's spelling — the access
/// check's principal where no resolved job owner rides in), `fleets`
/// the declared declarations.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunnerSelection {
    /// Repo full name → the target's explicit fleet selection.
    pub targets: BTreeMap<String, String>,
    /// Repo full name → the target's owner email (issue #126).
    pub owners: BTreeMap<String, String>,
    /// The declared fleets.
    pub fleets: BTreeMap<String, RunnerFleet>,
}

impl RunnerSelection {
    /// The selections of one factory (issue #208): every target with a
    /// `runner` or an `owner` rides in; the fleets as the declarations
    /// spell.
    pub fn from_factory(factory: &Factory) -> Self {
        let mut selection = RunnerSelection {
            fleets: factory.fleet_map(),
            ..RunnerSelection::default()
        };
        for target in &factory.target {
            if let Some(runner) = target
                .runner
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
            {
                selection
                    .targets
                    .insert(target.repo.clone(), runner.to_string());
            }
            if let Some(owner) = target
                .owner
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
            {
                selection
                    .owners
                    .insert(target.repo.clone(), owner.to_string());
            }
        }
        selection
    }

    /// The full resolve-and-authorize for one repo (issue #208), over
    /// the workspace's own maps (the `local.toml` half): the target's
    /// selection, the workspace override and default, and the principal
    /// — `principal` when one rides in (the job's resolved owner, issue
    /// #126), else the target's own configured owner (the manual-run
    /// jobs carry neither a job owner nor anything else). Denied
    /// deterministically (`not_a_member`, `no_principal`), never
    /// re-fleeted and never re-owned by a sibling.
    pub fn resolve_and_authorize<L: FnMut(&str) -> Option<RunnerFleet>>(
        &self,
        selector: &mut RunnerSelector<L>,
        workspaces: &BTreeMap<String, String>,
        default_runner: &str,
        repo: &str,
        principal: Option<&str>,
    ) -> Result<RunnerResolution, (RunnerResolution, AccessError)> {
        let target_runner = self.targets.get(repo).map(String::as_str);
        let workspace_default = workspace_default_for(workspaces, repo, default_runner);
        let workspace_default = workspace_default.as_deref();
        let principal = principal
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .or_else(|| self.owners.get(repo).map(String::as_str));
        selector.resolve_and_authorize(target_runner, workspace_default, FALLBACK_FLEET, principal)
    }
}

#[cfg(test)]
mod tests;
