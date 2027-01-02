//! spiral_core::factory - the factory definition as data (ADR-0001 D9–D11,
//! issue #15, F5).
//!
//! [`Factory`] mirrors `factory/factory.toml`, [`Invariants`] mirrors
//! `factory/invariants.toml`; both deserialise with `serde` + `toml`,
//! rejecting unknown keys, and [`validate`] collects every problem between
//! the two in one report. [`factory_version`] is the FNV-1a 64-bit hash
//! over the sorted `(path, content)` pairs of every file under `factory/`
//! (ADR-0001 D9) - the version stamped on every span.
//!
//! Pure: takes data and returns data. No file is read here; the file side
//! lives in `spiral_store::factory_files` (ADR-0001 D2).

use serde::de;
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// The FNV-1a 64-bit offset basis (the empty hash).
const FNV1A_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// The FNV-1a 64-bit prime.
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// The schema version the current reader and writer carry (ADR-0001
/// D9/D11). Readers accept every schema of the same line they can read
/// `1`..=[`SCHEMA_VERSION`] - and refuse anything newer, so an
/// older file keeps loading until its operator chooses to bump.
pub const SCHEMA_VERSION: u64 = 2;

/// One acting capability's mode (ADR-0001 D10), parsed from the lowercase
/// strings of `factory.toml`: `"off"`, `"shadow"`, `"on"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Does nothing.
    #[default]
    Off,
    /// Decides and records the decision as a span, with no effect.
    Shadow,
    /// Decides and acts.
    On,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Mode::Off => "off",
            Mode::Shadow => "shadow",
            Mode::On => "on",
        };
        f.write_str(name)
    }
}

/// Where a run executes (issue #185): `worktree` (the runner's own
/// checkout worktree), `isolated` (a sandboxed off-tree workspace) or
/// `shared` (a workspace other work shares). Declared in the
/// definition's agent settings and carried on run spans, so the context
/// is an explicit recorded value rather than the one the runner implies
/// by its code position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum RunContext {
    /// The runner's own worktree checkout.
    #[default]
    Worktree,
    /// A sandboxed workspace nothing else shares.
    Isolated,
    /// A workspace other work may share.
    Shared,
}

impl RunContext {
    /// The lowercase name of one context, or `None` - the same
    /// vocabulary [`parse_name`] speaks.
    pub fn name(&self) -> &'static str {
        match self {
            RunContext::Worktree => "worktree",
            RunContext::Isolated => "isolated",
            RunContext::Shared => "shared",
        }
    }

    /// A context from its lowercase name, or `None` for any other
    /// spelling - the vocabulary the definition and the spans speak.
    pub fn parse_name(text: &str) -> Option<RunContext> {
        match text {
            "worktree" => Some(RunContext::Worktree),
            "isolated" => Some(RunContext::Isolated),
            "shared" => Some(RunContext::Shared),
            _ => None,
        }
    }
}

impl fmt::Display for RunContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// How a run's sandbox was allocated (issue #328): `warm` - a sandbox
/// the pool already held and handed out without a provision, `cold` -
/// a sandbox provisioned for this run (a fresh create), or `unknown`
/// no allocation event was recorded (pre-#328 spans, a failed
/// provision, or a run that never asked). Carried on the sandbox
/// lifecycle spans as `attrs.sandbox_allocation`, so the mode is an
/// explicit recorded value rather than inferred from timing or state.
///
/// The span attribute name the vocabulary rides under (issue #328) -
/// one constant so the writer, the fold and the dashboard all speak
/// the same spelling.
pub const ATTR_SANDBOX_ALLOCATION: &str = "sandbox_allocation";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SandboxAllocation {
    /// A sandbox taken from the pool's warm inventory - no provision.
    Warm,
    /// A sandbox provisioned for this run - a cold create.
    Cold,
    /// No allocation event recorded - the default, so pre-#328 records
    /// and unrecorded runs stay distinguishable from a real mode.
    #[default]
    Unknown,
}

impl SandboxAllocation {
    /// The lowercase name of one allocation, or `None` - the same
    /// vocabulary [`parse_name`] speaks.
    pub fn name(&self) -> &'static str {
        match self {
            SandboxAllocation::Warm => "warm",
            SandboxAllocation::Cold => "cold",
            SandboxAllocation::Unknown => "unknown",
        }
    }

    /// An allocation from its lowercase name, or `None` for any other
    /// spelling - the vocabulary the spans speak.
    pub fn parse_name(text: &str) -> Option<SandboxAllocation> {
        match text {
            "warm" => Some(SandboxAllocation::Warm),
            "cold" => Some(SandboxAllocation::Cold),
            "unknown" => Some(SandboxAllocation::Unknown),
            _ => None,
        }
    }
}

impl fmt::Display for SandboxAllocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A duration-typed value (issue #185): whole seconds carried with the
/// human spelling that declared them (`"90s"`, `"10m"`, `"1h"`). The
/// parse accepts single and compound token sequences and whole-second
/// integers; fractional and negative values and anything beyond the
/// 64-second range are refused with their own errors (see
/// [`crate::definition`]), never truncated or interpreted. Equality and
/// the round-trip the export relies on compare the seconds alone: the
/// export serialises one canonical spelling, so any parse of any
/// accepted spelling of the same duration round-trips equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DurationSpec {
    seconds: u64,
}

impl DurationSpec {
    /// A duration from whole seconds.
    pub fn from_seconds(seconds: u64) -> DurationSpec {
        DurationSpec { seconds }
    }

    /// The whole seconds the value carries, compiled into the
    /// second-based budget the runner already enforces.
    pub fn seconds(&self) -> u64 {
        self.seconds
    }
}

impl fmt::Display for DurationSpec {
    /// One canonical spelling: whole hours when divisible, minutes
    /// when divisible, seconds otherwise - `"10m"`, not `"600s"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.seconds.is_multiple_of(3600) && self.seconds > 0 {
            write!(f, "{}h", self.seconds / 3600)
        } else if self.seconds.is_multiple_of(60) && self.seconds > 0 {
            write!(f, "{}m", self.seconds / 60)
        } else {
            write!(f, "{}s", self.seconds)
        }
    }
}

impl Serialize for DurationSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for DurationSpec {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<DurationSpec, D::Error> {
        struct Visitor;
        impl de::Visitor<'_> for Visitor {
            type Value = DurationSpec;
            fn expecting(&self, form: &mut fmt::Formatter<'_>) -> fmt::Result {
                form.write_str("a whole-second duration like \"90s\", \"10m\" or \"1h\"")
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<DurationSpec, E> {
                Ok(DurationSpec::from_seconds(value))
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<DurationSpec, E> {
                if value < 0 {
                    return Err(E::custom(crate::definition::DurationError::negative(
                        value.to_string(),
                    )));
                }
                Ok(DurationSpec::from_seconds(value as u64))
            }
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<DurationSpec, E> {
                if value.fract() != 0.0 {
                    return Err(E::custom(crate::definition::DurationError::fractional(
                        value.to_string(),
                    )));
                }
                match u64::try_from(value as i128) {
                    Ok(seconds) => Ok(DurationSpec::from_seconds(seconds)),
                    Err(_) => Err(E::custom(crate::definition::DurationError::overflow(
                        value.to_string(),
                    ))),
                }
            }
            fn visit_str<E: de::Error>(self, text: &str) -> Result<DurationSpec, E> {
                crate::definition::parse_duration(text).map_err(E::custom)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// The agent-level settings block (issue #185): `[agent]` of
/// `factory.toml` (or a `[[target]]`'s `agent` override), the defaults
/// every target's runs inherit unless overridden. The timeout is a
/// duration; the thinking level names the
/// [`crate::capabilities::EffortLevel`] vocabulary the runner walks;
/// both skips are booleans the runner honours in its setup shape. The
/// credential map never serialises: a definition file carries credential
/// material nowhere (the import omits it with a migration hint and the
/// export cannot write it back, the pitfall the re-export path refuses).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSettings {
    /// The per-run timeout the agent's attempts inherit, as a
    /// duration (`"90m"`, or a whole-second integer). Absent leaves
    /// the run budget the definition already spends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<DurationSpec>,
    /// The instructions appended to the run's prompt. Absent means
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additional_instructions: Option<String>,
    /// The requested thinking level - one of `minimal`/`low`/
    /// `medium`/`high` (`validate` refuses any other name, the
    /// vocabulary [`crate::capabilities::EffortLevel::parse_name`]
    /// carries). Absent leaves the run level-free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    /// The oldest agent CLI the runs accept (issue #5060), as
    /// `major.minor.patch`. Absent means any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_cli_version: Option<String>,
    /// The context runs execute in (issue #185). Absent is
    /// [`RunContext::Worktree`] - the pre-#185 posture, the runner's
    /// own worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
    /// The setup commands the runner would run are skipped for these
    /// runs. `None` is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_setup_commands: Option<bool>,
    /// The runner skips its repository checkout step for these runs
    /// (the workspace is already checked out). `None` is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_repository_checkout: Option<bool>,
    /// The credential binding the run names (issue #357): the
    /// identifier the run's `run_override` resolution candidate carries
    /// the credential the run's definition pins by name, never its
    /// value. `None` leaves the run to the remaining sources (the saved
    /// secret, the connected account, the environment default), the
    /// resolution contract's order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_binding: Option<String>,
    /// The agent's stored credential selections the runtime may attach
    /// (the secret store's selections) - the runtime data the
    /// definition never round-trips: `#[serde(skip)]` cannot parse from
    /// a file - the import reports credential-shaped keys - and cannot
    /// export, so `Factory::to_toml` and every other re-export path
    /// structurally carry no credentials (issue #185's pitfall 2).
    #[serde(skip)]
    pub credentials: BTreeMap<String, String>,
}

impl AgentSettings {
    /// Whether the block names nothing: the definition carries no
    /// agent settings at all (`[[target]]` overrides keep their
    /// place). The runtime-injected credentials never count as present.
    pub fn is_absent(&self) -> bool {
        self.timeout.is_none()
            && self.additional_instructions.is_none()
            && self.thinking_level.is_none()
            && self.min_cli_version.is_none()
            && self.run_context.is_none()
            && self.skip_setup_commands.is_none()
            && self.skip_repository_checkout.is_none()
            && self.credential_binding.is_none()
    }

    /// One resolved block: the override's named fields win, the base's
    /// carry every field it leaves unset - the inherit-unless-overridden
    /// rule behind the `[[target]]` `agent` block. The credential maps
    /// merge, the override winning on shared names.
    pub fn resolve(base: &AgentSettings, over: &AgentSettings) -> AgentSettings {
        let mut credentials = base.credentials.clone();
        for (name, value) in &over.credentials {
            credentials.insert(name.clone(), value.clone());
        }
        AgentSettings {
            timeout: over.timeout.or(base.timeout),
            additional_instructions: over
                .additional_instructions
                .clone()
                .or_else(|| base.additional_instructions.clone()),
            thinking_level: over
                .thinking_level
                .clone()
                .or_else(|| base.thinking_level.clone()),
            min_cli_version: over
                .min_cli_version
                .clone()
                .or_else(|| base.min_cli_version.clone()),
            run_context: over.run_context.or(base.run_context),
            skip_setup_commands: over.skip_setup_commands.or(base.skip_setup_commands),
            skip_repository_checkout: over
                .skip_repository_checkout
                .or(base.skip_repository_checkout),
            credential_binding: over
                .credential_binding
                .clone()
                .or_else(|| base.credential_binding.clone()),
            credentials,
        }
    }

    /// The compiled whole seconds of the block's timeout, or `None` -
    /// the value the runner's existing second-based budget enforces
    /// when the definition carries one.
    pub fn timeout_seconds(&self) -> Option<u64> {
        self.timeout.map(|duration| duration.seconds())
    }

    /// The context runs execute in: the named value, or
    /// [`RunContext::Worktree`] - the posture a definition without
    /// agent settings keeps (issue #185).
    pub fn effective_run_context(&self) -> RunContext {
        self.run_context.unwrap_or_default()
    }
}

/// Launch permission mode for a coding-agent run (issue #2200), resolved
/// from the factory definition plus a per-issue override. Only
/// [`PermissionMode::FullAccess`] authorizes the full-access launch
/// environment overlay; every other mode runs unescalated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum PermissionMode {
    /// The agent asks before privileged actions (the safe default).
    #[default]
    #[serde(rename = "ask")]
    Ask,
    /// Read-only access, no privileged writes.
    #[serde(rename = "read-only")]
    ReadOnly,
    /// No tool execution.
    #[serde(rename = "tool-free")]
    ToolFree,
    /// Model discovery only.
    #[serde(rename = "model-discovery")]
    ModelDiscovery,
    /// Full-access launch environment and tool permissions.
    #[serde(rename = "full-access")]
    FullAccess,
}

impl PermissionMode {
    /// The canonical lowercase spelling used on spans, env and relay tags.
    pub fn as_str(self) -> &'static str {
        match self {
            PermissionMode::Ask => "ask",
            PermissionMode::ReadOnly => "read-only",
            PermissionMode::ToolFree => "tool-free",
            PermissionMode::ModelDiscovery => "model-discovery",
            PermissionMode::FullAccess => "full-access",
        }
    }

    /// Parse a mode name (`ask`, `read-only`, `tool-free`,
    /// `model-discovery`, `full-access`; `_` accepted for `-`, ASCII
    /// case-insensitive). Anything else is `None` — callers fail closed.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "ask" => Some(PermissionMode::Ask),
            "read-only" => Some(PermissionMode::ReadOnly),
            "tool-free" => Some(PermissionMode::ToolFree),
            "model-discovery" => Some(PermissionMode::ModelDiscovery),
            "full-access" => Some(PermissionMode::FullAccess),
            _ => None,
        }
    }

    /// Whether this mode authorizes the full-access launch grant.
    pub fn authorizes_full_access(self) -> bool {
        matches!(self, PermissionMode::FullAccess)
    }

    /// Restrictiveness rank (lower is more restricted). Used to combine
    /// multiple overrides so a later override can never escalate.
    pub fn restrictiveness_rank(self) -> u8 {
        match self {
            PermissionMode::ModelDiscovery => 0,
            PermissionMode::ToolFree => 1,
            PermissionMode::ReadOnly => 2,
            PermissionMode::Ask => 3,
            PermissionMode::FullAccess => 4,
        }
    }

    /// The more restrictive of two modes — combining overrides never
    /// escalates a run past what either override allowed.
    pub fn narrower(self, other: Self) -> Self {
        if self.restrictiveness_rank() <= other.restrictiveness_rank() {
            self
        } else {
            other
        }
    }
}

impl fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolve the effective launch permission mode from the factory's
/// `modes.intake` capability and an optional per-issue override.
///
/// Base mapping: `off` -> `ask`, `shadow` -> `read-only`, `on` ->
/// `full-access`. A restricted per-issue override always narrows the run
/// to that restricted mode; a `full-access` override is honored only when
/// the factory's `intake` capability is itself `on`, and otherwise fails
/// closed to `ask` — an issue label can never escalate an off/shadow
/// factory to full access.
pub fn resolve_permission_mode(
    factory: &Factory,
    override_mode: Option<PermissionMode>,
) -> PermissionMode {
    resolve_permission_mode_for(factory.modes.intake, override_mode)
}

/// The [`resolve_permission_mode`] rule over a single capability [`Mode`],
/// for callers that hold the mode as data (`modes_map` strings).
pub fn resolve_permission_mode_for(
    intake_mode: Mode,
    override_mode: Option<PermissionMode>,
) -> PermissionMode {
    match override_mode {
        None => match intake_mode {
            Mode::Off => PermissionMode::Ask,
            Mode::Shadow => PermissionMode::ReadOnly,
            Mode::On => PermissionMode::FullAccess,
        },
        Some(PermissionMode::FullAccess) => {
            if intake_mode == Mode::On {
                PermissionMode::FullAccess
            } else {
                PermissionMode::Ask
            }
        }
        Some(restricted) => restricted,
    }
}

/// The `[modes]` table of `factory.toml` (ADR-0001 D10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Modes {
    pub verify: Mode,
    pub release: Mode,
    pub rollback: Mode,
    pub improve: Mode,
    pub intake: Mode,
    /// The delivery-quality sweep (spiral #91): off | shadow | on. Optional
    /// key; new factories default to off.
    #[serde(default)]
    pub delivery: Mode,
    /// The CI optimizer's ladder (issue #118): `off` runs no optimizer,
    /// `shadow` classifies and records the selection while the daemon
    /// still runs full CI, `on` dispatches the selected jobs. Optional
    /// key; factories default to off. A promotion of this ladder does
    /// not touch any other capability's mode or the `[promotion]` gate
    /// (issue #118 pitfall 2).
    #[serde(default)]
    pub optimize: Mode,
    /// The script-automation ladder (issue #201): `off` refuses every
    /// script step, `shadow` runs scripts with their mutating SDK
    /// operations as recorded rehearsals (no effect), `on` runs
    /// scripts with exactly the permissions of the invoking task.
    /// Optional key; factories default to off.
    #[serde(default)]
    pub script: Mode,
    /// The stage-action catalog (issue #188): `off` makes the stage
    /// moves callable by no one, `shadow` appends the recorded decision
    /// without folding it, `on` moves. Optional key; factories default
    /// to off, so an old definition never opens the write path.
    #[serde(default)]
    pub stage: Mode,
    /// The dependency-vulnerability scanner (issue #287): `off` scans
    /// nothing, `on` scans every successful run's worktree for
    /// lockfile advisories and records `security_finding` spans.
    /// Optional key; factories default to off, so an old definition
    /// never queries the advisory database.
    #[serde(default)]
    pub scan: Mode,
    /// The compaction-safe result-delivery ladder (issue #1966): `off`
    /// delivers child results verbatim (today's leak), `shadow` folds
    /// and records the `result_digest_delivered` decision spans while
    /// the parent still receives the verbatim payload, `on` delivers
    /// only the batched digest - summaries plus trace-store references,
    /// never verbatim child payload - and parks the parent across the
    /// wake window. Optional key; factories default to off, so a
    /// shipped definition needs no edit before it opts in.
    #[serde(default)]
    pub result_delivery: Mode,
    /// The agent-run archival ladder (issue #2115): `off` refuses every
    /// run's archival request, `shadow` evaluates the guards (ownership,
    /// idle work, result restriction) and answers the decision without
    /// appending anything, `on` archives the item when the guards pass.
    /// Optional key; factories default to off, so a shipped definition
    /// never opens the write path before it opts in.
    #[serde(default)]
    pub agent_archive: Mode,
    /// The owner-notification outbox (issue #1594): `off` records
    /// nothing, `shadow` resolves the owner destination and records the
    /// message without sending (the promotion evidence), `on` delivers.
    /// Optional key; factories default to off.
    #[serde(default)]
    pub outbox: Mode,
    /// The isolated desktop provider (issue #1561): `off` provisions
    /// no desktops, `shadow` runs the host detection and validates the
    /// budgets while no VM starts, `on` provisions a desktop per
    /// requesting run. Optional key; factories default to off.
    #[serde(default)]
    pub desktop: Mode,
    /// The subagent concurrency ladder (issue #4682): `off` spawns no
    /// subagents, `shadow` records the spawn/finish/claim decisions
    /// the supervisor makes - the parent's shared child-inbox lookup
    /// resolves once per change and serves every finisher - while no
    /// gated action runs, `on` runs the subagents, inboxes and
    /// permission permits under the parent run: the shared child-inbox
    /// lookup refreshes outside the permit, claims land exactly once,
    /// and terminal inboxes compact. Optional key; factories default
    /// to off, so a shipped definition needs no edit before it opts
    /// in.
    #[serde(default)]
    pub subagent: Mode,
}

/// The `[promotion]` table of `factory.toml` (ADR-0001 D10): how many
/// consecutive shadow decisions promote a mode to `on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Promotion {
    pub after: u64,
}

/// The `[budgets]` table of `factory.toml` (ADR-0001 D9): the spend limits
/// that may not exceed their `invariants.toml` ceilings (D11). The two
/// intake keys (issue #40, ADR-0001 D1) are rate knobs, not spend, so they
/// carry defaults instead of ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budgets {
    pub retries_per_item: u64,
    pub run_minutes: u64,
    pub runs_per_hour: u64,
    /// The per-item minutes a re-trigger waits before it may enqueue
    /// again (issue #40; default 420, the daemon's effective value).
    #[serde(default = "default_cooldown_seconds")]
    pub cooldown_seconds: u64,
    /// The intake queue capacity: at this many pending jobs a new one is
    /// dropped (`queue_full_drop`, issue #40; default 12).
    #[serde(default = "default_max_pending")]
    pub max_pending: u64,
    /// The wall-clock ceiling of ONE script step's run, in seconds
    /// (issue #201; default 30).
    #[serde(default = "default_script_seconds")]
    pub script_seconds: u64,
    /// The SDK-operation budget of ONE script step's run: how many
    /// `spiral.*` calls a script may make (issue #201; default 200).
    #[serde(default = "default_script_operations")]
    pub script_operations: u64,
    /// The fine-grained wall-clock deadline one shell command inside a
    /// run carries when the agent does not bound it itself (issue
    /// #285; default 300). The prompt contract names it, the builder
    /// environment carries it, and the guard's rewrites impose it - a
    /// hang one command long, never a hang to the attempt ceiling.
    #[serde(default = "default_command_deadline_seconds")]
    pub command_deadline_seconds: u64,
    /// The maximum decompressed size for artifacts (issue #348). During
    /// artifact unpacking, if the inflated output exceeds this budget, the
    /// decompression is aborted early to prevent memory exhaustion. Default
    /// 1 GiB.
    #[serde(default = "default_max_artifact_inflated_bytes")]
    pub max_artifact_inflated_bytes: u64,
    /// The most desktops running at once across all runs (issue
    /// #1561; default 2). Zero refuses every provision.
    #[serde(default = "default_max_desktops")]
    pub max_desktops: u64,
    /// The total disk every running desktop may hold, in bytes (issue
    /// #1561; default 20 GiB). Zero refuses every provision.
    #[serde(default = "default_desktop_disk_bytes")]
    pub desktop_disk_bytes: u64,
    /// How long one desktop boot may take, in seconds (issue #1561;
    /// default 120). Zero refuses every provision.
    #[serde(default = "default_desktop_boot_seconds")]
    pub desktop_boot_seconds: u64,
}

/// The default of the optional `[budgets]` `cooldown_seconds` (issue #40).
fn default_cooldown_seconds() -> u64 {
    420
}

/// The default of the optional `[budgets]` `max_pending` (issue #40).
fn default_max_pending() -> u64 {
    12
}

/// The default of the optional `[budgets]` `script_seconds` (issue #201).
fn default_script_seconds() -> u64 {
    30
}

/// The default of the optional `[budgets]` `script_operations` (issue #201).
fn default_script_operations() -> u64 {
    200
}

/// The default of the optional `[budgets]` `command_deadline_seconds`
/// (issue #285): [`crate::cmd_safety::DEFAULT_COMMAND_DEADLINE_SECS`].
fn default_command_deadline_seconds() -> u64 {
    crate::cmd_safety::DEFAULT_COMMAND_DEADLINE_SECS
}

/// The default of the optional `[budgets]` `max_artifact_inflated_bytes` (issue #348).
/// Default: 1 GiB (1_073_741_824 bytes).
fn default_max_artifact_inflated_bytes() -> u64 {
    1_073_741_824
}

/// The default of the optional `[budgets]` `max_desktops` (issue #1561):
/// two desktops at once.
fn default_max_desktops() -> u64 {
    2
}

/// The default of the optional `[budgets]` `desktop_disk_bytes`
/// (issue #1561): 20 GiB across every running desktop.
fn default_desktop_disk_bytes() -> u64 {
    20 * 1024 * 1024 * 1024
}

/// The default of the optional `[budgets]` `desktop_boot_seconds`
/// (issue #1561): 120 seconds to boot one desktop.
fn default_desktop_boot_seconds() -> u64 {
    120
}

/// The `[usage_windows]` table of `factory.toml` (issue #1866): the usage-window
/// definitions that usage credits may be scoped to. Each window has an ID and a
/// reset cadence (e.g., "daily", "weekly", "monthly"). Absent means no windows are
/// declared - all credits are all-scope by default, so an existing factory needs
/// no edit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageWindow {
    /// The unique identifier of this usage window (e.g., "monthly-reset-2026-12").
    pub id: String,
    /// The reset cadence of this window (e.g., "daily", "weekly", "monthly").
    pub reset_cadence: String,
}

/// The `[usage_windows]` table of `factory.toml` (issue #1866): a list of
/// usage-window definitions. Each window has an ID and a reset cadence.
/// Absent means no windows are declared - all credits are all-scope by default,
/// so an existing factory needs no edit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageWindows {
    /// The list of usage-window definitions.
    #[serde(default)]
    pub windows: Vec<UsageWindow>,
}

impl UsageWindows {
    /// Check if this table is absent (empty windows list).
    pub fn is_absent(&self) -> bool {
        self.windows.is_empty()
    }

    /// Extract the list of window IDs for validation and scope normalization.
    pub fn window_ids(&self) -> Vec<String> {
        self.windows.iter().map(|w| w.id.clone()).collect()
    }
}

/// The `[switch]` table of `factory.toml` (issue #199): the workspace
/// model-source switch's manifest face. `enrolled` marks the workspace
/// as eligible - validated alongside the targets and budgets below -
/// and the optional `source` declares the workspace's model source as
/// the switch state seeds from it. Optional everywhere: a table absent
/// is `enrolled = false`, no source, so an existing factory needs no
/// edit and its switch stays inert.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchManifest {
    /// The workspace enrollment flag (issue #199).
    #[serde(default)]
    pub enrolled: bool,
    /// The declared model source (`provider/model`, a `models.chain`
    /// entry; checked by [`validate`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl SwitchManifest {
    /// Whether the table is absent in every field (the pre-#199
    /// default).
    pub fn is_absent(manifest: &Self) -> bool {
        !manifest.enrolled && manifest.source.is_none()
    }
}

/// The `[models]` table of `factory.toml`: the model chain, first usable
/// first (ADR-0001 D9), the requested reasoning effort per model
/// (issue #105) - keyed by the chain-entry text (`provider/model`),
/// the level's name as the value - the effort and advisor defaults the
/// whole pipeline runs at with their per-step overrides (issue #213),
/// plus the funding routes (issue #254) and the legacy aliases. A level
/// the catalog cannot prove for the model is never sent as named: the
/// runner downgrades it, with the warning logged (the documented
/// posture).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Models {
    pub chain: Vec<String>,
    /// Chain entries held out of dispatch without losing their place
    /// (issue #5115). Each must name a `models.chain` entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused: Vec<String>,
    /// The models the verifier (the independent review of a pull
    /// request) runs on, tried in order (issue #4971). Independent of
    /// `chain`; absent, the verifier keeps the chain's first two.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verify: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub efforts: BTreeMap<String, String>,
    /// The pipeline-level default reasoning effort (issue #213): the
    /// level every agent step runs at when its chain entry names no
    /// override in `efforts`. Absent means no default - the run falls
    /// through to the harness's own default. One of
    /// `minimal`/`low`/`medium`/`high` (checked by [`validate`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The pipeline-level default advisor model (issue #213): the model
    /// identifier every agent step's harness invocation carries as its
    /// advisor when the step names no override in `advisors`. Absent
    /// means no advisor - the step runs without one. An open
    /// string identifier (never empty; checked by [`validate`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor: Option<String>,
    /// The per-step advisor overrides (issue #213), keyed by the
    /// chain-entry text, spell-wise the map `efforts` is: the step's
    /// harness invocation consults this one when present, the pipeline
    /// default otherwise. A key must name a `models.chain` entry
    /// (checked by [`validate`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub advisors: BTreeMap<String, String>,
    /// The providers' funding routes (issue #254), keyed by the
    /// `provider/model` ref's provider part, one of
    /// `subscription`/`hosted`/`byok` (case-insensitive) as the value.
    /// A provider the table does not name is hosted; the empty chain
    /// entry (the builder's default) needs no name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub routes: BTreeMap<String, String>,
    /// The legacy aliases (issue #254): a bare model name (no `provider`
    /// part, the chains of old definitions spell some models so) mapped
    /// to the canonical `provider/model` text it dispatches as. The
    /// dispatch-time resolution ([`crate::model_fallback`]) walks these,
    /// one hop at a time; an aliased bare name is one error for an
    /// explicit selection and a tolerated legacy entry for the chain.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub aliases: BTreeMap<String, String>,
}

impl Models {
    /// The pinned verifier models without the paused ones; `None` when
    /// the table pins none.
    pub fn pinned_verifiers(&self) -> Option<Vec<String>> {
        (!self.verify.is_empty())
            .then(|| crate::model_fallback::active_chain(&self.verify, &self.paused))
    }

    /// The resolved reasoning effort of one agent step, the chain entry
    /// the step dispatches as (issue #213): the step-level override
    /// (`efforts[entry]`) wins, the pipeline default (`effort`) fills
    /// the gap, and neither naming one is the harness's own default.
    /// The parse is strict - a name the vocabulary does not carry would
    /// have failed [`validate`] already; this parses again belt and
    /// braces and answers `None` for an unparseable default, never a
    /// silently invented level.
    pub fn resolved_effort(&self, entry: &str) -> Option<crate::capabilities::EffortLevel> {
        self.efforts
            .get(entry)
            .map(String::as_str)
            .or(self.effort.as_deref())
            .and_then(crate::capabilities::EffortLevel::parse_name)
    }

    /// The resolved advisor model of one agent step, the chain entry the
    /// step dispatches as (issue #213): the step-level override
    /// (`advisors[entry]`) wins, the pipeline default (`advisor`) fills
    /// the gap, and neither naming one is no advisor at all.
    pub fn resolved_advisor(&self, entry: &str) -> Option<&str> {
        self.advisors
            .get(entry)
            .map(String::as_str)
            .or(self.advisor.as_deref())
    }
}

/// The `models.verify` entries (issue #4971): each a `models.chain`
/// entry, or a `provider/model` ref of a provider the workspace already
/// names (in the chain or in `[[providers]]`).
fn verifier_model_errors(factory: &Factory) -> Vec<String> {
    let models = &factory.models;
    let provider = |text| crate::capabilities::parse_model_ref(text).map(|(provider, _)| provider);
    let mut providers: Vec<&str> = models.chain.iter().filter_map(|m| provider(m)).collect();
    providers.extend(factory.providers.iter().map(|p| p.name.as_str()));
    let mut errors: Vec<String> = models
        .verify
        .iter()
        .filter(|entry| {
            !models.chain.contains(entry)
                && !provider(entry).is_some_and(|p| providers.contains(&p))
        })
        .map(|entry| {
            format!(
                "factory.toml: models.verify entry {entry:?} is not permitted here - name a \
                 models.chain entry or a provider/model of a provider the chain or \
                 [[providers]] declares"
            )
        })
        .collect();
    if models
        .pinned_verifiers()
        .is_some_and(|left| left.is_empty())
    {
        errors.push("factory.toml: every models.verify entry is paused".into());
    }
    errors
}

/// The `[outbox]` table of `factory.toml` (issue #1594): how an owner
/// notification is delivered and what the owner-facing message is. The
/// mode gate lives in `[modes]`; this table carries the channel choice and
/// the endpoint the mode reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outbox {
    /// The channel every owner notification goes through - `"feishu"` or
    /// `"telegram"` today. This is the channel's *name*, not its secret:
    /// the webhook URL and the bot token live in the environment
    /// (`SPIRAL_FEISHU_WEBHOOK_URL` / `SPIRAL_TELEGRAM_BOT_TOKEN`), the
    /// per-owner destination lives in the pairing record - never in this
    /// file.
    pub channel: String,
    /// A non-secret label for the endpoint the channel sends to - the
    /// webhook's name in Feishu, the bot's username in Telegram. It is
    /// recorded for humans and audits; the dispatcher reads the secret
    /// from the environment and the destination from the pairing record,
    /// never from this file.
    pub endpoint: String,
}

/// The `[alerting]` table (issue #5169): repeat alerts for a question
/// nobody answers. Off unless `enabled = true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alerting {
    #[serde(default)]
    pub enabled: bool,
    /// Minutes between repeat alerts, 1 to 1440.
    pub repeat_minutes: u64,
    /// Repeat alerts sent before the escalation target hears, 1 to 100.
    pub escalate_after: u64,
    /// The owner whose paired `spiral outbox` channel is the escalation
    /// target.
    pub escalate_to: String,
}

/// The signal an alert rule watches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertSignal {
    /// The intake relay's stream.
    #[default]
    StreamHealth,
}

/// One `[[alert]]` of `factory.toml` (issue #5240): the signal is
/// unhealthy for a share of a trailing window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertRule {
    pub name: String,
    #[serde(default)]
    pub signal: AlertSignal,
    /// 1 to 1440 (default 30).
    #[serde(default = "default_alert_window")]
    pub window_minutes: u64,
    /// The unhealthy share of the window that fires, 1 to 100 (default 50).
    #[serde(default = "default_alert_fire")]
    pub fire_percent: u64,
    /// A firing rule clears at or under this share; below `fire_percent`
    /// (default half of it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_percent: Option<u64>,
    #[serde(default = "default_alert_enabled")]
    pub enabled: bool,
}

impl AlertRule {
    /// The share a firing rule clears at.
    #[must_use]
    pub fn clear_at(&self) -> u64 {
        self.clear_percent.unwrap_or(self.fire_percent / 2)
    }
}

fn default_alert_window() -> u64 {
    30
}

fn default_alert_fire() -> u64 {
    50
}

fn default_alert_enabled() -> bool {
    true
}

/// The `[release]` table of `factory.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub quiet_minutes: u64,
}

/// The `[watch]` table of `factory.toml` (issue #34): the post-release
/// watch window and the health thresholds the window is judged by
/// (ADR-0001 D7). The optional keys default to `30`, `3` and `0.8`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Watch {
    /// How long the watch watches one release, in minutes.
    pub minutes: u64,
    /// The seconds between two health probes (default 30).
    #[serde(default = "default_watch_interval_seconds")]
    pub interval_seconds: u64,
    /// How many probes in a row failing means the health is degraded
    /// right away, window open or not (default 3).
    #[serde(default = "default_watch_fail_threshold")]
    pub fail_threshold: u64,
    /// The smallest share of successful probes a finished window may
    /// end with (default 0.8).
    #[serde(default = "default_watch_min_success_rate")]
    pub min_success_rate: f64,
}

/// The defaults of the optional `[watch]` keys (issue #34).
fn default_watch_interval_seconds() -> u64 {
    30
}
fn default_watch_fail_threshold() -> u64 {
    3
}
fn default_watch_min_success_rate() -> f64 {
    0.8
}

/// The `[improve]` table of `factory.toml` (ADR-0001 D9). The optional
/// keys default to `3`, `30`, `24` and `0.1` (issues #37, #38).
/// (`Eq` is gone since issue #38: `guard_delta` carries a ratio.)
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Improve {
    pub max_open: u64,
    pub trial_items: u64,
    /// The smallest count a failure signature must reach before the
    /// engine analysis proposes it (issue #37; default 3).
    #[serde(default = "default_improve_min_count")]
    pub min_count: u64,
    /// The analysis window: the spans of the last N work items
    /// (issue #37; default 30).
    #[serde(default = "default_improve_window_items")]
    pub window_items: u64,
    /// The pause between two analysis passes, in hours (issue #37;
    /// default 24) - `spiral run` starts an analysis at most once per
    /// this much, read from the last `analysis_run` span.
    #[serde(default = "default_improve_every_hours")]
    pub every_hours: u64,
    /// The guard slack of the improvement experiments (issue #38;
    /// default 0.1): how much a guard metric may regress, as an absolute
    /// difference, before the trial reverts.
    #[serde(default = "default_improve_guard_delta")]
    pub guard_delta: f64,
}

/// The defaults of the optional `[improve]` keys (issues #37, #38).
fn default_improve_min_count() -> u64 {
    3
}
fn default_improve_window_items() -> u64 {
    30
}
fn default_improve_every_hours() -> u64 {
    24
}
fn default_improve_guard_delta() -> f64 {
    0.10
}

/// The frozen paths of one file (ADR-0001 D11). `factory.toml` declares
/// which paths the factory treats as frozen; `invariants.toml` holds the
/// frozen list itself, and every path there must also be declared in
/// `factory.toml` - the factory may not drop a frozen path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frozen {
    pub paths: Vec<String>,
}

/// The `[ci]` table of `factory.toml` (issue #118): the CI optimizer's
/// path-matching rules, versioned and auditable with the rest of the
/// definition (ADR-0001 D9). The classifier ([`crate::ci`]) reads these
/// globs ([`crate::ci::glob_match`]): a path matching no list is
/// unclassified, and an unclassified path folds its diff to `mixed` -
/// full CI (fail closed). An absent `[ci]` table means every list
/// empty, so every diff is full CI: the optimizer can never narrow what
/// this file's rules do not name.
///
/// A path two lists share answers to the stricter category: security
/// allowlist first, then manifest, code, config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ci {
    /// Globs of application-code paths.
    #[serde(default)]
    pub code_paths: Vec<String>,
    /// Globs of configuration paths: dependency pins, feature flags,
    /// build settings, tokens, prompt templates.
    #[serde(default)]
    pub config_paths: Vec<String>,
    /// Globs of workspace-manifest paths: the files that declare check
    /// identifiers and build targets.
    #[serde(default)]
    pub manifest_paths: Vec<String>,
    /// The security allowlist (issue #118 pitfall 1): globs of the
    /// config paths a diff may not narrow CI around - the workflow
    /// files, gate scripts and compliance definitions full CI runs on.
    /// Any diff touching one classifies `mixed` and runs full CI. Not
    /// empty when the `[ci]` table is present (checked by
    /// [`validate`]).
    #[serde(default)]
    pub security_paths: Vec<String>,
}

/// The `[diff_guard]` table of `factory.toml` (issue #243): the
/// diff-size guardrail pre-check's configuration. `max_diff_lines` is
/// the changed-line ceiling (added plus deleted) a run's changeset may
/// measure before it is refused publication; `exclude_paths` holds the
/// glob paths whose churn (lock files, generated snapshots) never
/// counts toward it. Absent is the default: 2000 counted lines and the
/// module's lock/snapshot patterns (`spiral_core::diff_guard`) - an
/// existing factory needs no edit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffGuard {
    /// The counted-lines ceiling. Absent (the default) is 2000; `0` is
    /// the kill switch - every measured line fails, only an empty diff
    /// passes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_diff_lines: Option<u64>,
    /// The glob paths (the `crate::ci::glob_match` semantics shared by
    /// every factory glob) a diff line never counts behind. Absent is
    /// the module's default list; `Some(empty)` - the table's field
    /// written as an empty list - turns every exclusion off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_paths: Option<Vec<String>>,
}

impl DiffGuard {
    /// Whether the section narrows anything: `true` when neither field
    /// is named, so the definition is the module default.
    pub fn is_absent(&self) -> bool {
        self.max_diff_lines.is_none() && self.exclude_paths.is_none()
    }
}

/// One `[[target]]` of `factory.toml` (ADR-0001 D9): a repository the
/// factory works on, `repo` in `owner/name` form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub repo: String,
    pub default_branch: String,
    /// How releases are cut (`tag` today) - an open string.
    pub release: String,
    pub cd: bool,
    /// The glob paths whose changes need a soak period before release
    /// (issue #33, ADR-0001 D7). A merged item whose pull request
    /// touched any of these paths may only ship after a `soak_passed`
    /// span marks it soaked. Absent means no soak (the default).
    #[serde(default)]
    pub soak_paths: Vec<String>,
    /// The workflow file name that deploys the release (issue #34,
    /// ADR-0001 D7), e.g. `deploy.yml`. A target with a deploy workflow
    /// is watched after `release_published`; `None` means no deploy, so
    /// no watch. Absent means no deploy workflow (the default).
    #[serde(default)]
    pub deploy_workflow: Option<String>,
    /// The workflow input name that takes the tag to (re)deploy, used by
    /// the rollback dispatch (issue #34). Absent means rollback is not
    /// wired, so a degraded window can only open an issue.
    #[serde(default)]
    pub rollback_input: Option<String>,
    /// The target's accountable owner (issue #126), written as an **email
    /// address** - the portable spelling, never an opaque internal
    /// account id. Absent means the target names no owner (the default),
    /// so a pre-#126 factory needs no edit. A present owner is
    /// validated at load time (`validate`) and resolved against the
    /// account directory (active membership, a human account, a
    /// connected subscription; `spiral_core::owners`); a value that is
    /// not an email is rejected, never silently substituted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The runner fleet the target's runs dispatch to (issue #208):
    /// the target's explicit selection - the resolved priority's step
    /// 1, ahead of the workspace's own configuration and the labeled
    /// fallback. Optional; absent means the workspace decides. A name
    /// must be one of the `[[runner_fleets]]` declarations (`validate`),
    /// so a fleet typo is a configuration error, never a silent
    /// reassignment at dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    /// The human review gate (issue #129): `true` holds every merge of
    /// this target between a passed verification and a live human
    /// approval (the item sits in the `ReviewPending` state). Optional;
    /// absent means no gate - exactly the pre-#129 behavior - so an
    /// existing factory needs no edit.
    #[serde(default)]
    pub human_review: bool,
    /// The reviewer pool the gate assigns from (issue #129), primary
    /// first: the first member that validates (a factory-trusted author,
    /// never a bot) is the assigned reviewer, the next valid one is the
    /// fallback. Optional; empty means no reviewer configured.
    #[serde(default)]
    pub reviewers: Vec<String>,
    /// The target's diff-size ceiling override (issue #243): different
    /// repositories carry different diff budgets. Absent means no
    /// override - the `[diff_guard]` table's (or the default's)
    /// ceiling decides this target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_diff_lines: Option<u64>,
    /// The target's confidence gate (issue #211): what "safe to merge"
    /// means for this target - a minimum confidence score, required
    /// checks, a required verifier verdict, a risk ceiling, and the
    /// reporting mode. Absent means no target override - the
    /// factory-wide `[confidence_gate]` table (or none) decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence_gate: Option<crate::confidence_gate::ConfidenceGatePolicy>,
    /// The line's automation identifier (issue #196): a **parameterized
    /// template** - every `{{name}}` is resolved with the line's own
    /// parameters at use time (at minimum `line`, the target's
    /// `owner/name`). Absent means the line stamps no automation id.
    /// A literal value (no placeholder at all) is rejected by
    /// [`validate`]: a literal id reused across lines misroutes (the
    /// parameterization is the point), so sharing one automation
    /// configuration across lines is expressed by the same template on
    /// each, never a pasted id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_automation_id: Option<String>,
    /// The target's own agent-settings override (issue #185): every
    /// field the target names replaces the `[agent]` default's; every
    /// field it leaves unset is inherited ([`AgentSettings::resolve`]).
    /// Absent means no override - the target runs exactly the
    /// definition-wide agent settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentSettings>,
    /// The target's own identity override (issue #291): the target's
    /// fields fill the definition-wide `[identity]` table's (a
    /// repository's commits carry the target's pair where the target
    /// names one, the definition's otherwise). Absent means no
    /// override - the definition-wide table (and then the settings
    /// store's entry) decides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::git_identity::IdentityConfig>,
    /// The target's plugin and extension references (issue #293): the
    /// external code sources the target's runs depend on, each with its
    /// source identifier, an optional revision pin and an optional
    /// secret reference. Absent (or empty) means none - every run of a
    /// target before the feature, and one without external
    /// dependencies, dispatches exactly as before. The references are
    /// validated at definition load ([`validate`], grammar and schema;
    /// the catalog's resolvability at `spiral factory check` and the
    /// daemon's load), at job insertion and at the dispatch itself
    /// ([`crate::plugins`]) - never lazily at execution.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<crate::plugins::PluginRef>,
}

/// The `[review_thresholds]` table of `factory.toml` (issue #196): the
/// review-gate thresholds the definition declares. Both fields are
/// optional, either one names the table present, and `validate` refuses
/// a table that names neither (an empty table is a mistake, not a
/// wildcard). Declaring a field is what makes settings sync write it -
/// a threshold the definition does not declare is never touched
/// (issue #196's preserve rule).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewThresholds {
    /// The approvals an item's review round needs before the gate lets
    /// an auto-merge through. Absent means the threshold is not
    /// declared here. Zero is refused by [`validate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_approvals: Option<u64>,
    /// The change requests that park the item (the ReviewPending state
    /// holds until a human re-opens). Absent means not declared here.
    /// Zero is refused by [`validate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub park_rejections: Option<u64>,
}

impl ReviewThresholds {
    /// Whether the table names anything at all: `false` when both
    /// fields are absent - a present-but-empty table, the error
    /// [`validate`] reports.
    pub fn is_empty(&self) -> bool {
        self.merge_approvals.is_none() && self.park_rejections.is_none()
    }
}

/// The `[intake_routing]` table of `factory.toml` (issue #127): the
/// event sources this pipeline definition is responsible for. The
/// non-empty lists narrow conjunctively - a `repos` entry the event's
/// repository must carry, a `labels` entry the webhook body's
/// `issue.labels` must carry (issues and the issue of a comment both),
/// a `comment_patterns` entry the comment body must contain as a
/// literal substring (the same contains-match the daemon marker gate
/// uses). An empty list never narrows, so every list absent is the
/// wildcard routing of the pre-routing factories: responsible for
/// every event of every target. The cross-definition rules - the
/// event identity and the registry, the overlap warnings - live in
/// [`crate::intake_registry`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeRouting {
    /// The repositories (`owner/name`) the definition is responsible
    /// for. Non-empty, they must all be `[[target]]` repos - routing
    /// claims what the factory watches, never more.
    #[serde(default)]
    pub repos: Vec<String>,
    /// The issue labels the definition is responsible for.
    #[serde(default)]
    pub labels: Vec<String>,
    /// The literal comment-body substrings the definition is
    /// responsible for.
    #[serde(default)]
    pub comment_patterns: Vec<String>,
}

/// The `[tracker]` table of `factory.toml` (issue #284): the external
/// work tracker the integration layer maps from. `system` names the
/// external system (the span source the facts carry, an open set);
/// `states` is the explicit map `external = internal` (the external
/// state's display name → the internal state's name, validated at load
/// time). Absent (or empty) is no tracker: the layer only records what
/// is configured for, and a pre-#284 factory needs no edit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tracker {
    /// The external system's name (`linear`, `jira`, …) - the span
    /// source and the built-in state map's key ([`crate::tracker
    /// ::default_state_map`]). `None` names no tracker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// The explicit state map `external = internal`; the factory's word
    /// wins over the built-in map ([`crate::tracker::map_external_state`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub states: BTreeMap<String, String>,
}

impl Tracker {
    /// Whether the section narrows anything: `true` when no system and
    /// no state is named, so the definition has no tracker.
    pub fn is_absent(&self) -> bool {
        self.system.is_none() && self.states.is_empty()
    }
}

/// The `[backend]` table of `factory.toml` (issue #284): the agent
/// backend's selection and its dispatch-level budget. `name` selects
/// the backend (`single`, the wrapped one-shot path, or `resumable`,
/// the session ledger); the two budget fields are the dispatch gate's
/// word - `0`/absent is off. Absent (or every field unset) is the full
/// pre-#284 shape: the single backend, no gate - zero configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backend {
    /// The selected backend: [`crate::backend::BACKEND_SINGLE`] (the
    /// default the field's absence names) or
    /// [`crate::backend::BACKEND_RESUMABLE`]. Anything else is a
    /// validate-time error, never a silent fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The dispatch gate's slot cap: at most this many dispatches in
    /// flight at once. `0` (the default) is off - unlimited.
    #[serde(default, skip_serializing_if = "Backend::is_zero")]
    pub max_parallel_sessions: u64,
    /// The per-work-item usage ceiling, tokens: a dispatch on an item
    /// whose recorded usage already meets or passes the ceiling is
    /// refused (the item parks, never a deadlock's wait). `None` is
    /// off - the pre-#284 shape. The ceiling is the resumable
    /// backend's word: it reads the usage ledger the item's
    /// `session_usage` spans build; the single backend keeps no
    /// accumulator, so the factory validate refuses a ceiling on it
    /// rather than leaving one silently inert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_item_tokens: Option<u64>,
}

impl Backend {
    /// Whether the section narrows anything: `true` when nothing is
    /// named, so the definition is the plain single backend with no
    /// dispatch gate.
    pub fn is_absent(&self) -> bool {
        self.name.is_none() && self.max_parallel_sessions == 0 && self.max_item_tokens.is_none()
    }

    /// The `skip_serializing_if` of the slot cap: `0` never serialises,
    /// so the round-trip stays byte-stable.
    fn is_zero(cap: &u64) -> bool {
        *cap == 0
    }
}

impl IntakeRouting {
    /// Whether the section narrows anything: `true` when every list is
    /// empty, so the definition is the wildcard routing.
    pub fn is_absent(&self) -> bool {
        self.repos.is_empty() && self.labels.is_empty() && self.comment_patterns.is_empty()
    }
}

/// The `[builder]` table (issue #136): the builder stage's context
/// propagation - the optional override expression the runs' context
/// envelopes support. Absent (or empty fields) is the full default
/// envelope: zero configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Builder {
    /// The optional context override's expression, in the prompt
    /// templates' `{{placeholder}}` language over the default
    /// envelope's fields ([`crate::context::render_override`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_expression: Option<String>,
    /// The override's mode: `augment` (the default spelling) or
    /// `replace`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_mode: Option<String>,
}

impl Builder {
    /// Whether the section narrows anything: `true` when neither field
    /// is named, so the definition is the default envelope.
    pub fn is_absent(&self) -> bool {
        self.context_expression.is_none() && self.context_mode.is_none()
    }
}

/// The `[loop_guard]` table of `factory.toml` (issue #139): the webhook
/// anti-loop identities and the per-item run-count ceiling. The identity
/// keys are the GitHub **account ids** - the numeric, rename-stable
/// identity - never the display logins. Every field is optional, and the
/// defaults are conservative: a `Bot`-typed sender rejects, and the
/// ceiling allows three enqueues per item inside the count window -
/// beside the marker and the cooldown, the three legs of the anti-loop
/// (the marker for a named comment, the identity for the author, the
/// ceiling for everything else).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopGuardConfig {
    /// The agent's own GitHub account id (issue #139): its actions -
    /// marked or not - never trigger another run. Absent: the
    /// self-identity gate is off (the daemon-marker gate still holds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_account_id: Option<u64>,
    /// The registered bot account ids (issue #139): the automation whose
    /// comments must never start a run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bot_account_ids: Vec<u64>,
    /// The conservative default (issue #139): a `Bot`-typed sender
    /// rejects as a bot identity without being listed.
    #[serde(default = "default_reject_bots")]
    pub reject_bots: bool,
    /// The per-item run-count ceiling (issue #139): at most this many
    /// enqueues per issue or pull request inside the count window. `0`
    /// is the kill switch - nothing enqueues through this intake, and
    /// every event of a watched target is rejected on the count.
    #[serde(default = "default_max_runs_per_item")]
    pub max_runs_per_item: u64,
    /// The count window the per-item ceiling counts within, seconds
    /// (issue #139).
    #[serde(default = "default_count_window_seconds")]
    pub count_window_seconds: u64,
}

impl Default for LoopGuardConfig {
    /// The conservative default (issue #139): no identity named - both
    /// identity keys empty - `Bot`-typed senders rejected, three
    /// enqueues per item inside an hour.
    fn default() -> Self {
        Self {
            agent_account_id: None,
            bot_account_ids: Vec::new(),
            reject_bots: true,
            max_runs_per_item: 3,
            count_window_seconds: 3600,
        }
    }
}

/// The default of the optional `[loop_guard]` `reject_bots` (issue #139).
fn default_reject_bots() -> bool {
    true
}

/// The default of the optional `[loop_guard]` `max_runs_per_item` (issue
/// #139).
fn default_max_runs_per_item() -> u64 {
    3
}

/// The default of the optional `[loop_guard]` `count_window_seconds`
/// (issue #139).
fn default_count_window_seconds() -> u64 {
    3600
}

/// One tool required by an image variant (issue #341): the tool's
/// executable name and an optional minimum version constraint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequiredTool {
    /// The executable name (e.g. `"git"`, `"node"`).
    pub name: String,
    /// The optional minimum version constraint (e.g. `">=2.0"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_version: Option<String>,
}

/// One named container image variant (issue #341): a base image reference,
/// the required tools with their version constraints, and an optional list
/// of deferred tools that can be installed on demand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageVariant {
    /// The variant's unique name (e.g. `"slim"`, `"full"`).
    pub name: String,
    /// The base image reference (e.g. `"ubuntu:22.04"`).
    pub base_image: String,
    /// The required tools with their minimum version constraints.
    pub required_tools: Vec<RequiredTool>,
    /// The optional deferred tools that can be installed on demand.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_tools: Vec<RequiredTool>,
}

/// The `[contention]` policy (issue #224): what a rerun or reply event
/// does when its item's run is already queued or in flight. The words
/// are the issue's - `reject` drops the event, `defer` queues it
/// behind the active one, `replace` retires the waiting run and takes
/// the queue's head for the new event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContentionPolicy {
    /// The contending event never queues - the trace records the
    /// contention and the item's active run carries on.
    Reject,
    /// The contending event queues behind the active run, exactly the
    /// pre-#224 behavior - the span is the only change (the default:
    /// the least destructive resolution, so an unedited factory
    /// behaves as before, its contention just visible now).
    Defer,
    /// The newest event wins: a waiting run the item already holds is
    /// retired (its id dies, recorded in the span) and the new event
    /// takes the queue's head. An in-flight run is never torn down
    /// mid-flight (the runner's no-preemption rule) - there, replace
    /// means the new run is elevated to start the moment the active
    /// one exits.
    Replace,
}

impl ContentionPolicy {
    /// The lowercase spelling the `factory.toml` key and the
    /// `contention` span's attrs carry.
    pub fn as_str(&self) -> &'static str {
        match self {
            ContentionPolicy::Reject => "reject",
            ContentionPolicy::Defer => "defer",
            ContentionPolicy::Replace => "replace",
        }
    }

    /// The policy from its lowercase spelling; `None` is anything else
    /// (the toml parse names the valid words in its error path).
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "reject" => Some(ContentionPolicy::Reject),
            "defer" => Some(ContentionPolicy::Defer),
            "replace" => Some(ContentionPolicy::Replace),
            _ => None,
        }
    }
}

/// The `[contention]` table of `factory.toml` (issue #224): the guard's
/// resolution policy. The single key defaults to `defer`, so an
/// unedited factory needs no edit - today's queueing behavior, its
/// contention now spanned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContentionConfig {
    /// The resolution policy. `defer` by default.
    #[serde(default = "default_contention_policy")]
    pub policy: ContentionPolicy,
}

/// The default of the optional `[contention]` `policy` (issue #224).
fn default_contention_policy() -> ContentionPolicy {
    ContentionPolicy::Defer
}

impl Default for ContentionConfig {
    /// `defer`: the least destructive resolution (issue #224).
    fn default() -> Self {
        Self {
            policy: default_contention_policy(),
        }
    }
}

/// The merge-gate tripwire's mode (issue #235), parsed from the
/// lowercase strings of `factory.toml`'s `[merge_gate]` table:
/// `"off"`, `"observe"`, `"enforce"`.
///
/// This ladder lives inside the table, not in `[modes]`: the tripwire is
/// not a spend capability whose promotion follows the shadow-rehearsal
/// ladder (ADR-0001 D10) but a deterministic read-only evaluation the
/// operator tunes by looking at what observe records. `observe` logs and
/// labels without blocking; `enforce` is where the hold bites.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeGateMode {
    /// Do nothing; the tripwire is absent (the pre-#235 behaviour).
    #[default]
    Off,
    /// Evaluate, record and label, but hold nothing.
    Observe,
    /// Evaluate, record, label **and hold** the merge when a rule fires.
    Enforce,
}

/// One `[[merge_gate.rules]]` entry of `factory.toml` (issue #235): the
/// declarative tripwire rule. A rule names at least one matcher -
/// `path_globs`, `content_patterns` or a size threshold - a reason the
/// gate posts verbatim, and an optional `exclude_paths` narrowing.
///
/// Content patterns are deterministic **keyword literals**: matched
/// case-insensitively as substrings of the added or modified diff lines.
/// No regular-expression engine rides along (ADR-0001 D13), and the same
/// keyword list reads back from the file exactly as it went in - the
/// auditability the tripwire is built for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeGateRule {
    /// The rule's id; unique across `merge_gate.rules` (checked by
    /// [`validate`]) and the stable name comments, labels and the
    /// tripwire panel name it by.
    pub id: String,
    /// The human reason, posted on the held pull request verbatim -
    /// a label without a reason comment is pitfall 8, so `validate`
    /// refuses the empty reason.
    pub reason: String,
    /// The path globs the rule fires on. The [`crate::ci::glob_match`]
    /// semantics of `frozen.paths` and `[ci]` apply, and a path glob
    /// reads the **renamed** path of a moved file - the diff parsing
    /// carries rename detection so a moved frozen path cannot hide
    /// behind its old name (issue #235 pitfall 5). Optional.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_globs: Vec<String>,
    /// The keyword literals (case-insensitive substrings) the rule fires
    /// on when an added or modified diff line carries one. Optional.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content_patterns: Vec<String>,
    /// The configuration files scanned for credentials (issue #5159):
    /// the rule fires when an added line of a matching file carries a
    /// secret-shaped token ([`crate::redact::secret_tokens`]). The hit
    /// names the shape and a fingerprint, never the value. Comment lines
    /// are scanned too. Optional.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_paths: Vec<String>,
    /// The largest number of added lines the diff may carry; a bigger
    /// diff fires (the limit itself stays quiet, so `0` holds any
    /// addition). Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_added: Option<u64>,
    /// The largest number of removed lines the diff may carry. Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_removed: Option<u64>,
    /// The path globs a content or size rule never reads: test
    /// directories, generated trees, fixtures. Optional; a path-glob rule
    /// never excludes (its matcher is the paths themselves).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_paths: Vec<String>,
    /// Whether the content matcher tolerates comment lines: `true`
    /// (the default, spelled out so the definition stays auditable)
    /// skips lines the file's language opens as comments - the
    /// keyword-in-a-comment false positive is pitfall 6. Content
    /// patterns only; a rule without content patterns ignores it.
    #[serde(
        default = "default_merge_gate_ignore_comments",
        skip_serializing_if = "is_true"
    )]
    pub ignore_comments: bool,
}

/// The default of `[[merge_gate.rules]]` `ignore_comments` (issue #235):
/// comment lines never match (pitfall 6).
fn default_merge_gate_ignore_comments() -> bool {
    true
}

/// `#[serde(skip_serializing_if)]` helper for `ignore_comments`'s
/// explicit-when-true spelling: the comment rule's default is written in
/// every definition that keeps it.
fn is_true(value: &bool) -> bool {
    *value
}

/// The `[merge_gate]` table of `factory.toml` (issue #235): the
/// deterministic merge-gate tripwire - the declarative rules evaluated
/// against every pull request's diff before any probabilistic judge sees
/// it. Absent (the default) is `mode = "off"` with no rules: an existing
/// factory needs no edit.
///
/// The rules ride the definition file (ADR-0001 D9), so the gate the
/// daemon runs is the one the repository's history records - never a
/// script beside it ([`crate::merge_gate`] evaluates, the executor and
/// the ingest fold act).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeGate {
    /// The tripwire's ladder: `observe` records and labels without
    /// holding, `enforce` holds. Written out (no `#[serde(default)]`
    /// silent string) so a definition that turns the gate on says so in
    /// words.
    #[serde(default)]
    pub mode: MergeGateMode,
    /// The rules, evaluated in file order; every fired rule's `reason`
    /// is collected into the gate's verdict. Optional; empty with a
    /// non-off `mode` is a configured-but-empty tripwire ([`validate`]
    /// warns nothing - it holds nothing, honestly).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<MergeGateRule>,
    /// Personal agent files that should not be committed at all (issue
    /// #5159). Changing one is an advisory on the verdict, never a hold;
    /// a credential in one is a `secret_paths` rule's business.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub personal_paths: Vec<String>,
    /// The prefix of the outcome labels the gate applies (`gate-hold`,
    /// …) and cleans up on a re-run - the stale-label rule (issue #235
    /// pitfall 4). Only labels the gate itself manages carry the prefix;
    /// `validate` requires the literal form `label-` shaped. Absent is
    /// the `gate-` default (the executor's `prefix_of` fills it in),
    /// written only when the definition overrides it - so the export
    /// round-trips (`parse(to_toml(f)) == f`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_prefix: Option<String>,
}

impl Default for MergeGate {
    fn default() -> Self {
        Self {
            mode: MergeGateMode::Off,
            rules: Vec::new(),
            personal_paths: Vec::new(),
            label_prefix: None,
        }
    }
}

/// The capability modes the `[merge_policy]` table (issue #229) can name
/// in `allowed_capability_modes`: the four acting capabilities
/// (ADR-0001 D10). A standing merge authorization rides one of these -
/// the mode whose evidence and effective mode the executor already
/// resolves - and any other word in the list is a definition error, the
/// same way a misspelled model in `[models]` cannot pass silently.
pub const MERGE_POLICY_MODES: [&str; 4] = ["verify", "release", "rollback", "improve"];

fn default_merge_policy_require_pinned_commit() -> bool {
    true
}

/// The `[merge_policy]` table of `factory.toml` (issue #229): the
/// standing merge authorization of the daemon's post-CI merge step. An
/// enabled policy lets the daemon merge an interactive agent run's pull
/// request when CI passed - the verification it rode - its capability
/// mode is in [`MergePolicy::allowed_capability_modes`], and the pull
/// request's head is the pinned commit the merge gate reviewed; no
/// separate human merge instruction is needed. Absent (the default) is
/// `enabled = false`: every merge continues to land through its human
/// reviewer, exactly the pre-#229 behaviour.
///
/// The pinned-commit requirement is the policy's safety floor (issue
/// #146's merge confidence, made standing): `require_pinned_commit`
/// defaults to true and [`validate`] refuses `enabled` with it false -
/// an auto-merge that does not name the exact reviewed commit can merge
/// unreviewed output, which is the one failure the policy must never
/// have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergePolicy {
    /// The standing authorization's switch: `true` lets the daemon's
    /// post-CI merge step merge on the gates' behalf. Written out (no
    /// `skip_serializing_if`) so a definition that arms the policy says
    /// so in file order, wherever it stands.
    #[serde(default)]
    pub enabled: bool,
    /// The head-commit pin: an auto-merge only fires when the pull
    /// request's head is the exact SHA the reviewer (the verifier's
    /// verdict, or the CI rollup before it) covered. Defaults to true
    /// and stays true: [`validate`] refuses the armed policy that
    /// turns it off.
    #[serde(
        default = "default_merge_policy_require_pinned_commit",
        skip_serializing_if = "is_true"
    )]
    pub require_pinned_commit: bool,
    /// The capability modes the standing authorization rides. Empty
    /// authorizes nothing; with `enabled` an empty list is a
    /// [`validate`] error, so the armed policy always names its modes
    /// (honest configuration: nothing the operator did not write rides
    /// through).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_capability_modes: Vec<String>,
    /// The preferred merge method (issue #5027). Absent is the squash
    /// merge, with no branch rules read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<crate::merge_method::MergeMethod>,
    /// What to send, in order, when the target branch forbids `method`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback: Vec<crate::merge_method::MergeMethod>,
}

impl Default for MergePolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            require_pinned_commit: true,
            allowed_capability_modes: Vec::new(),
            method: None,
            fallback: Vec::new(),
        }
    }
}

/// The factory definition, `factory/factory.toml` (ADR-0001 D9). Unknown
/// keys are an error, so the file cannot grow a field the code does not
/// know about. (`Eq` is gone since issue #34: `[watch]` carries a ratio.)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Factory {
    pub schema: u64,
    pub trusted_authors: Vec<String>,
    pub modes: Modes,
    pub promotion: Promotion,
    pub budgets: Budgets,
    /// The `[[usage_windows]]` array (issue #1866): the usage-window definitions
    /// that usage credits may be scoped to. Absent means no windows are declared -
    /// all credits are all-scope by default, so an existing factory needs no edit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage_windows: Vec<UsageWindow>,
    pub models: Models,
    pub release: Release,
    pub watch: Watch,
    pub improve: Improve,
    pub frozen: Frozen,
    /// The `[ci]` table (issue #118): the CI optimizer's path rules.
    /// Absent means all lists empty - full CI for every diff.
    #[serde(default)]
    pub ci: Ci,
    /// The `[[target]]` tables, in file order; absent means no target.
    #[serde(default)]
    pub target: Vec<Target>,
    /// The `[[runner_fleets]]` tables (issue #208): the named runner
    /// fleets the workspace's automations dispatch to, each with the
    /// optional `members` access list - a fleet that names members
    /// admits only its members (the resolved owner email it is checked
    /// against), a fleet without members narrows nothing, and an
    /// undeclared name restricts nothing, so every fleet the automations
    /// already use keeps working: the check's blast radius is exactly
    /// the declarations someone added. Absent means no fleets are
    /// declared - every existing factory stays valid, and every
    /// dispatch resolves through the same priority with no restriction.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runner_fleets: Vec<RunnerFleet>,
    /// The `[intake_routing]` table (issue #127): the event sources
    /// this definition is responsible for. Absent is the wildcard:
    /// every event of every target, exactly the pre-routing intake.
    #[serde(default)]
    pub intake_routing: IntakeRouting,
    /// The `[relay]` table (issue #5230): bounded slices with a handoff
    /// between runs. Absent is off.
    #[serde(default, skip_serializing_if = "crate::relay::RelayConfig::is_default")]
    pub relay: crate::relay::RelayConfig,
    /// The `[builder]` table (issue #136): the builder stage's optional
    /// context override. Absent is the full default envelope.
    #[serde(default, skip_serializing_if = "Builder::is_absent")]
    pub builder: Builder,
    /// The `[instructions]` table (issue #5239): the guidance every
    /// builder prompt carries. Absent is none.
    #[serde(
        default,
        skip_serializing_if = "crate::instructions::Instructions::is_absent"
    )]
    pub instructions: crate::instructions::Instructions,
    /// The `[loop_guard]` table (issue #139): the webhook anti-loop
    /// identities and the per-item run-count ceiling. Absent is the
    /// conservative default - `Bot`-typed senders rejected, three
    /// enqueues per item inside the count window.
    #[serde(default)]
    pub loop_guard: LoopGuardConfig,
    /// The `[contention]` table (issue #224): the rerun/reply
    /// contention guard's resolution policy. Absent is `defer` - the
    /// pre-#224 queueing behavior, its contention now spanned.
    #[serde(default)]
    pub contention: ContentionConfig,
    /// The `[holds]` table (issue #4686): whether child results held for
    /// a parent paused on a usage limit deliver on their own or wait for
    /// a confirmation. Absent is `auto`.
    #[serde(default)]
    pub holds: crate::quota_hold::HoldsConfig,
    /// The `[outbox]` table (issue #1594): the owner-notification
    /// channel and endpoint. Absent means no owner notification is
    /// configured - every delivery is unresolved, nothing is queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbox: Option<Outbox>,
    /// The `[alerting]` table (issue #5169). Absent is no repeat alerts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alerting: Option<Alerting>,
    /// The `[[alert]]` rules (issue #5240). Absent is no rules.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alert: Vec<AlertRule>,
    /// The `[stuck]` table (issue #241): the stuck-work-item detector's
    /// per-state thresholds, staleness window and alert cooldown. Absent
    /// keeps the module defaults.
    #[serde(default)]
    pub stuck: Option<crate::stuck::StuckConfig>,
    /// The `[ci_feedback]` table (issue #212): the CI failure feedback
    /// loop's per-PR round limit and failing-log tail length. Absent
    /// keeps the module defaults ([`crate::ci_feedback::DEFAULT_MAX_ROUNDS`]
    /// rounds, [`crate::ci_feedback::DEFAULT_TAIL_LINES`] lines), so an
    /// existing factory needs no edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_feedback: Option<crate::ci_feedback::CiFeedbackConfig>,
    /// The `[merge_gate]` table (issue #235): the deterministic
    /// merge-gate tripwire. Absent is `mode = "off"` with no rules.
    #[serde(default)]
    pub merge_gate: crate::factory::MergeGate,
    /// The `[merge_policy]` table (issue #229): the standing merge
    /// authorization of the daemon's post-CI merge step. Absent is the
    /// default - the policy is off, every merge lands through its
    /// human reviewer exactly as before.
    #[serde(default)]
    pub merge_policy: MergePolicy,
    /// The `[flags]` table (issue #238): the feature-flag gate's
    /// policy - user-facing path globs, the naming convention, the
    /// flipped-on flags. Absent is the gate off: every merge records
    /// exactly as before, so an existing factory needs no edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<crate::flags::FlagPolicy>,
    /// The `[quality_budget]` table (spiral #116): the ratcheting
    /// baseline of static quality metrics - `capture` measures the
    /// codebase into it, `factory check` (the CI gate) enforces it,
    /// `check`/`propose` compare and suggest the lowering. Optional;
    /// absent means no quality gate, so existing configurations stay
    /// valid.
    #[serde(default)]
    pub quality_budget: Option<crate::quality::QualityBudget>,
    /// The `[image_variants]` table (issue #341): named container image
    /// variants with their required tools and optional deferred tools.
    /// Absent means no image variant management.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_variants: Vec<ImageVariant>,
    /// The `[backend]` table (issue #284): the agent backend's selection
    /// and its dispatch-level budget. Absent is the plain single
    /// backend with no gate - the pre-#284 shape.
    #[serde(default, skip_serializing_if = "Backend::is_absent")]
    pub backend: Backend,
    /// The `[tracker]` table (issue #284): the external work tracker
    /// whose facts map onto the internal states. Absent is no tracker.
    #[serde(default, skip_serializing_if = "Tracker::is_absent")]
    pub tracker: Tracker,
    /// The `[permissions]` table (issue #157): the capability-keyed
    /// operator manifest of the elevated capabilities runs may ask for -
    /// the scopes each demands and the operator's explicit `opt_in`.
    /// Absent is the default: the permission layer is inert and every
    /// run behaves exactly as before a manifest existed.
    #[serde(
        default,
        skip_serializing_if = "crate::permissions::Permissions::is_absent"
    )]
    pub permissions: crate::permissions::Permissions,
    /// The `[merge]` table (issue #246): the merge step's
    /// required-scope manifest - the token permissions the merge
    /// GraphQL mutation needs, as the operator's GitHub App
    /// installation provides them. Its presence is the gate's arming
    /// switch; absent is the default, the gate runs nowhere and every
    /// run behaves exactly as before a manifest existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<crate::merge_permissions::MergeManifest>,
    /// The `[diff_guard]` table (issue #243): the diff-size guardrail's
    /// counted-lines ceiling and its churn exclusions. Absent is the
    /// default - 2000 lines, the module's lock/snapshot patterns.
    #[serde(default, skip_serializing_if = "DiffGuard::is_absent")]
    pub diff_guard: DiffGuard,
    /// The `[delivery_limits]` table (issue #175): the worker
    /// delivery's bounds - the serialized payload's ceiling the
    /// intake's admission gate and the runner's context-delivery gate
    /// both read, and the consecutive delivery failures a run's item
    /// parks behind. Absent is the module default: 1 MiB and 3
    /// (`spiral_core::delivery_limits`) - an existing factory needs
    /// no edit.
    #[serde(
        default,
        skip_serializing_if = "crate::delivery_limits::DeliveryLimitsTable::is_absent"
    )]
    pub delivery_limits: crate::delivery_limits::DeliveryLimitsTable,
    /// The `[scheduling]` table (issue #242): the fleet scheduler's
    /// priority weights, dependency declarations, per-group concurrency
    /// caps and retry limits. Absent is exactly the pre-scheduler
    /// fleet: the queue runs in arrival order and nothing is deferred,
    /// capped or parked.
    #[serde(
        default,
        skip_serializing_if = "crate::scheduler::SchedulingConfig::is_absent"
    )]
    pub scheduling: crate::scheduler::SchedulingConfig,
    /// The `[runbook]` table (issue #231): the delivery playbook, the
    /// RSI runbook and the scheduled automation recipe. Absent means
    /// none of them - the factory has no runbook gates, and the
    /// pipeline behaves exactly as a pre-#231 definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runbook: Option<crate::runbook::Runbook>,
    /// The `[confidence_gate]` table (issue #211): the factory-wide
    /// merge-confidence policy every target without its own
    /// `confidence_gate` inherits. Absent is the capability off -
    /// no confidence reporting, no gate, every merge folds exactly
    /// as before, so an existing factory needs no edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence_gate: Option<crate::confidence_gate::ConfidenceGatePolicy>,
    /// The `[commit_attribution]` table (issue #203): the commit
    /// authorship policy - who the worktree's commits carry as author
    /// (`agent_identity` / `owner_author` / `owner_author_with_trailer`)
    /// and the approved authors it verifies after the run. Absent is the
    /// feature off: no identity env, no verification, no spans, every
    /// run behaves exactly as before a policy existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_attribution: Option<crate::commit_attribution::Policy>,
    /// The `[identity]` table (issue #291): the run's git commit
    /// identity - the author and committer pairs the runner resolves
    /// and writes into the worktree's local git config before the
    /// agent spawns. A present table is the resolution's first source
    /// (the settings store's entry never substitutes under it); absent
    /// means the app settings store's `identity` entry and then the
    /// ambient global config decide - an existing factory needs no
    /// edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::git_identity::IdentityConfig>,
    /// The `[credential_scopes]` table (issue #288): scoped credential
    /// isolation for agent runs - the run type → named credential set
    /// mapping and the set definitions (the closed credential
    /// vocabulary plus the host allowlist each set may travel to).
    /// Absent is the door closed: no run type holds any credential,
    /// and the runtime's sanitizer still strips every
    /// credential-bearing variable from every child environment it
    /// would have run - an existing factory needs no edit.
    #[serde(
        default,
        skip_serializing_if = "crate::credential_scopes::CredentialScopes::is_absent"
    )]
    pub credential_scopes: crate::credential_scopes::CredentialScopes,
    /// The `[governance_intake]` table (issue #180): the
    /// improvement-PR protocol's intake gate, the mode every capability
    /// speaks - `off` is the gate nowhere (an absent table is exactly
    /// the pre-wiring behavior: documented rules, no runtime reads),
    /// `shadow` decides and records the span and never rejects, `on`
    /// rejects at intake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub governance_intake: Option<crate::governance::IntakeConfig>,
    /// The `[pipeline]` table (issue #200): the line's user-defined
    /// stage pipeline - the ordered `[[pipeline.stages]]` stages and
    /// the `stage_editing` feature flag. Absent is the flat queue with
    /// editing off: every existing factory keeps exactly the
    /// pre-#200 queue.
    #[serde(
        default,
        skip_serializing_if = "crate::stage_pipeline::PipelineConfig::is_default"
    )]
    pub pipeline: crate::stage_pipeline::PipelineConfig,
    /// The `[switch]` table (issue #199): the workspace model-source
    /// switch's enrollment and declared source. Absent is the default -
    /// not enrolled, no declared source, the switch inert, every run
    /// dispatches the chain exactly as before.
    #[serde(default, skip_serializing_if = "SwitchManifest::is_absent")]
    pub switch: SwitchManifest,
    /// The workspace's max simultaneous runs (issue #196): the
    /// concurrency the live runtime may hold at once. Absent means the
    /// definition does not declare it - settings sync then leaves the
    /// live value exactly as it is, and the first load's seeding
    /// (`spiral_core::settings_sync::seed_definition_from_live`)
    /// materializes the live value here so nothing regresses. Zero is
    /// refused by [`validate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_simultaneous_runs: Option<u64>,
    /// The `[review_thresholds]` table (issue #196): the review-gate
    /// thresholds the definition declares for sync. Absent is the
    /// pre-#196 posture - thresholds are declared nowhere, so sync
    /// preserves the live ones untouched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_thresholds: Option<ReviewThresholds>,
    /// The `[agent]` table (issue #185): the definition-wide agent
    /// settings every target's runs inherit unless the target's own
    /// `agent` block overrides a field. Absent is the default block -
    /// no timeout beyond the budgets', no instructions, level-free,
    /// `run_context = "worktree"`, both skips off: every existing
    /// factory needs no edit.
    #[serde(default, skip_serializing_if = "AgentSettings::is_absent")]
    pub agent: AgentSettings,
    /// The `[[providers]]` table (issue #352): the model providers the
    /// discovery subsystem probes for live model listings. Absent is no
    /// providers - discovery simply has nothing to discover, and every
    /// existing factory needs no edit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<crate::model_discovery::Provider>,
    /// Senders paused from causing work to start (issue #6191): a new
    /// event from a listed login skips with `sender_paused` at intake,
    /// and an already-queued job from that login is cancelled at the
    /// dispatch boundary rather than lingering as pending.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paused_senders: Vec<String>,
    /// Dispatch-boundary sender re-validation (issue #6191): the
    /// runner re-evaluates `sender_admission` immediately before a
    /// queued job starts work. Default `true`; set `dispatch_revalidate
    /// = false` in `factory.toml` to gate the second look off during a
    /// rollout.
    #[serde(default = "default_dispatch_revalidate")]
    pub dispatch_revalidate: bool,
}

/// The default of `dispatch_revalidate` (issue #6191): on.
fn default_dispatch_revalidate() -> bool {
    true
}

impl Factory {
    /// The `[[target]]`'s resolved agent settings (issue #185): the
    /// definition-wide `[agent]` block, the target's own `agent`
    /// override merged over it - the inherit-unless-overridden rule
    /// [`AgentSettings::resolve`] carries. A target that names no
    /// override resolves to the definition-wide block unchanged.
    pub fn agent_settings(&self, repo: &str) -> AgentSettings {
        match self.target(repo).and_then(|target| target.agent.as_ref()) {
            Some(over) => AgentSettings::resolve(&self.agent, over),
            None => self.agent.clone(),
        }
    }
    /// `factory.toml` text as a [`Factory`]. Unknown keys are an error, as
    /// is any mode string other than `off` / `shadow` / `on` (ADR-0001
    /// D10). The message text is the toml error, which names the key.
    pub fn parse(text: &str) -> Result<Factory, String> {
        toml::from_str(text).map_err(|e| format!("factory.toml: {e}"))
    }

    /// The target for `repo` (`owner/name`), in file order - first match
    /// wins, though [`validate`] already rejects duplicates.
    pub fn target(&self, repo: &str) -> Option<&Target> {
        self.target.iter().find(|t| t.repo == repo)
    }

    /// The declared runner fleets as a name-keyed map (issue #208): the
    /// resolver's lookup shape. First declaration wins over a duplicate
    /// (never reachable - [`validate`] rejects the file before any
    /// dispatch reads this).
    pub fn fleet_map(&self) -> std::collections::BTreeMap<String, RunnerFleet> {
        self.runner_fleets
            .iter()
            .map(|fleet| (fleet.name.clone(), fleet.clone()))
            .collect()
    }

    /// The target's explicit runner selection for `repo`, trimmed
    /// (issue #208): `None` when the target is unknown or names no
    /// runner. The resolver's priority step 1.
    pub fn target_runner(&self, repo: &str) -> Option<&str> {
        self.target(repo)
            .and_then(|target| target.runner.as_deref())
    }

    /// The definition serialized back to TOML text (issue #126), one
    /// export's whole content: every field the parse accepts, the
    /// round-trip the export's consumers rely on (`parse(to_toml(f))`
    /// equals `f`). The `owner` of a target serialises as its email -
    /// the only spelling the factory carries; an opaque account id
    /// cannot appear here, because it never enters the definition.
    pub fn to_toml(&self) -> Result<String, String> {
        toml::to_string(self).map_err(|e| format!("factory.toml could not be exported: {e}"))
    }

    /// Resolve an image variant by name (issue #341). Returns `Ok` with
    /// the variant, or `Err` with a message listing the available
    /// variant names when the named variant does not exist.
    pub fn resolve_image_variant(&self, name: &str) -> Result<&ImageVariant, String> {
        self.image_variants
            .iter()
            .find(|v| v.name == name)
            .ok_or_else(|| {
                let available: Vec<&str> = self
                    .image_variants
                    .iter()
                    .map(|v| v.name.as_str())
                    .collect();
                format!(
                    "factory.toml: image variant {:?} not found; available variants: {:?}",
                    name, available
                )
            })
    }

    /// The names of all declared image variants, in file order
    /// (issue #341).
    pub fn image_variant_names(&self) -> Vec<&str> {
        self.image_variants
            .iter()
            .map(|v| v.name.as_str())
            .collect()
    }
}

/// Every problem one agent-settings block carries (issue #185), prefixed
/// with the config path the report names (`agent`, or a target's
/// `target[0].agent`); collected, never first-fail. The timeout must be
/// a positive duration, the thinking level must name the run vocabulary
/// the effort levels carry, the instructions must be non-empty, and the
/// credential binding must be non-empty (issue #357) - an empty block
/// names nothing and reads as nothing, so it is a configuration error,
/// never a silent no-op.
pub fn agent_block_errors(prefix: &str, agent: &AgentSettings) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(timeout) = agent.timeout {
        if timeout.seconds() == 0 {
            errors.push(format!(
                "factory.toml: {prefix}.timeout is 0s - declare a timeout greater than 0 \
                 or drop the field"
            ));
        }
    }
    if let Some(version) = agent.min_cli_version.as_deref() {
        if crate::cli_version::version_in(version).as_deref() != Some(version) {
            errors.push(format!(
                "factory.toml: {prefix}.min_cli_version is {version:?} - write it as \
                 major.minor.patch"
            ));
        }
    }
    if let Some(level) = agent.thinking_level.as_deref() {
        if crate::capabilities::EffortLevel::parse_name(level).is_none() {
            errors.push(format!(
                "factory.toml: {prefix}.thinking_level is {level:?} - one of \
                 minimal/low/medium/high"
            ));
        }
    }
    if agent
        .additional_instructions
        .as_deref()
        .map(str::trim)
        .map(str::is_empty)
        == Some(true)
    {
        errors.push(format!(
            "factory.toml: {prefix}.additional_instructions is empty - name the \
             instructions or drop the field"
        ));
    }
    if let Some(binding) = agent.credential_binding.as_deref() {
        if binding.trim().is_empty() {
            errors.push(format!(
                "factory.toml: {prefix}.credential_binding is empty - name the \
                 credential binding or drop the field"
            ));
        }
    }
    errors
}

/// The `{{placeholder}}` markers of one template, in appearance order
/// (issue #196): the inner text trimmed, empty and malformed ones kept
/// [`line_template_problem`] is the judgement, this is only the read.
fn template_markers(template: &str) -> Vec<(&str, bool)> {
    let mut markers = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        rest = &rest[start + 2..];
        match rest.find("}}") {
            Some(end) => {
                markers.push((&rest[..end], true));
                rest = &rest[end + 2..];
            }
            // An unclosed marker: kept (flagged unclosed) so the
            // validator can name it.
            None => {
                markers.push((rest, false));
                break;
            }
        }
    }
    markers
}

/// Why a line-automation-id template is unusable, or `None` when it
/// renders (issue #196): empty text, a `{{` never closed, or a
/// placeholder whose name is empty or not a lowercase slug (the rule
/// [`crate::stage_pipeline::valid_key`] carries - the rendered id names
/// automations and rows, so the same alphabet governs). The parameter
/// values never appear in the template, only names.
pub fn line_template_problem(template: &str) -> Option<&'static str> {
    if template.trim().is_empty() {
        return Some("the line automation id is empty");
    }
    const EMPTY_LITERAL: &str = "must be parameterized (at least one {{placeholder}}), not a \
         literal id - a literal id reused across lines misroutes them";
    if template_markers(template).is_empty() {
        return Some(EMPTY_LITERAL);
    }
    for (marker, closed) in template_markers(template) {
        // An unclosed marker renders for nobody: the same refusal
        // `render_line_template` raises at import time, caught here at
        // the definition surface.
        if !closed {
            return Some("has a {{ without its closing }}");
        }
        let name = marker.trim();
        if name.is_empty() {
            return Some("has an empty {{}} placeholder (name the parameter)");
        }
        if !crate::stage_pipeline::valid_key(name) {
            return Some("names a placeholder that is not a lowercase slug");
        }
    }
    None
}

/// Resolve one `{{placeholder}}` template with the line's parameters
/// (issue #196): every marker's name is looked up (trimmed; case
/// sensitive), an unknown or malformed one is an `Err` with the
/// reason - a misrendered id is refused, never half-rendered. This is
/// the resolution the PR import and the automation ids share, so two
/// lines carrying the same template render two distinct ids from their
/// own parameters.
pub fn render_line_template(
    template: &str,
    params: &std::collections::BTreeMap<String, String>,
) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    loop {
        match rest.find("{{") {
            None => {
                out.push_str(rest);
                return Ok(out);
            }
            Some(start) => {
                out.push_str(&rest[..start]);
                let tail = &rest[start + 2..];
                let Some(end) = tail.find("}}") else {
                    return Err("unclosed {{ in line automation id".into());
                };
                let name = tail[..end].trim();
                let value = params.get(name).ok_or_else(|| {
                    format!(
                        "line automation id parameter {name:?} is not set (set it per line before \
                         rendering)"
                    )
                })?;
                if value.trim().is_empty() {
                    return Err(format!(
                        "line automation id parameter {name:?} renders empty"
                    ));
                }
                out.push_str(value.trim());
                rest = &tail[end + 2..];
            }
        }
    }
}

/// The `[ceilings]` table of `invariants.toml` (ADR-0001 D11): the upper
/// bounds the factory's own budgets may not exceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ceilings {
    pub retries_per_item: u64,
    pub run_minutes: u64,
    pub runs_per_hour: u64,
    pub improve_max_open: u64,
    /// The ceiling for `budgets.script_seconds` (issue #201) and
    /// `budgets.script_operations` (issue #201). Optional keys: an
    /// absent (or 0) ceiling sets none, so older invariants.toml
    /// files keep parsing unchanged.
    #[serde(default)]
    pub script_seconds: u64,
    #[serde(default)]
    pub script_operations: u64,
    /// The ceiling for `budgets.max_desktops` (issue #1561). Optional
    /// key: an absent (or 0) ceiling sets none, so invariants.toml
    /// files written before the desktop provider keep parsing
    /// unchanged.
    #[serde(default)]
    pub max_desktops: u64,
    /// The ceiling for `budgets.desktop_disk_bytes` (issue #1561).
    /// Optional key, same absent-means-none rule.
    #[serde(default)]
    pub desktop_disk_bytes: u64,
    /// The ceiling for `budgets.desktop_boot_seconds` (issue #1561).
    /// Optional key, same absent-means-none rule.
    #[serde(default)]
    pub desktop_boot_seconds: u64,
}

/// The frozen invariants, `factory/invariants.toml` (ADR-0001 D11).
/// Owner-maintained; agents must not edit it, and `validate` refuses a
/// factory whose frozen paths do not cover it. Unknown keys are an error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invariants {
    pub schema: u64,
    pub ceilings: Ceilings,
    pub frozen: Frozen,
}

impl Invariants {
    /// `invariants.toml` text as an [`Invariants`]. Unknown keys are an
    /// error. The message text is the toml error, which names the key.
    pub fn parse(text: &str) -> Result<Invariants, String> {
        toml::from_str(text).map_err(|e| format!("invariants.toml: {e}"))
    }
}

/// One `[[runner_fleets]]` declaration of `factory.toml` (issue #208):
/// a named runner fleet the workspace's automations dispatch to, with
/// the members it gives access to. The `name` is the same string
/// `[[target]].runner` (target selection) and `local.toml`
/// (`runner_default`, `[workspace_runners]`) spell; `members` is the
/// access check's scope. The field set is additive (issue #184): a
/// declaration written before a field shipped loads unchanged, and a
/// field the definition leaves unset keeps exactly the pre-#184
/// behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerFleet {
    /// The fleet name, as the selections spell it.
    pub name: String,
    /// The fleet's principals (issue #126's spelling - owner emails,
    /// never opaque account ids). A fleet that names members admits
    /// only its members; an empty list is the wildcard: no restriction,
    /// and every existing automation keeps dispatching. Repeated
    /// members are harmless (the check is a contains).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    /// The fleet's concurrent-run ceiling (issue #184): the scheduler
    /// defers the jobs whose resolved fleet is at its in-flight count
    /// instead of emitting them. Absent means no fleet cap - the
    /// pre-#184 posture, the declared groups and the workspace ceiling
    /// stay the fleet's only limits. Zero is refused by [`validate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u64>,
    /// Whether this fleet dispatches through the owner's subscription
    /// (issue #162): the runner registry's subscription flag, carried
    /// on the declaration so the fleet-resolution seam can gate the
    /// subscription path on `SPIRAL_FLAG_SUBSCRIPTION_RUNNER` before a
    /// job is ever queued. `false` is the pre-#162 posture - a
    /// declaration written before the field shipped loads unchanged and
    /// behaves exactly as before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subscription: bool,
}

/// Every problem between the two files, collected (ADR-0001 D9/D11):
/// schema versions, budgets against their ceilings, the trusted-author and
/// model-chain sets, the `owner/name` shape and uniqueness of every
/// target, and the frozen paths of `invariants.toml` being covered by
/// `factory.toml`. `Ok(())` when nothing is wrong.
pub fn validate(factory: &Factory, invariants: &Invariants) -> Result<(), Vec<String>> {
    let mut errors = factory.instructions.problems();

    if !(1..=SCHEMA_VERSION).contains(&factory.schema) {
        errors.push(format!(
            "factory.toml: schema is {}, must be 1..={SCHEMA_VERSION} (e.g. schema = \
             {SCHEMA_VERSION})",
            factory.schema
        ));
    }
    if !(1..=SCHEMA_VERSION).contains(&invariants.schema) {
        errors.push(format!(
            "invariants.toml: schema is {}, must be 1..={SCHEMA_VERSION} (e.g. schema = \
             {SCHEMA_VERSION})",
            invariants.schema
        ));
    }

    // The `[switch]` table (issue #199): the declared source must parse
    // as a `provider/model` reference and name a `models.chain` entry
    // (a source the chain cannot run is a configuration error, the same
    // judgement the per-model effort and advisor keys pass), and the
    // enrollment is a schema-2 feature - a schema-1 file that carries
    // the table is told to bump, so the version stamp always names what
    // the file really uses. A table absent stands untouched.
    if !SwitchManifest::is_absent(&factory.switch) {
        if factory.schema < 2 {
            errors.push(format!(
                "factory.toml: the [switch] table requires schema = 2; the file declares \
                 schema {0}",
                factory.schema
            ));
        }
        if let Some(source) = factory.switch.source.as_deref() {
            if source.trim().is_empty() {
                errors.push(
                    "factory.toml: switch.source is empty - name the model or drop the field"
                        .into(),
                );
            } else if crate::capabilities::parse_model_ref(source).is_none() {
                errors.push(format!(
                    "factory.toml: switch.source {source:?} is not a provider/model reference \
                     (e.g. switch.source = \"provider/model\")"
                ));
            } else if !factory.models.chain.contains(&source.to_string()) {
                errors.push(format!(
                    "factory.toml: switch.source {source:?} is not a models.chain entry"
                ));
            }
        }
    }

    // The [[target]] plugins (issue #293): the file's own rules - the
    // schema gate (a schema-2 feature), each reference's grammar and
    // the duplicate-name check. The source resolvability rides the
    // catalog snapshot at `spiral factory check` and at the daemon's
    // load; the queue-time and dispatch-time checks deny jobs at their
    // own points, never here (the pure validate carries no snapshot).
    for error in crate::plugins::definition_errors(factory) {
        errors.push(error);
    }

    if factory.trusted_authors.is_empty() {
        errors.push(
            "factory.toml: trusted_authors must not be empty (e.g. trusted_authors = \
             [\"your-github-login\"])"
                .into(),
        );
    }

    // The `[builder]` context override (issue #136): a mode always
    // names an expression, and neither field is empty - an empty
    // expression is a configuration error, not a runtime fallback (the
    // fallback is for expressions that render empty).
    let builder_expression = factory.builder.context_expression.as_deref().map(str::trim);
    if let Some(mode) = factory.builder.context_mode.as_deref() {
        if crate::context::ContextOverrideMode::parse(mode).is_none() {
            errors.push(format!(
                "factory.toml: builder.context_mode {mode:?} is not augment or replace"
            ));
        }
        if builder_expression.is_none() {
            errors.push(
                "factory.toml: builder.context_mode needs a builder.context_expression".into(),
            );
        }
    }
    if let Some(expression) = builder_expression {
        if expression.is_empty() {
            errors.push("factory.toml: builder.context_expression is empty".into());
        }
    }

    // The `[pipeline]` stages (issue #200): the hard stage maximum,
    // key/step slugs, duplicates and capacities are the file's rules -
    // validated here, so the factory check refuses a definition the
    // queue would otherwise have to trust at admission time.
    for error in crate::stage_pipeline::validate_stage_defs(&factory.pipeline.stages) {
        errors.push(format!("factory.toml: {error}"));
    }

    let budgets = [
        (
            "budgets.retries_per_item",
            factory.budgets.retries_per_item,
            invariants.ceilings.retries_per_item,
            3,
        ),
        (
            "budgets.run_minutes",
            factory.budgets.run_minutes,
            invariants.ceilings.run_minutes,
            60,
        ),
        (
            "budgets.runs_per_hour",
            factory.budgets.runs_per_hour,
            invariants.ceilings.runs_per_hour,
            10,
        ),
        (
            "improve.max_open",
            factory.improve.max_open,
            invariants.ceilings.improve_max_open,
            3,
        ),
    ];
    for (name, value, ceiling, example) in budgets {
        if value == 0 {
            errors.push(format!(
                "factory.toml: {name} must be greater than 0 (e.g. {name} = {example})"
            ));
        }
        if value > ceiling {
            errors.push(format!(
                "factory.toml: {name} is {value}, above the invariants.toml ceiling {ceiling} \
                 (e.g. a value at or below {ceiling})"
            ));
        }
    }

    // The script budgets (issue #201): positive, and each measured
    // against its optional ceiling - a ceiling of 0 (unset) means the
    // ceiling applies not.
    let script_budgets = [
        (
            "budgets.script_seconds",
            factory.budgets.script_seconds,
            invariants.ceilings.script_seconds,
            30,
        ),
        (
            "budgets.script_operations",
            factory.budgets.script_operations,
            invariants.ceilings.script_operations,
            200,
        ),
    ];
    for (name, value, ceiling, example) in script_budgets {
        if value == 0 {
            errors.push(format!(
                "factory.toml: {name} must be greater than 0 (e.g. {name} = {example})"
            ));
        }
        if ceiling > 0 && value > ceiling {
            errors.push(format!(
                "factory.toml: {name} is {value}, above the invariants.toml ceiling {ceiling} \
                 (e.g. a value at or below {ceiling})"
            ));
        }
    }

    // The desktop budgets (issue #1561): positive, and each measured
    // against its optional ceiling - a ceiling of 0 (unset) means the
    // ceiling applies not. The ceilings are optional because
    // `invariants.toml` is frozen, so a definition written before the
    // desktop provider keeps parsing.
    let desktop_budgets: [(&str, u64, u64, u64); 3] = [
        (
            "budgets.max_desktops",
            factory.budgets.max_desktops,
            invariants.ceilings.max_desktops,
            2,
        ),
        (
            "budgets.desktop_disk_bytes",
            factory.budgets.desktop_disk_bytes,
            invariants.ceilings.desktop_disk_bytes,
            21_474_836_480,
        ),
        (
            "budgets.desktop_boot_seconds",
            factory.budgets.desktop_boot_seconds,
            invariants.ceilings.desktop_boot_seconds,
            120,
        ),
    ];
    for (name, value, ceiling, example) in desktop_budgets {
        if value == 0 {
            errors.push(format!(
                "factory.toml: {name} must be greater than 0 (e.g. {name} = {example})"
            ));
        }
        if ceiling > 0 && value > ceiling {
            errors.push(format!(
                "factory.toml: {name} is {value}, above the invariants.toml ceiling {ceiling} \
                 (e.g. a value at or below {ceiling})"
            ));
        }
    }

    // The command deadline (issue #285): a deadline of zero is not a
    // bound at all - it is a configuration error, not an "immediate"
    // kill. It carries no invariant ceiling: it always sits far below
    // the run's own `run_minutes` bound by construction, and the uses
    // clamp it to the attempt ceiling (`min(deadline, timeout)`).
    if factory.budgets.command_deadline_seconds == 0 {
        errors.push(
            "factory.toml: budgets.command_deadline_seconds must be greater than 0 (e.g. \
             budgets.command_deadline_seconds = 300)"
                .to_string(),
        );
    }

    if factory.models.chain.is_empty() {
        errors.push(
            "factory.toml: models.chain must not be empty (e.g. models.chain = \
             [\"provider/model\"])"
                .into(),
        );
    }

    // The discovery providers (issue #352): unique names, non-empty
    // URLs - a duplicate name would silently shadow another provider's
    // cache entry, and a blank URL could never be probed.
    let mut seen_providers: Vec<&str> = Vec::new();
    for provider in &factory.providers {
        if provider.name.is_empty() {
            errors.push(
                "factory.toml: providers[].name must not be empty (e.g. \
                 [[providers]] name = \"llamacpp\")"
                    .to_string(),
            );
        } else if seen_providers.contains(&provider.name.as_str()) {
            errors.push(format!(
                "factory.toml: providers name {:?} is declared twice - names key the \
                 discovery cache and must be unique",
                provider.name
            ));
        } else {
            seen_providers.push(&provider.name);
        }
        if provider.url.trim().is_empty() {
            errors.push(format!(
                "factory.toml: providers[{}].url is empty - the probe endpoint must be a \
                 non-empty URL (e.g. url = \"http://127.0.0.1:8080\")",
                provider.name
            ));
        }
    }

    // The requested efforts (issue #105): every key must name a chain
    // entry (a misspelled or departed model is an error, not a silent
    // no-op) and every value must be a level name the vocabulary
    // carries (`minimal`/`low`/`medium`/`high`, case-insensitive). A
    // chain without efforts stands: level-free is every run's stance.
    for model in &factory.models.paused {
        if !factory.models.chain.contains(model) && !factory.models.verify.contains(model) {
            errors.push(format!(
                "factory.toml: models.paused entry {model:?} is not a models.chain or \
                 models.verify entry"
            ));
        }
    }
    errors.extend(verifier_model_errors(factory));
    for (model, effort) in &factory.models.efforts {
        if !factory.models.chain.contains(model) {
            errors.push(format!(
                "factory.toml: models.efforts key {model:?} is not a models.chain entry"
            ));
        }
        if crate::capabilities::EffortLevel::parse_name(effort).is_none() {
            errors.push(format!(
                "factory.toml: models.efforts for {model:?} is {effort:?} - one of \
                 minimal/low/medium/high"
            ));
        }
    }

    // The pipeline-level effort and advisor defaults with the per-step
    // advisor overrides (issue #213), spelled the same way their
    // per-model cousins are: the default effort must be a level name
    // the vocabulary carries, the advisor identifiers - pipeline
    // default and per-step override alike - are never empty (an empty
    // string is a config typo, not "no advisor"; omitting the field is
    // how a step says none), and an advisor override must name a chain
    // entry the way an effort override does. Fields absent stand: the
    // harness default is every step's level, no advisor every step's
    // company.
    if let Some(effort) = factory.models.effort.as_deref() {
        if crate::capabilities::EffortLevel::parse_name(effort).is_none() {
            errors.push(format!(
                "factory.toml: models.effort is {effort:?} - one of minimal/low/medium/high"
            ));
        }
    }
    if factory.models.advisor.as_deref().map(str::trim) == Some("") {
        errors.push(
            "factory.toml: models.advisor is empty - name the model or drop the field".into(),
        );
    }
    for (model, advisor) in &factory.models.advisors {
        if !factory.models.chain.contains(model) {
            errors.push(format!(
                "factory.toml: models.advisors key {model:?} is not a models.chain entry"
            ));
        }
        if advisor.trim().is_empty() {
            errors.push(format!(
                "factory.toml: models.advisors for {model:?} is empty - name the model or \
                 drop the field"
            ));
        }
    }

    // The [agent] block and every target's override (issue #185): one
    // report, with everything else. The base block is judged once, each
    // override by the fields it names - the resolved values inherit any
    // field the override leaves unset, so an inherited value is already
    // judged above.
    errors.extend(agent_block_errors("agent", &factory.agent));
    for (i, target) in factory.target.iter().enumerate() {
        if let Some(over) = &target.agent {
            errors.extend(agent_block_errors(&format!("target[{i}].agent"), over));
        }
    }

    // The funding routes (issue #254): every key must name a provider a    // chain entry carries (the `provider/model` ref's provider part -
    // `""` and bare legacy names have none) and every value must be a
    // route name (`subscription`/`hosted`/`byok`, case-insensitive). A
    // table absent or empty stands: hosted is every provider's default.
    let chain_providers: Vec<&str> = factory
        .models
        .chain
        .iter()
        .filter_map(|entry| crate::capabilities::parse_model_ref(entry))
        .map(|(provider, _)| provider)
        .collect();
    for (provider, route) in &factory.models.routes {
        if !chain_providers.contains(&provider.as_str()) {
            errors.push(format!(
                "factory.toml: models.routes key {provider:?} is not a models.chain \
                 entry's provider"
            ));
        }
        if crate::model_fallback::Route::parse(route).is_none() {
            errors.push(format!(
                "factory.toml: models.routes for {provider:?} is {route:?} - one of \
                 subscription/hosted/byok"
            ));
        }
    }

    // The legacy aliases (issue #254): a key is a bare model name (no
    // `/`, never empty) and a value is a `provider/model` ref, another
    // alias or a chain-entry text - anything else resolves to nothing
    // at dispatch time and is refused at the definition, where the
    // problem is a config typo, not a run.
    let model_texts: Vec<&str> = factory.models.chain.iter().map(String::as_str).collect();
    for (name, value) in &factory.models.aliases {
        if name.is_empty() || name.contains('/') {
            errors.push(format!(
                "factory.toml: models.aliases key {name:?} is not a bare legacy model name"
            ));
        }
        if value.is_empty() {
            errors.push(format!(
                "factory.toml: models.aliases for {name:?} is empty"
            ));
        } else if value.contains('/') {
            if crate::capabilities::parse_model_ref(value).is_none() {
                errors.push(format!(
                    "factory.toml: models.aliases for {name:?} is {value:?} - not a usable \
                     provider/model ref"
                ));
            }
        } else if !factory.models.aliases.contains_key(value)
            && !model_texts.contains(&value.as_str())
        {
            errors.push(format!(
                "factory.toml: models.aliases for {name:?} is {value:?} - a bare name no \
                 alias or chain entry carries"
            ));
        }
    }

    // The dispatch resolution (issue #254): the declared chain must
    // resolve into a dispatch plan - every route a route name, every
    // alias resolvable, no cycles; the planner's error joins the
    // definition's problems (the empty-chain error above already names
    // the one the planner would repeat).
    if !factory.models.chain.is_empty() {
        match crate::model_fallback::dispatch(&factory.models) {
            Ok(_) => {}
            Err(e) => errors.push(format!("factory.toml: models.chain does not dispatch: {e}")),
        }
    }

    // The quality budget (spiral #116): the known-metric, non-empty and
    // duplicate-free rule of the section - the same messages the
    // capture's load would raise.
    if let Some(budget) = &factory.quality_budget {
        errors.extend(crate::quality::quality_budget_errors(budget));
    }

    // The agent backend (issue #284): the selection is one of the two
    // backends the layer ships, and the budget fields are either off or
    // meaningful - a zero token ceiling is a configuration error, not a
    // silent unlimited (an explicit 0 would refuse every dispatch, and
    // a misspelling would silently fall back to `single`).
    if let Some(name) = &factory.backend.name {
        if crate::backend::parse_backend_name(name).is_none() {
            errors.push(format!(
                "factory.toml: backend.name {name:?} is not single or resumable"
            ));
        }
    }
    if factory.backend.max_item_tokens == Some(0) {
        errors.push(
            "factory.toml: backend.max_item_tokens must be greater than 0 (or left unset)".into(),
        );
    }
    if factory.backend.max_item_tokens.is_some()
        && factory.backend.name.as_deref().unwrap_or("single") != "resumable"
    {
        // The usage ceiling needs a usage accumulator: the single
        // backend keeps none, so a ceiling on it would sit silently
        // inert - a configuration error, not a silently dead row.
        errors.push(
            "factory.toml: backend.max_item_tokens needs backend.name = \"resumable\" \
             (the single backend keeps no usage accumulator)"
                .into(),
        );
    }

    // The external tracker (issue #284): every explicit state map value
    // must name an internal state - a mapping the fold cannot apply is
    // a configuration error, not a silently inert row.
    if let Some(problem) = crate::tracker::state_map_problem(&factory.tracker.states) {
        errors.push(format!("factory.toml: {problem}"));
    }

    // The [runbook] table (issue #231): the delivery playbook needs at
    // least one independent-review step, the RSI runbook needs circuit
    // breakers, and the scheduled recipe needs breakers plus a merge
    // authority distinct from its deploy authority. One report, with
    // everything else.
    if let Some(runbook) = &factory.runbook {
        errors.extend(crate::runbook::runbook_errors(runbook));
    }

    // The `[outbox]` table (issue #1594): the channel must be a name the
    // connector set knows and the endpoint must not be empty - a
    // half-configured channel is a configuration error, not a silent
    // dead end. The secret (the webhook URL's token or the bot token)
    // is never in this file, so there is nothing else to check here.
    if let Some(outbox) = &factory.outbox {
        if outbox.channel.trim().is_empty() {
            errors.push("factory.toml: outbox.channel must not be empty".into());
        } else if !crate::outbox::connector_knows(&outbox.channel) {
            errors.push(format!(
                "factory.toml: outbox.channel {:?} is not feishu or telegram",
                outbox.channel
            ));
        }
        if outbox.endpoint.trim().is_empty() {
            errors.push("factory.toml: outbox.endpoint must not be empty".into());
        }
    }

    let mut seen = Vec::new();
    for (i, target) in factory.target.iter().enumerate() {
        // The slug rules (issue #225): every target is judged by the one
        // repository-slug validator the webhook payloads and the item
        // refs judge by, so a slug the event side accepts the
        // configuration side accepts too. The dot-prefixed special
        // repositories stay valid; traversal and off-alphabet text are
        // refused with the validator's own reason.
        if let Err(e) = crate::repo_slug::parse(&target.repo) {
            errors.push(format!(
                "factory.toml: target[{}].repo {:?} is not owner/name: {}",
                i,
                target.repo,
                e.reason()
            ));
        }
        if seen.contains(&target.repo) {
            errors.push(format!(
                "factory.toml: target[{}].repo {:?} appears more than once",
                i, target.repo
            ));
        }
        seen.push(target.repo.clone());
        // The owner field (issue #126): when present it must name a
        // person as an email - never an opaque internal account id (the
        // ids of one system do not mean anything in another; the email
        // is the portable spelling). Collected with everything else, one
        // report.
        if let Some(owner) = &target.owner {
            if let Some(problem) = crate::owners::owner_problem(owner) {
                errors.push(format!(
                    "factory.toml: target[{}].owner {owner:?} {problem}",
                    i
                ));
            }
        }
        // The human review gate (issue #129): a gate with an empty
        // reviewer pool would hold every merge forever - nobody could
        // ever be assigned, so the configuration is an error up front,
        // never a silent dead end.
        if target.human_review && target.reviewers.is_empty() {
            errors.push(format!(
                "factory.toml: target[{}].repo {:?} turns the human review gate on with an \
                 empty reviewers pool",
                i, target.repo
            ));
        }
        // The line automation id (issue #196): present, it must render -
        // a literal id (no {{placeholder}}) is refused, a literal id
        // carried across lines is exactly the misrouting pitfall, and a
        // malformed placeholder is a configuration error, never a
        // half-rendered stamp at import time.
        if let Some(template) = &target.line_automation_id {
            if let Some(problem) = line_template_problem(template) {
                errors.push(format!(
                    "factory.toml: target[{}].repo {:?} line_automation_id {template:?} \
                     {problem} (e.g. \"watch-{{{{line}}}}\")",
                    i, target.repo
                ));
            }
        }
    }

    // The workspace concurrency (issue #196): a declared ceiling of
    // zero would hold nothing - every run would be refused at
    // admission. One run is the floor.
    if factory.max_simultaneous_runs == Some(0) {
        errors.push(
            "factory.toml: max_simultaneous_runs is 0 - declare at least 1 or drop the field"
                .into(),
        );
    }
    // The review thresholds (issue #196): a table naming nothing is a
    // mistake (the declare-nothing posture is dropping the table), and
    // a threshold of zero would pass the gate every time - refused, so
    // the file cannot promise a gate it never keeps.
    if let Some(thresholds) = &factory.review_thresholds {
        if thresholds.is_empty() {
            errors.push(
                "factory.toml: [review_thresholds] declares nothing - name at least one of \
                 merge_approvals/park_rejections or drop the table"
                    .into(),
            );
        }
        if thresholds.merge_approvals == Some(0) {
            errors.push(
                "factory.toml: review_thresholds.merge_approvals is 0 - declare at \
                       least 1 or drop the field"
                    .into(),
            );
        }
        if thresholds.park_rejections == Some(0) {
            errors.push(
                "factory.toml: review_thresholds.park_rejections is 0 - declare at \
                       least 1 or drop the field"
                    .into(),
            );
        }
    }

    // The runner fleet declarations (issue #208): names are the
    // selections' vocabulary, so an empty or repeated name is an error;
    // a member is an email-shaped principal (the resolved owner's
    // spelling), never an opaque account id - the ids of one system do
    // not mean anything in another.
    let mut seen_fleets: Vec<&String> = Vec::new();
    for (i, fleet) in factory.runner_fleets.iter().enumerate() {
        if fleet.name.trim().is_empty() {
            errors.push(format!("factory.toml: runner_fleets[{i}].name is empty"));
        }
        if seen_fleets.contains(&&fleet.name) {
            errors.push(format!(
                "factory.toml: runner_fleets[{i}].name {:?} appears more than once",
                fleet.name
            ));
        }
        seen_fleets.push(&fleet.name);
        for (j, member) in fleet.members.iter().enumerate() {
            if member.trim().is_empty() {
                errors.push(format!(
                    "factory.toml: runner_fleets[{i}].members[{j}] is empty"
                ));
                continue;
            }
            if let Some(problem) = crate::owners::owner_problem(member) {
                errors.push(format!(
                    "factory.toml: runner_fleets[{i}].members[{j}] {member:?} {problem}"
                ));
            }
        }
        // The fleet's concurrent-run ceiling (issue #184): a cap of zero
        // can never run - an honest configuration error, not a silent
        // dead fleet.
        if let Some(cap) = fleet.max_concurrent {
            if cap < 1 {
                errors.push(format!(
                    "factory.toml: runner_fleets[{i}].max_concurrent is {cap} - a \
                     fleet that can never run caps nothing, use 1 or more"
                ));
            }
        }
    }

    // The targets' explicit runner selections (issue #208): a name must
    // be a declared fleet (a typo is a configuration error, never a
    // silent reassignment at dispatch), and a restricted selection
    // needs its target's own owner at compile time - the resolution's
    // dispatch-time principal is the resolved owner, so a fleet that
    // names members is unresolvable for a target without one.
    for (i, target) in factory.target.iter().enumerate() {
        let Some(runner) = target.runner.as_deref().map(str::trim) else {
            continue;
        };
        if runner.is_empty() {
            errors.push(format!(
                "factory.toml: target[{i}].repo {:?} names an empty runner",
                target.repo
            ));
            continue;
        }
        match factory
            .runner_fleets
            .iter()
            .find(|fleet| fleet.name == runner)
        {
            None => errors.push(format!(
                "factory.toml: target[{i}].runner {runner:?} is not a declared \
                 [[runner_fleets]] name",
            )),
            Some(fleet) => {
                if !fleet.members.is_empty() && target.owner.is_none() {
                    errors.push(format!(
                        "factory.toml: target[{i}].runner {runner:?} is restricted to \
                         members, but the target names no owner to check against",
                    ));
                }
            }
        }
    }

    for path in &invariants.frozen.paths {
        if !factory.frozen.paths.contains(path) {
            errors.push(format!(
                "invariants.toml: frozen path {path:?} is not listed in factory.toml's frozen.paths"
            ));
        }
    }

    // The [ci] table (issue #118): glob hygiene, and the security
    // allowlist may not be empty when the table is present - full CI
    // must stay forceable (pitfall 1). Absent table: all lists empty,
    // every diff full CI, nothing to check.
    if factory.ci != Ci::default() {
        let lists = [
            ("ci.code_paths", &factory.ci.code_paths),
            ("ci.config_paths", &factory.ci.config_paths),
            ("ci.manifest_paths", &factory.ci.manifest_paths),
            ("ci.security_paths", &factory.ci.security_paths),
        ];
        for (name, list) in lists {
            let mut seen: Vec<&String> = Vec::new();
            for glob in list {
                if glob.trim().is_empty() {
                    errors.push(format!("factory.toml: {name} holds an empty glob"));
                }
                if seen.contains(&glob) {
                    errors.push(format!("factory.toml: {name} repeats the glob {glob:?}"));
                }
                seen.push(glob);
            }
        }
        if factory.ci.security_paths.is_empty() {
            errors.push(
                "factory.toml: ci.security_paths (the security allowlist) must not be empty \
                 (e.g. security_paths = [\".github/workflows/**\"])"
                    .into(),
            );
        }
    }

    // The [alerting] table (issue #5169): each limit on its own.
    if let Some(alerting) = &factory.alerting {
        if !(1..=1440).contains(&alerting.repeat_minutes) {
            errors.push("factory.toml: alerting.repeat_minutes must be 1 to 1440".to_string());
        }
        if !(1..=100).contains(&alerting.escalate_after) {
            errors.push("factory.toml: alerting.escalate_after must be 1 to 100".to_string());
        }
        if alerting.escalate_to.trim().is_empty() {
            errors.push("factory.toml: alerting.escalate_to must name an owner".to_string());
        }
    }
    // The [[alert]] rules (issue #5240): named once, limits in range.
    let mut names = std::collections::BTreeSet::new();
    for rule in &factory.alert {
        let name = rule.name.trim();
        if name.is_empty() || !names.insert(name) {
            errors.push("factory.toml: every alert needs a name of its own".to_string());
        }
        if !(1..=1440).contains(&rule.window_minutes) {
            errors.push("factory.toml: alert.window_minutes must be 1 to 1440".to_string());
        }
        if !(1..=100).contains(&rule.fire_percent) || rule.clear_at() >= rule.fire_percent {
            errors.push(
                "factory.toml: alert.fire_percent must be 1 to 100 and above clear_percent"
                    .to_string(),
            );
        }
    }

    // The [merge_gate] table (issue #235): rule hygiene - unique ids,
    // non-empty reasons, at least one matcher per rule, no empty glob or
    // pattern, a label prefix of the `name-` shape, and a mode spelled
    // in the ladder's vocabulary (the parse already rejects other
    // words; the deny_unknown_fields rejects other keys).
    if factory.merge_gate.mode != MergeGateMode::Off || !factory.merge_gate.rules.is_empty() {
        let mut seen: Vec<&String> = Vec::new();
        for (i, rule) in factory.merge_gate.rules.iter().enumerate() {
            if seen.contains(&&rule.id) {
                errors.push(format!(
                    "factory.toml: merge_gate.rules[{}].id {:?} repeats a rule id",
                    i, rule.id
                ));
            }
            seen.push(&rule.id);
            if rule.id.trim().is_empty() {
                errors.push(format!(
                    "factory.toml: merge_gate.rules[{}].id must not be empty",
                    i
                ));
            }
            if rule.reason.trim().is_empty() {
                errors.push(format!(
                    "factory.toml: merge_gate.rules[{}].id {:?} carries an empty \
                     reason - a label without a posted reason is a held nobody \
                     can audit (issue #235 pitfall 8)",
                    i, rule.id
                ));
            }
            let matchers = !rule.path_globs.is_empty()
                || !rule.content_patterns.is_empty()
                || !rule.secret_paths.is_empty()
                || rule.max_added.is_some()
                || rule.max_removed.is_some();
            if !matchers {
                errors.push(format!(
                    "factory.toml: merge_gate.rules[{}] {:?} names no matcher - \
                     give it path_globs, content_patterns, secret_paths or a size threshold",
                    i, rule.id
                ));
            }
            for (name, list) in [
                ("path_globs", &rule.path_globs),
                ("secret_paths", &rule.secret_paths),
                ("exclude_paths", &rule.exclude_paths),
            ] {
                let mut rule_seen: Vec<&String> = Vec::new();
                for glob in list {
                    if glob.trim().is_empty() {
                        errors.push(format!(
                            "factory.toml: merge_gate.rules[{}] {}.{} holds an empty glob",
                            i, rule.id, name
                        ));
                    }
                    if rule_seen.contains(&glob) {
                        errors.push(format!(
                            "factory.toml: merge_gate.rules[{}] {}.{} repeats the \
                             glob {glob:?}",
                            i, rule.id, name
                        ));
                    }
                    rule_seen.push(glob);
                }
            }
            for pattern in &rule.content_patterns {
                if pattern.trim().is_empty() {
                    errors.push(format!(
                        "factory.toml: merge_gate.rules[{}] {}.content_patterns \
                         holds an empty pattern",
                        i, rule.id
                    ));
                }
            }
            if let Some(max) = rule.max_added {
                if max == 0 {
                    errors.push(format!(
                        "factory.toml: merge_gate.rules[{}] {}.max_added is 0 - \
                         drop the size matcher instead of a rule that never fires",
                        i, rule.id
                    ));
                }
            }
            if let Some(max) = rule.max_removed {
                if max == 0 {
                    errors.push(format!(
                        "factory.toml: merge_gate.rules[{}] {}.max_removed is 0 - \
                         drop the size matcher instead of a rule that never fires",
                        i, rule.id
                    ));
                }
            }
        }
        if let Some(prefix) = factory.merge_gate.label_prefix.as_deref() {
            if !prefix.ends_with('-') || prefix.len() < 2 {
                errors.push(format!(
                    "factory.toml: merge_gate.label_prefix {prefix:?} must end in \
                     '-' - it prefixes the outcome labels the gate manages"
                ));
            }
        }
    }

    // The [flags] table (issue #238): the feature-flag gate's hygiene -
    // a policy that requires gating names at least one user-facing
    // glob, the flipped-on names satisfy the policy's own convention,
    // and the enabled list never repeats. The absent table has nothing
    // to check here.
    if let Some(flags) = &factory.flags {
        if flags.require && flags.user_paths.is_empty() {
            errors.push(
                "factory.toml: flags.require is true while flags.user_paths is empty - \
                 a gate that can never name a user-facing change is a misconfiguration"
                    .into(),
            );
        }
        let mut seen: Vec<&String> = Vec::new();
        for name in &flags.enabled {
            if name.trim().is_empty() {
                errors.push("factory.toml: flags.enabled holds an empty flag name".into());
            }
            if !crate::flags::name_matches_convention(flags, name) {
                errors.push(format!(
                    "factory.toml: flags.enabled names {name:?} - it does not satisfy \
                     the [flags].naming convention the same table declares"
                ));
            }
            if seen.contains(&name) {
                errors.push(format!(
                    "factory.toml: flags.enabled repeats the flag {name:?}"
                ));
            }
            seen.push(name);
        }
    }

    // The [diff_guard] table (issue #243): glob hygiene - the exclusions
    // may never be empty nor repeat, the same messages the ci hygiene
    // carries. An absent table has nothing to check here.
    if !factory.diff_guard.is_absent() {
        if let Some(paths) = &factory.diff_guard.exclude_paths {
            let mut seen: Vec<&String> = Vec::new();
            for glob in paths {
                if glob.trim().is_empty() {
                    errors
                        .push("factory.toml: diff_guard.exclude_paths holds an empty glob".into());
                }
                if seen.contains(&glob) {
                    errors.push(format!(
                        "factory.toml: diff_guard.exclude_paths repeats the glob {glob:?}"
                    ));
                }
                seen.push(glob);
            }
        }
    }

    // The [intake_routing] section (issue #127): the routing can only
    // narrow what the factory already watches - a `repos` entry must be
    // a target, a list never repeats an entry, and no entry is empty.
    // The absent section (the wildcard) has nothing to check here.
    if !factory.intake_routing.is_absent() {
        errors.extend(crate::intake_registry::routing_errors(
            &factory.intake_routing,
            &factory.target,
        ));
    }

    // The [permissions] table (issue #157): each declared capability
    // needs a non-empty scopes list of `action:resource` tokens - an
    // entry that authorizes nothing is a configuration error, not a
    // silent gap. The absent table has nothing to check here.
    errors.extend(crate::permissions::validation_errors(&factory.permissions));

    // The [merge] table (issue #246): the manifest, when present, must
    // resolve - every scope a `permission:level` token, no duplicated
    // permission. The absent table has nothing to check here.
    errors.extend(crate::merge_permissions::validation_errors(
        factory.merge.as_ref(),
    ));

    // The [merge_policy] table (issue #229): the standing merge
    // authorization's own gate. An armed policy must keep the pinned
    // commit - the whole point of the policy is merging exactly what the
    // reviewer covered - and must name the capability modes it rides;
    // the names themselves come from the capability vocabulary, never
    // free text.
    if factory.merge_policy.method.is_none() && !factory.merge_policy.fallback.is_empty() {
        errors.push("factory.toml: merge_policy.fallback needs merge_policy.method".into());
    }
    if factory.merge_policy.enabled {
        if !factory.merge_policy.require_pinned_commit {
            errors.push(
                "factory.toml: merge_policy.enabled without require_pinned_commit is refused \
                 (issue #229): an auto-merge that does not pin the reviewed commit can merge \
                 code no one reviewed"
                    .into(),
            );
        }
        if factory.merge_policy.allowed_capability_modes.is_empty() {
            errors.push(
                "factory.toml: merge_policy.enabled lists no allowed_capability_modes - an \
                 armed policy must name the capability modes it rides"
                    .into(),
            );
        }
    }
    for mode in &factory.merge_policy.allowed_capability_modes {
        if !MERGE_POLICY_MODES.contains(&mode.as_str()) {
            errors.push(format!(
                "factory.toml: merge_policy.allowed_capability_modes {mode:?} is not a \
                 capability mode - one of {}",
                MERGE_POLICY_MODES.join("/")
            ));
        }
    }

    // The [scheduling] table (issue #242): the scheduler's own hygiene
    // - reference shapes, no self-dependency, group caps and retry
    // limits inside the invariants ceiling. The absent table has
    // nothing to check here.
    if !factory.scheduling.is_absent() {
        errors.extend(
            factory
                .scheduling
                .validation_errors(invariants.ceilings.retries_per_item),
        );
    }

    // The [commit_attribution] table (issue #203): the policy's
    // allowlist entries are author identities the factory spells the
    // one way every surface does - email addresses. A non-email entry
    // is a config error, not a runtime surprise.
    if let Some(policy) = &factory.commit_attribution {
        for author in &policy.allowlist {
            if !crate::owners::is_email(author.trim()) {
                errors.push(format!(
                    "factory.toml: commit_attribution.allowlist entry {author:?} is not an \
                     email address (form person@example.com)"
                ));
            }
        }
    }

    // The [identity] table (issue #291): the run's git commit
    // identity - the definition-wide table and every target's own
    // override are checked alike: fields non-empty, emails in email
    // form, the committer pair named together, and a `fallback =
    // "error"` table complete (the demand the run-time refusal is
    // never left to discover as a surprise).
    if let Some(identity) = &factory.identity {
        errors.extend(identity.validation_errors("the [identity] table"));
    }
    for target in &factory.target {
        if let Some(identity) = &target.identity {
            errors.extend(
                identity.validation_errors(&format!("target {}'s identity override", target.repo)),
            );
        }
    }

    // The [credential_scopes] table (issue #288): the door's config
    // hygiene - every `runs` value names a defined set, every set
    // holds at least one credential from the closed vocabulary, and
    // the host lists are non-empty and deduplicated. The absent (or
    // present-but-empty) table has nothing to check here.
    errors.extend(factory.credential_scopes.validation_errors());

    // The [[usage_windows]] array (issue #1866): every window's id is
    // non-empty, unique across the array, and the reset cadence is
    // recognized. The absent array has nothing to check here.
    if !factory.usage_windows.is_empty() {
        let mut seen_ids = std::collections::BTreeSet::new();
        for (idx, window) in factory.usage_windows.iter().enumerate() {
            if window.id.trim().is_empty() {
                errors.push(format!(
                    "factory.toml: usage_windows[{idx}].id is empty - window ids must be \
                     non-empty strings"
                ));
            } else if !seen_ids.insert(&window.id) {
                errors.push(format!(
                    "factory.toml: usage_windows[{idx}].id {:?} is duplicated - window ids \
                     must be unique",
                    window.id
                ));
            }
            // Validate reset cadence
            if !matches!(
                window.reset_cadence.as_str(),
                "daily" | "weekly" | "monthly" | "never"
            ) {
                errors.push(format!(
                    "factory.toml: usage_windows[{idx}].reset_cadence {:?} is not recognized - \
                     must be one of: daily, weekly, monthly, never",
                    window.reset_cadence
                ));
            }
        }
    }

    // The [image_variants] section (issue #341): each variant must have
    // a unique name, non-empty required_tools list, and no empty tool
    // names. Absent section (empty vec) means no variant management.
    if !factory.image_variants.is_empty() {
        let mut seen_names: Vec<&str> = Vec::new();
        for (i, variant) in factory.image_variants.iter().enumerate() {
            if variant.name.trim().is_empty() {
                errors.push(format!(
                    "factory.toml: image_variants[{i}].name must not be empty"
                ));
            } else if seen_names.contains(&variant.name.as_str()) {
                errors.push(format!(
                    "factory.toml: image_variants[{i}].name {:?} appears more than once",
                    variant.name
                ));
            }
            seen_names.push(&variant.name);

            if variant.base_image.trim().is_empty() {
                errors.push(format!(
                    "factory.toml: image_variants[{i}].base_image must not be empty"
                ));
            }

            if variant.required_tools.is_empty() {
                errors.push(format!(
                    "factory.toml: image_variants[{i}] ({:?}) must have at least one required_tool",
                    variant.name
                ));
            }

            // Check each required tool has a non-empty name.
            for (j, tool) in variant.required_tools.iter().enumerate() {
                if tool.name.trim().is_empty() {
                    errors.push(format!(
                       "factory.toml: image_variants[{}].required_tools[{}] name must not be empty",
                       i, j
                   ));
                }
            }

            // Check each deferred tool has a non-empty name.
            for (j, tool) in variant.deferred_tools.iter().enumerate() {
                if tool.name.trim().is_empty() {
                    errors.push(format!(
                       "factory.toml: image_variants[{}].deferred_tools[{}] name must not be empty",
                       i, j
                   ));
                }
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// The cross-field diagnostics (issue #155): a sub-table set while the
/// capability that would ever read it sits off - a partial section, dead
/// configuration a hot-reload cycle would happily keep. Diagnostics,
/// never errors: an operator whose factory works today keeps it working;
/// the daemon, `spiral factory check` and the reload log say the dead
/// part's name so the substitution never passes silently. One message
/// per dead pair, each naming the table, the mode and one concrete
/// alternative.
pub fn warnings(factory: &Factory) -> Vec<String> {
    let mut warnings = Vec::new();
    if factory.ci != Ci::default() && factory.modes.optimize == Mode::Off {
        warnings.push(
            "factory.toml: the [ci] table is set while modes.optimize is off - the CI rules are \
             never consulted (e.g. set modes.optimize = \"shadow\" to classify, or drop the table)"
                .into(),
        );
    }
    if !factory.intake_routing.is_absent() && factory.modes.intake != Mode::On {
        warnings.push(format!(
            "factory.toml: the [intake_routing] table is set while modes.intake is {} - the \
             routing is never consulted (e.g. set modes.intake = \"on\", or drop the table)",
            factory.modes.intake
        ));
    }
    if factory.quality_budget.is_some() && factory.modes.delivery == Mode::Off {
        warnings.push(
            "factory.toml: the [quality_budget] table is set while modes.delivery is off - the \
             budget is never enforced (e.g. set modes.delivery = \"shadow\", or drop the table)"
                .into(),
        );
    }
    if !factory.scheduling.is_absent() && factory.modes.intake != Mode::On {
        warnings.push(format!(
            "factory.toml: the [scheduling] table is set while modes.intake is {} - the \
             scheduler is never consulted (e.g. set modes.intake = \"on\", or drop the table)",
            factory.modes.intake
        ));
    }
    if let Some(policy) = &factory.commit_attribution {
        if policy.mode == crate::commit_attribution::Mode::AgentIdentity
            && policy.allowlist.is_empty()
        {
            warnings.push(
                "factory.toml: the [commit_attribution] table is set with mode \
                 agent_identity and an empty allowlist - the policy is inert (e.g. set \
                 mode = \"owner_author\", or name the agents whose commits it approves)"
                    .into(),
            );
        }
    }
    warnings
}

/// The factory version (ADR-0001 D9): FNV-1a 64-bit over the `(path,
/// content)` pairs sorted by path, hashing every path, one `0x00` byte,
/// its content, one `0x00` byte. Output is the first 12 lowercase hex
/// characters of the 16-hex digest. It identifies a configuration, not a
/// security property: any change to any path or content changes it, and so
/// does order of the input pairs (they are sorted here first).
pub fn factory_version(files: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = files.iter().collect();
    sorted.sort();
    let mut hash = FNV1A_OFFSET;
    let mut step = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    };
    for (path, content) in sorted {
        for byte in path.bytes() {
            step(byte);
        }
        step(0x00);
        for byte in content.bytes() {
            step(byte);
        }
        step(0x00);
    }
    // First 12 of the 16 lowercase hex characters (ADR-0001 D9).
    let full = format!("{hash:016x}");
    full[..12].to_string()
}
