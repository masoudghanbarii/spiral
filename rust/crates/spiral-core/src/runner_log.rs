//! spiral_core::runner_log — the runner host's log-export contract
//! (issue #194). When a runner host (a fleet VM serving work) stops
//! unexpectedly, its filesystem-local journals and boot-time service
//! logs die with it, so a post-mortem depends on logs already shipped
//! off-host. This module owns the contract of that shipping path —
//! pure, no I/O, no clock, no spawning (ADR-0001 D2):
//!
//!   - the `[log_export]` configuration (the runner host's `local.toml`
//!     table, `log_export_config`): the cloud provider's ops agent,
//!     the Spiral-owned log scope id the export lands in, the service
//!     account (workload identity) the export writes through, and the
//!     three pipeline sources;
//!   - the dedicated ops-agent config (`LogExportConfig::agent_config`)
//!     with exactly three pipelines — the runner's own service log,
//!     the *filtered* system journal (pitfall 4: a unit allowlist plus
//!     kernel-OOM / reboot / shutdown records, never the full journal
//!     — a render without a filter is refused, not produced), and the
//!     boot/provisioning output — all writing to the log scope;
//!   - the installation order (`INSTALL_STEPS`, `run_install_steps`):
//!     the ops agent is set up *before* the runner binary is
//!     downloaded (pitfall 2), and its setup is strictly best-effort —
//!     a failure is recorded as a warning and the installation
//!     continues, never aborted or even retried (pitfall 1);
//!   - the shutdown flush (`shutdown_flush`): best-effort by
//!     construction — a failed flush records its failure and the
//!     shutdown proceeds; no record ever claims a guaranteed
//!     attribution of the final events or a guaranteed SIGTERM
//!     delivery (pitfall 5);
//!   - the retention state (`RetentionPolicy`, `retention_status`):
//!     verified only when a verification pass has observed logs
//!     surviving *both* a host reboot and a host deletion against the
//!     current configuration's fingerprint — anything else is
//!     honestly `unverified`, never relied upon (pitfall 6).
//!
//! The acting half (`spiral-exec::sandbox_manager`) threads the
//! resolved scope onto the sandbox leases (the `sandbox_created` span,
//! the run's own `log_scope` attribute), and the daemon's lifecycle
//! payload surfaces the configuration state — so an operator navigates
//! from a run or work item to the corresponding host logs.

use crate::serde_json::{json, Map, Value};

// ------------------------------------------------------------- constants

/// Run-metadata attribute: the Spiral-owned log scope the run's host
/// exports its system logs to (issue #194). Rides the
/// `sandbox_created` span and the run's own record when the fleet
/// leases a host with log export configured.
pub const ATTR_LOG_SCOPE: &str = "log_scope";

/// The scope id's shape (issue #194): a Spiral-owned log scope,
/// derived from the runner host — stable across reboots by spelling,
/// never a random id a post-mortem could not re-derive.
pub fn derive_log_scope(host_id: &str) -> String {
    let sanitized: String = host_id
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let sanitized = sanitized.trim_matches('-');
    if sanitized.is_empty() {
        "spiral-runner-logs".to_string()
    } else {
        format!("spiral-{sanitized}-runner-logs")
    }
}

// --------------------------------------------------- the journal filter

/// The system journal pipeline's unit allowlist (issue #194, default):
/// the units relevant to runner operation whose records export — the
/// runner's own service, the intake daemon's and the provisioner's.
/// Never empty when the journal pipeline is rendered, and never the
/// whole journal (pitfall 4).
pub const JOURNAL_UNITS_DEFAULT: [&str; 3] = [
    "spiral-runner.service",
    "spiral-intake.service",
    "spiral-provisioner.service",
];

/// Kernel records the journal pipeline always keeps (issue #194): the
/// OOM kill events that explain an unexpectedly stopped host.
pub const JOURNAL_KERNEL_FILTER: [&str; 3] = ["Out of memory", "oom-killer", "Killed process"];

/// The system records the journal pipeline always keeps (issue #194):
/// reboot and shutdown messages, the boundary markers a post-mortem
/// reconstructs a timeline from.
pub const JOURNAL_LIFECYCLE_FILTER: [&str; 2] = ["reboot", "shutdown"];

// -------------------------------------------------------- configuration

/// The `[log_export]` table of the runner host's `local.toml` (issue
/// #194). The cloud provider's ops agent, the Spiral-owned log scope
/// the export lands in, and the three pipeline sources. The table's
/// presence with a non-empty `provider` is the feature's on switch —
/// a blank (or absent) table means system logs stay on the host only,
/// exactly as before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogExportConfig {
    /// The cloud provider's ops agent the export configures (the
    /// spelling is the operator's; Spiral cares that one is named).
    pub provider: String,
    /// The Spiral-owned log scope id, when configured explicitly.
    /// `None` derives the scope from the runner host (`host_id`).
    pub scope: Option<String>,
    /// The runner host id the scope derives from, when the scope is
    /// not spelled out (`host_id`).
    pub host_id: Option<String>,
    /// The environment variable the export's service account
    /// (workload identity) reads its write credentials from —
    /// `SPIRAL_LOG_EXPORT_KEY` by default; the credential itself is
    /// never written to configuration, spans or payloads.
    pub service_account_env: String,
    /// The runner's own service log, the first pipeline's source.
    pub runner_log_path: String,
    /// The boot-time provisioning output, the third pipeline's source.
    pub boot_log_path: String,
    /// The system journal pipeline's unit allowlist (the default set
    /// when the table names none — never empty, never absent:
    /// unfiltered is a render error, pitfall 4).
    pub journal_units: Vec<String>,
}

impl Default for LogExportConfig {
    /// The table's defaults (issue #194): the generic ops-agent
    /// spelling, the scope derived from the configured host, the
    /// standard credential environment and the spiral service log
    /// paths, with the default journal allowlist.
    fn default() -> Self {
        LogExportConfig {
            provider: "ops_agent".to_string(),
            scope: None,
            host_id: None,
            service_account_env: "SPIRAL_LOG_EXPORT_KEY".to_string(),
            runner_log_path: "/var/log/spiral-runner.log".to_string(),
            boot_log_path: "/var/log/spiral-provision.log".to_string(),
            journal_units: JOURNAL_UNITS_DEFAULT
                .iter()
                .map(|u| u.to_string())
                .collect(),
        }
    }
}

impl LogExportConfig {
    /// The Spiral-owned log scope id the export writes to (issue
    /// #194): the explicitly configured scope, or the scope derived
    /// from the configured runner host. `Err` when neither is present
    /// — an unspeakable destination is refused, never guessed.
    pub fn resolve_scope(&self) -> Result<String, String> {
        match self.scope.as_deref().map(str::trim) {
            Some(scope) if !scope.is_empty() => Ok(scope.to_string()),
            _ => match self.host_id.as_deref().map(str::trim) {
                Some(host) if !host.is_empty() => Ok(derive_log_scope(host)),
                _ => Err("the [log_export] table names no scope and no host_id \
                          — the export cannot name its destination (issue #194)"
                    .to_string()),
            },
        }
    }

    /// The configuration's validation against the write identity
    /// (issue #194, pitfall 3): logging enabled without a service
    /// account (workload identity) that can write the target log
    /// scope is refused with a clear error — the export would
    /// otherwise silently drop everything it was configured to ship.
    /// `credentials_present` answers whether the named environment
    /// variable reads non-empty on this host.
    pub fn validate(&self, credentials_present: bool) -> Result<(), String> {
        self.resolve_scope()?;
        if self.service_account_env.trim().is_empty() {
            return Err("the [log_export] table names no service_account_env — \
                        the export needs an identity to write through (issue #194)"
                .to_string());
        }
        if !credentials_present {
            return Err(format!(
                "log export is enabled but ${} reads not — \
                 enabling the export requires a service account with write access \
                 to the target log scope (issue #194)",
                self.service_account_env
            ));
        }
        Ok(())
    }

    /// The dedicated ops-agent configuration (issue #194): exactly
    /// three pipelines, every one writing to the Spiral-owned log
    /// scope. The system journal pipeline always carries its filter —
    /// the unit allowlist plus the kernel-OOM and reboot/shutdown
    /// records — because an empty allowlist or a missing filter is a
    /// render error, never a silently unfiltered export (pitfall 4).
    /// `Err` lists the problem the render refused.
    pub fn agent_config(&self) -> Result<String, String> {
        let scope = self.resolve_scope()?;
        if self.runner_log_path.trim().is_empty() || self.boot_log_path.trim().is_empty() {
            return Err(
                "the [log_export] table names no runner_log_path and no boot_log_path \
                 — all three pipelines need their sources (issue #194)"
                    .to_string(),
            );
        }
        if self.journal_units.is_empty() {
            return Err(
                "the [log_export] journal allowlist is empty — exporting the full \
                 system journal is refused; a filtered pipeline needs units or the \
                 default set (issue #194, pitfall 4)"
                    .to_string(),
            );
        }
        let mut units = String::new();
        for unit in &self.journal_units {
            let unit = unit.trim();
            if unit.is_empty() {
                return Err("the [log_export] journal allowlist carries a blank unit \
                     (issue #194)"
                    .to_string());
            }
            units.push_str(&format!("filter_units = \"{unit}\"\n"));
        }
        Ok(format!(
            "# The runner host's ops-agent configuration (issue #194) — the\n\
             # dedicated config file the logging agent is set up against.\n\
             # Retention: UNVERIFIED — survival across a host reboot and a host\n\
             # deletion has not been observed for this configuration; rely on\n\
             # nothing until a verification pass records otherwise (issue #194).\n\
             \n\
             scope = \"{scope}\"\n\
             \n\
             # Pipeline 1 of 3: the runner's own service log.\n\
             [[pipeline]]\n\
             name = \"runner_service\"\n\
             source = \"{runner}\"\n\
             destination = \"{scope}\"\n\
             \n\
             # Pipeline 2 of 3: the system journal, FILTERED (issue #194,\n\
             # pitfall 4): the runner-relevant units plus the kernel OOM and\n\
             # the reboot/shutdown records — never the full journal.\n\
             [[pipeline]]\n\
             name = \"system_journal\"\n\
             source = \"journal\"\n\
             {units}\n\
             filter_kernel = {kernel}\n\
             filter_lifecycle = {lifecycle}\n\
             destination = \"{scope}\"\n\
             \n\
             # Pipeline 3 of 3: the boot-time provisioning output — the early\n\
             # boot sequence that explains why a runner never came up.\n\
             [[pipeline]]\n\
             name = \"boot_provisioning\"\n\
             source = \"{boot}\"\n\
             destination = \"{scope}\"\n",
            runner = self.runner_log_path,
            boot = self.boot_log_path,
            units = units,
            kernel = json!(JOURNAL_KERNEL_FILTER),
            lifecycle = json!(JOURNAL_LIFECYCLE_FILTER),
        ))
    }
}

/// The `[log_export]` table out of a `local.toml` text (issue #194);
/// `None` when the table is missing or its provider is blank — the
/// export is off and the system logs stay, exactly as before.
pub fn log_export_config(text: &str) -> Option<LogExportConfig> {
    use serde::Deserialize;
    #[derive(Debug, Default, Deserialize)]
    struct Local {
        #[serde(default)]
        log_export: Table,
    }
    #[derive(Debug, Default, Deserialize)]
    struct Table {
        #[serde(default)]
        provider: String,
        #[serde(default)]
        scope: Option<String>,
        #[serde(default)]
        host_id: Option<String>,
        #[serde(default)]
        service_account_env: String,
        #[serde(default)]
        runner_log_path: String,
        #[serde(default)]
        boot_log_path: String,
        #[serde(default)]
        journal_units: Vec<String>,
    }
    let table = toml::from_str::<Local>(text).ok()?.log_export;
    let provider = table.provider.trim().to_string();
    if provider.is_empty() {
        return None;
    }
    let defaults = LogExportConfig::default();
    let units = table
        .journal_units
        .into_iter()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .collect::<Vec<_>>();
    Some(LogExportConfig {
        provider,
        scope: table.scope.filter(|s| !s.trim().is_empty()),
        host_id: table.host_id.filter(|s| !s.trim().is_empty()),
        service_account_env: if table.service_account_env.trim().is_empty() {
            defaults.service_account_env
        } else {
            table.service_account_env.trim().to_string()
        },
        runner_log_path: if table.runner_log_path.trim().is_empty() {
            defaults.runner_log_path
        } else {
            table.runner_log_path.trim().to_string()
        },
        boot_log_path: if table.boot_log_path.trim().is_empty() {
            defaults.boot_log_path
        } else {
            table.boot_log_path.trim().to_string()
        },
        journal_units: if units.is_empty() {
            defaults.journal_units
        } else {
            units
        },
    })
}

/// The prepared state of the log export for one host (issue #194):
/// `Ok(None)` when the export is off, `Ok(Some(setup))` with the
/// validated configuration and its resolved scope, or the refusal
/// (`Err`) — always with a clear problem, never a silent enable. The
/// credential lookup stays with the caller (pure: no environment
/// reads here), so the daemon and the JSON API decide it their way;
/// the refusal is a warning the callers record — the fleet runs on.
pub fn prepared_log_export(
    text: &str,
    credentials_present: impl Fn(&str) -> bool,
) -> Result<Option<PreparedLogExport>, String> {
    let Some(cfg) = log_export_config(text) else {
        return Ok(None);
    };
    cfg.validate(credentials_present(&cfg.service_account_env))?;
    Ok(Some(PreparedLogExport {
        config: cfg.clone(),
        scope: cfg.resolve_scope()?,
    }))
}

/// A validated log export (issue #194): the configuration and the
/// scope id it resolved to — what the acting wiring and the daemon
/// info carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedLogExport {
    /// The validated configuration.
    pub config: LogExportConfig,
    /// The Spiral-owned log scope id the export writes to.
    pub scope: String,
}

impl PreparedLogExport {
    /// The run metadata the scope stamps (issue #194): one attribute —
    /// the scope id, never a secret.
    pub fn run_attrs(&self) -> Vec<(&'static str, Value)> {
        vec![(ATTR_LOG_SCOPE, json!(self.scope))]
    }
}

// ------------------------------------------- the installation order

/// The installation steps, in their fixed order (issue #194, pitfall
/// 2): the ops agent's logging setup happens BEFORE the runner binary
/// is downloaded, so the early boot sequence — exactly what explains
/// why a runner never came up — is captured. Every runner
/// installation walks this order; a test pins it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStep {
    /// The ops agent's logging setup: install, configure against the
    /// dedicated config file, start the agent, verify it answers.
    LoggingSetup,
    /// The runner binary's download.
    BinaryDownload,
    /// The runner service's start.
    ServiceStart,
}

impl InstallStep {
    /// The step's stable name, for outcomes and spans.
    pub fn as_str(self) -> &'static str {
        match self {
            InstallStep::LoggingSetup => "logging_setup",
            InstallStep::BinaryDownload => "binary_download",
            InstallStep::ServiceStart => "service_start",
        }
    }
}

/// One step's outcome (issue #194): `warning` steps recorded but
/// survived; `failed` steps halted the installation behind them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepOutcome {
    /// The step this outcome answers.
    pub step: &'static str,
    /// `true` when a logging-setup failure was survived (best-effort,
    /// pitfall 1); `false` when the step failed the installation.
    pub warning: bool,
    /// The detail the outcome carries (the failure's problem, or the
    /// step's own record of success).
    pub detail: String,
}

/// One host installation (issue #194): the fixed step order, each
/// step's outcome, and whether the installation reached its end. The
/// logging setup is strictly best-effort (pitfall 1): a `logging_setup`
/// failure is recorded as a warning and the remaining steps still run;
/// no retry, no delay, no abort. A runner download or service failure
/// halts the installation behind it, as they always have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInstall {
    /// The outcomes, in step order; the vec ends at the halting
    /// failure when one step failed fatally.
    pub outcomes: Vec<StepOutcome>,
    /// Whether the installation ran every step to the end.
    pub completed: bool,
}

/// The installation's one best-effort executor (issue #194): calls
/// `apply` once per step in the fixed order and reads the results as
/// they come, so the logging-setup failure costs no waiting. A
/// `logging_setup` failure records a warning and continues (pitfall
/// 1); any later failure halts the steps after it. No I/O here — the
/// caller's `apply` does the actual work, which keeps this testable
/// with fakes (ADR-0001 D2).
pub fn run_install_steps(mut apply: impl FnMut(InstallStep) -> Result<(), String>) -> HostInstall {
    let mut outcomes = Vec::new();
    let mut completed = true;
    for step in INSTALL_STEPS {
        match apply(step) {
            Ok(()) => outcomes.push(StepOutcome {
                step: step.as_str(),
                warning: false,
                detail: "ok".to_string(),
            }),
            Err(problem) => {
                if step == InstallStep::LoggingSetup {
                    // Best-effort (pitfall 1): recorded, warned, never fatal,
                    // never retried — the installation continues unchanged.
                    outcomes.push(StepOutcome {
                        step: step.as_str(),
                        warning: true,
                        detail: problem,
                    });
                } else {
                    outcomes.push(StepOutcome {
                        step: step.as_str(),
                        warning: false,
                        detail: problem,
                    });
                    completed = false;
                    return HostInstall {
                        outcomes,
                        completed,
                    };
                }
            }
        }
    }
    HostInstall {
        outcomes,
        completed,
    }
}

/// The fixed installation order (issue #194): the ops agent first,
/// the binary download second, the service start last — the order the
/// regression test pins, so an early-boot-capturing agent never loses
/// its seat to a refactor (pitfall 2).
pub const INSTALL_STEPS: [InstallStep; 3] = [
    InstallStep::LoggingSetup,
    InstallStep::BinaryDownload,
    InstallStep::ServiceStart,
];

// -------------------------------------------- the shutdown flush

/// The shutdown flush's record (issue #194, pitfall 5): the stopping
/// condition the host recorded, honestly labelled. The flush is
/// best-effort by construction — the agent flushes what it reached
/// (the event count it observed), a failure is recorded as one, and
/// the shutdown proceeds either way. The record's every word says
/// best-effort: no code path claims a guaranteed attribution of the
/// final events or a guaranteed SIGTERM delivery — the attribution
/// attribute is literally `best_effort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownFlush {
    /// Whether the flush call answered success at all — no more than
    /// what the agent managed to reach before (or past) the stop.
    pub ok: bool,
    /// The event count the flush reported it reached; the best number
    /// the agent could name, never a promise about what a log store
    /// accepted or what happened in the final moments.
    pub events: u64,
    /// The failure detail when the flush failed.
    pub detail: String,
}

/// The flush record's attribution spelling (issue #194, pitfall 5):
/// always `best_effort`. The constant is what every record rides, so
/// nothing downstream can improve the honest answer into a promise.
pub const FLUSH_ATTRIBUTION: &str = "best_effort";

/// The best-effort shutdown flush (issue #194, pitfall 5): calls
/// `flush` once, records what it answered, and returns the record —
/// the caller's shutdown proceeds whether the call succeeded or not.
/// A failure is a record, never an abort.
pub fn shutdown_flush(flush: impl FnOnce() -> Result<u64, String>) -> ShutdownFlush {
    match flush() {
        Ok(events) => ShutdownFlush {
            ok: true,
            events,
            detail: String::new(),
        },
        Err(problem) => ShutdownFlush {
            ok: false,
            events: 0,
            detail: problem,
        },
    }
}

impl ShutdownFlush {
    /// The span attributes one flush record stamps (issue #194): the
    /// stopping condition, honestly attributed. `attribution` is
    /// always `best_effort` — the word a post-mortem reads, never a
    /// guarantee claim.
    pub fn to_attrs(&self) -> Vec<(&'static str, Value)> {
        vec![
            ("flush_ok", json!(self.ok)),
            ("flush_events", json!(self.events)),
            ("flush_detail", json!(self.detail)),
            ("attribution", json!(FLUSH_ATTRIBUTION)),
        ]
    }
}

// ------------------------------------------------- the retention state

/// One retention verification pass (issue #194, pitfall 6): what it
/// observed, when, and against which configuration fingerprint. A pass
/// that has not observed BOTH a host reboot and a host deletion is a
/// partial pass — it does not verify the record, whatever it saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionProof {
    /// The pass observed logs surviving a host reboot.
    pub reboot_observed: bool,
    /// The pass observed logs surviving a host deletion.
    pub deletion_observed: bool,
    /// When the pass ran (`ts`, the caller's clock).
    pub at: String,
    /// The configuration fingerprint the pass ran against — a proof
    /// for a configuration that has since changed proves nothing.
    pub fingerprint: String,
}

impl RetentionProof {
    /// A completed proof, ready to be recorded (issue #194): both
    /// observations made, now, against the given fingerprint.
    pub fn completed(at: String, fingerprint: String) -> Self {
        RetentionProof {
            reboot_observed: true,
            deletion_observed: true,
            at,
            fingerprint,
        }
    }
}

/// The retention state of one configuration (issue #194, pitfall 6):
/// `verified` when a completed proof names the configuration's current
/// fingerprint, `unverified` in every other case — including a proof
/// for a stale fingerprint, a partial pass, and no proof at all. The
/// unverified state is a plain fact callers document and surfaces, so
/// retention is never claimed before it is observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetentionStatus {
    /// Observed: the named proof (both a host reboot and a deletion)
    /// verified this configuration's log retention.
    Verified {
        /// When the verifying pass ran.
        at: String,
    },
    /// Not observed for the current configuration: retention must not
    /// be relied upon.
    Unverified,
}

impl RetentionStatus {
    /// The state's stable spelling, for payloads and docs.
    pub fn as_str(&self) -> &'static str {
        match self {
            RetentionStatus::Verified { .. } => "verified",
            RetentionStatus::Unverified => "unverified",
        }
    }
}

/// The retention status of one configuration (issue #194, pitfall 6):
/// `Verified` only when the recorded proof matches the current
/// configuration's fingerprint AND observed both a host reboot and a
/// host deletion; `Unverified` otherwise.
pub fn retention_status(fingerprint: &str, proof: Option<&RetentionProof>) -> RetentionStatus {
    match proof {
        Some(proof)
            if proof.fingerprint == fingerprint
                && proof.reboot_observed
                && proof.deletion_observed =>
        {
            RetentionStatus::Verified {
                at: proof.at.clone(),
            }
        }
        _ => RetentionStatus::Unverified,
    }
}

/// The configuration's retention fingerprint (issue #194): a stable
/// digest of the export-relevant configuration fields, so a proof
/// made against one configuration never claims another's retention.
/// A local FNV-1a over the rendered decision values (no external
/// dependencies — the workspace ships none beyond serde/toml).
pub fn config_fingerprint(cfg: &LogExportConfig) -> String {
    let mut material = String::new();
    material.push_str(cfg.provider.as_str());
    material.push('\u{1}');
    material.push_str(cfg.resolve_scope().unwrap_or_default().as_str());
    material.push('\u{1}');
    material.push_str(cfg.service_account_env.as_str());
    material.push('\u{1}');
    material.push_str(cfg.runner_log_path.as_str());
    material.push('\u{1}');
    material.push_str(cfg.boot_log_path.as_str());
    material.push('\u{1}');
    for unit in &cfg.journal_units {
        material.push_str(unit);
        material.push('\u{1}');
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in material.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// The retention payload rows one export state carries (issue #194):
/// the state's spelling plus — when unverified, the default until a
/// verification pass runs — the honest note the payloads attach.
pub fn retention_attrs(
    fingerprint: &str,
    proof: Option<&RetentionProof>,
) -> Vec<(&'static str, Value)> {
    let status = retention_status(fingerprint, proof);
    match &status {
        RetentionStatus::Verified { at } => vec![
            ("retention", json!(status.as_str())),
            ("retention_verified_at", json!(at)),
            (
                "retention_note",
                json!("observed across a host reboot and a host deletion"),
            ),
        ],
        RetentionStatus::Unverified => vec![
            ("retention", json!(status.as_str())),
            (
                "retention_note",
                json!(
                    "unverified: log survival across a host reboot and a host deletion \
                 has not been observed for this configuration; rely on nothing"
                ),
            ),
        ],
    }
}

// ------------------------------------------------------- span helpers

/// The `log_export_configured` span one runner startup records when
/// the export validated (issue #194): the scope, the provider and the
/// retention state — the state fold and the API read the scope off
/// it. No secret ever rides: the credential stays an environment name.
pub fn configured_span(scope: &str, provider: &str, fingerprint: &str) -> Value {
    let mut attrs = Map::new();
    attrs.insert(ATTR_LOG_SCOPE.to_string(), json!(scope));
    attrs.insert("provider".to_string(), json!(provider));
    for (name, value) in retention_attrs(fingerprint, None) {
        attrs.insert(name.to_string(), value);
    }
    json!({"attrs": attrs})
}

// --------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> LogExportConfig {
        LogExportConfig {
            host_id: Some("host-7".to_string()),
            ..LogExportConfig::default()
        }
    }

    fn home_text(toml_body: &str) -> String {
        format!("[fleet]\nendpoint = \"https://fleet.example/api\"\n\n{toml_body}")
    }

    #[test]
    fn the_scope_derives_from_the_runner_host_and_sanitizes() {
        assert_eq!(derive_log_scope("host-7"), "spiral-host-7-runner-logs");
        assert_eq!(
            derive_log_scope("Prod Host 2"),
            "spiral-prod-host-2-runner-logs"
        );
        assert_eq!(derive_log_scope("  --  "), "spiral-runner-logs");
    }

    #[test]
    fn enabling_without_a_service_account_is_refused_with_a_clear_error() {
        // Pitfall 3: logging enabled with no identity to write through.
        let mut c = cfg();
        c.service_account_env = "SPIRAL_LOG_EXPORT_KEY".to_string();
        let err = c
            .validate(false)
            .expect_err("enabled without a service account is refused");
        assert!(err.contains("SPIRAL_LOG_EXPORT_KEY"), "{err}");
        assert!(err.contains("service account"), "{err}");
        assert!(
            c.validate(true).is_ok(),
            "the credential present, the config validates"
        );
        // A blank credential environment is a refusal of its own.
        c.service_account_env = "  ".to_string();
        assert!(c.validate(true).is_err());
    }

    #[test]
    fn the_export_needs_a_speakable_scope() {
        let c = LogExportConfig {
            scope: None,
            host_id: None,
            ..LogExportConfig::default()
        };
        let err = c
            .validate(true)
            .expect_err("no scope and no host is refused");
        assert!(err.contains("host_id"), "{err}");
    }

    #[test]
    fn prepared_log_export_answers_off_on_and_a_clear_refusal() {
        let off = prepared_log_export(&home_text(""), |env| env == "SPIRAL_LOG_EXPORT_KEY");
        assert!(matches!(off, Ok(None)), "{off:?}");
        let on = home_text(
            "# the export\n[log_export]\nprovider = \"ops_agent\"\nhost_id = \"host-7\"\n",
        );
        // Pitfall 3 at the wiring's edge: the credential absent, the
        // offer refused; the credential named present by the caller's
        // lookup, the offer validated with its scope.
        let refused = prepared_log_export(&on, |_| false).expect_err("the refusal names itself");
        assert!(refused.contains("SPIRAL_LOG_EXPORT_KEY"), "{refused}");
        let setup = prepared_log_export(&on, |_| true)
            .ok()
            .flatten()
            .expect("the valid offer prepares");
        assert_eq!(setup.scope, "spiral-host-7-runner-logs");
        assert_eq!(
            setup.run_attrs(),
            vec![("log_scope", json!("spiral-host-7-runner-logs"))]
        );
    }

    #[test]
    fn the_install_plan_puts_the_logging_setup_first() {
        // Pitfall 2: the agent is set up before the binary download, so
        // the early boot output is captured by whatever runs the plan.
        let steps: Vec<&'static str> = INSTALL_STEPS.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            steps,
            vec!["logging_setup", "binary_download", "service_start"]
        );
        let first = INSTALL_STEPS.first().copied().unwrap();
        assert_eq!(first, InstallStep::LoggingSetup);
        let download = INSTALL_STEPS
            .iter()
            .position(|s| *s == InstallStep::BinaryDownload)
            .unwrap();
        assert!(
            INSTALL_STEPS[..download]
                .iter()
                .all(|s| *s == InstallStep::LoggingSetup),
            "only the logging setup may precede the binary download"
        );
    }

    #[test]
    fn a_logging_setup_failure_never_aborts_or_delays_the_installation() {
        // Pitfall 1: the setup failure is recorded and survived, and the
        // remaining steps still run to completion. The executor makes one
        // call per step — no retry, no delay, exactly the no-slowing shape.
        let called = std::cell::Cell::new(Vec::<&'static str>::new());
        let install = run_install_steps(|step| {
            let mut seen = called.take();
            seen.push(step.as_str());
            called.set(seen.clone());
            if step == InstallStep::LoggingSetup {
                Err("the ops agent install: network gone".to_string())
            } else {
                Ok(())
            }
        });
        assert!(install.completed, "{install:?}");
        assert_eq!(
            install.outcomes.iter().map(|o| o.step).collect::<Vec<_>>(),
            vec!["logging_setup", "binary_download", "service_start"]
        );
        let setup = &install.outcomes[0];
        assert!(setup.warning, "{setup:?}");
        assert!(setup.detail.contains("network gone"), "{setup:?}");
        assert!(called.take() == vec!["logging_setup", "binary_download", "service_start"]);
    }

    #[test]
    fn a_later_step_failure_halts_the_installation_behind_it() {
        // Only the logging setup is best-effort; a service failure still
        // marks the run unfinished.
        let install = run_install_steps(|step| match step {
            InstallStep::ServiceStart => Err("the unit would not start".to_string()),
            _ => Ok(()),
        });
        assert!(!install.completed, "{install:?}");
        assert_eq!(install.outcomes.len(), 3, "{install:?}");
        assert!(!install.outcomes.last().unwrap().warning);
    }

    #[test]
    fn the_agent_config_renders_three_filtered_pipelines_to_the_scope() {
        // Pitfall 4: the journal pipeline is filtered, and there is no
        // unfiltered path — an empty allowlist is a render error.
        let scope = "spiral-host-7-runner-logs";
        let text = cfg().agent_config().expect("the config renders");
        for pipeline in ["runner_service", "system_journal", "boot_provisioning"] {
            assert!(text.contains(&format!("name = \"{pipeline}\"")), "{text}");
        }
        assert_eq!(
            text.matches(&format!("destination = \"{scope}\"")).count(),
            3,
            "{text}"
        );
        assert!(text.contains(&format!("scope = \"{scope}\"")), "{text}");
        assert!(text.contains("source = \"journal\""), "{text}");
        for unit in JOURNAL_UNITS_DEFAULT {
            assert!(
                text.contains(&format!("filter_units = \"{unit}\"")),
                "{text}"
            );
        }
        for pattern in JOURNAL_KERNEL_FILTER {
            assert!(text.contains(pattern), "{text}");
        }
        for record in JOURNAL_LIFECYCLE_FILTER {
            assert!(text.contains(record), "{text}");
        }
        assert!(!text.contains("full journal export"), "{text}");
        // No path renders the journal without its filter.
        let mut unfiltered = cfg();
        unfiltered.journal_units = Vec::new();
        let err = unfiltered
            .agent_config()
            .expect_err("an empty allowlist refuses the render");
        assert!(err.contains("full system journal"), "{err}");
        // A blank unit inside the allowlist refuses the render too.
        let mut blank = cfg();
        blank.journal_units = vec!["spiral-runner.service".to_string(), "   ".to_string()];
        assert!(blank.agent_config().is_err());
        // And a config with no sources cannot render all three pipelines.
        let mut gutted = cfg();
        gutted.runner_log_path = String::new();
        assert!(gutted.agent_config().is_err());
    }

    #[test]
    fn the_shutdown_flush_is_best_effort_and_never_claims_guarantees() {
        // Pitfall 5: a failed flush is a record, and the caller's shutdown
        // proceeds — the record carries no guarantee wording anywhere.
        let failed = shutdown_flush(|| Err("the agent answered not".to_string()));
        assert!(!failed.ok, "{failed:?}");
        assert!(failed.detail.contains("answered not"), "{failed:?}");
        let attrs = failed.to_attrs();
        assert_eq!(
            attrs
                .iter()
                .find(|(n, _)| *n == "attribution")
                .map(|(_, v)| v.clone()),
            Some(json!("best_effort"))
        );
        let ok = shutdown_flush(|| Ok(7));
        assert!(ok.ok && ok.events == 7, "{ok:?}");
        // The attribute pairs of both records name the best-effort posture
        // and never a guaranteed attribution.
        for record in [failed.to_attrs(), ok.to_attrs()] {
            let rendered = format!("{record:?}");
            assert!(!rendered.contains("guaranteed"), "{rendered}");
            assert!(!rendered.contains("guarantee"), "{rendered}");
        }
        assert_eq!(FLUSH_ATTRIBUTION, "best_effort");
    }

    #[test]
    fn retention_is_unverified_until_a_pass_observes_both_survivals() {
        // Pitfall 6: nothing is verified until observed — a partial pass,
        // a stale fingerprint and no proof at all all stay unverified.
        let c = cfg();
        let fp = config_fingerprint(&c);
        assert!(!fp.is_empty());
        assert_eq!(retention_status(&fp, None), RetentionStatus::Unverified);
        let partial = RetentionProof {
            reboot_observed: true,
            deletion_observed: false,
            at: "2026-12-16T00:00:00Z".to_string(),
            fingerprint: fp.clone(),
        };
        assert_eq!(
            retention_status(&fp, Some(&partial)),
            RetentionStatus::Unverified
        );
        let stale = RetentionProof {
            reboot_observed: true,
            deletion_observed: true,
            at: "2026-12-16T00:00:00Z".to_string(),
            fingerprint: "a-moved-fingerprint".to_string(),
        };
        assert_eq!(
            retention_status(&fp, Some(&stale)),
            RetentionStatus::Unverified
        );
        let observed = RetentionProof::completed("2026-12-16T00:00:00Z".to_string(), fp.clone());
        assert_eq!(
            retention_status(&fp, Some(&observed)),
            RetentionStatus::Verified {
                at: observed.at.clone()
            }
        );
        // The config that changed re-derives a different fingerprint — the
        // proof no longer names it, and the state honestly unverifies.
        let mut changed = c;
        changed.boot_log_path = "/var/log/spiral-boot.log".to_string();
        assert_ne!(config_fingerprint(&changed), fp);
        assert_eq!(
            retention_status(&config_fingerprint(&changed), Some(&observed)),
            RetentionStatus::Unverified
        );
        let attrs = retention_attrs(&fp, None);
        assert!(attrs
            .iter()
            .any(|(n, v)| *n == "retention" && v == &json!("unverified")));
        assert!(attrs
            .iter()
            .any(|(_, v)| v.as_str().unwrap_or_default().contains("unverified")));
    }

    #[test]
    fn the_local_toml_table_parses_with_its_defaults_and_honest_states() {
        // Off: no table, no enablement.
        assert!(log_export_config(&home_text("")).is_none());
        assert!(log_export_config(&home_text("[log_export]\nprovider = \"\"\n")).is_none());
        // On: provider present, journal default allowList, path defaults.
        let cfg = log_export_config(&home_text(
            "# the export (issue #194)\n[log_export]\nprovider = \"ops_agent\"\nhost_id = \"host-7\"\nscope = \"\"\n",
        ))
        .expect("the table parses");
        assert_eq!(cfg.host_id.as_deref(), Some("host-7"));
        assert_eq!(cfg.journal_units.len(), JOURNAL_UNITS_DEFAULT.len());
        assert_eq!(cfg.runner_log_path, "/var/log/spiral-runner.log");
        // A named allowlist and named paths ride as written.
        let explicit = log_export_config(&home_text(
            "[log_export]\nprovider = \"ops_agent\"\nscope = \"spiral-prod1-runner-logs\"\njournal_units = [\"spiral-runner.service\"]\nrunner_log_path = \"/var/log/runner.log\"\nboot_log_path = \"/var/log/provision.log\"\n",
        ))
        .expect("parses");
        assert_eq!(explicit.journal_units, vec!["spiral-runner.service"]);
        assert_eq!(
            explicit.resolve_scope().unwrap(),
            "spiral-prod1-runner-logs"
        );
        // A garbage line is a `None` (the export stays off), never a crash.
        assert!(log_export_config("[log_export\\nprovider = ").is_none());
    }

    #[test]
    fn the_configured_span_names_the_scope_and_the_retention_honestly() {
        let span = configured_span("spiral-host-7-runner-logs", "ops_agent", "abc123");
        let attrs = span
            .get("attrs")
            .and_then(|a| a.as_object())
            .expect("attrs object");
        assert_eq!(
            attrs.get(ATTR_LOG_SCOPE).and_then(|v| v.as_str()),
            Some("spiral-host-7-runner-logs")
        );
        assert_eq!(
            attrs.get("retention").and_then(|v| v.as_str()),
            Some("unverified")
        );
        assert_eq!(
            attrs.get("provider").and_then(|v| v.as_str()),
            Some("ops_agent")
        );
    }

    #[test]
    fn the_fingerprints_of_two_configs_agree_only_when_the_configs_match() {
        let a = config_fingerprint(&cfg());
        let mut b = cfg();
        b.journal_units.push("monitor.service".to_string());
        assert_ne!(a, config_fingerprint(&b));
        assert_eq!(a, config_fingerprint(&cfg()));
    }
}
