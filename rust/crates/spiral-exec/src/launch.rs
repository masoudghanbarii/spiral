//! spiral-exec::launch — live agent process supervision for launch
//! permission grants (issue #2200).
//!
//! Owns the process-level side of the grant layer: spawning with a
//! scrub-then-apply overlay, restarting on mode switch when the grant
//! style is env-only (the daemon's style), letting arg-style grants stay
//! live, and verifying kept/reattached processes by their actual child
//! environment (handshake token) rather than trusting annotations.
//!
//! Spawning is injected through a closure returning `Box<dyn AgentChild>`
//! so unit tests never spawn real processes; production uses
//! [`StdAgentChild`] wrapping a real `std::process::Child`.

use crate::agent::{kill_group, AgentError};
use spiral_core::factory::{Mode, PermissionMode};
use spiral_core::permission::{
    apply_arg_grant, apply_grant_env, build_grant, mode_switch_action, parse_launch_notes,
    verify_kept_process_grant, EnvGrant, GrantStyle, KeptProcessAttestation, LaunchAttestation,
    LaunchDirectives, LaunchError, ModeSwitchAction, RelayTag,
};

/// Handle to a spawned agent child process.
pub trait AgentChild: std::fmt::Debug {
    fn pid(&self) -> u32;
    fn terminate(&mut self);
}

/// Production adapter over a real `std::process::Child`.
#[derive(Debug)]
pub struct StdAgentChild(pub std::process::Child);

impl AgentChild for StdAgentChild {
    fn pid(&self) -> u32 {
        self.0.id()
    }

    fn terminate(&mut self) {
        let pid = self.0.id();
        #[cfg(unix)]
        kill_group(pid, true);
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One live agent process and the grant state it actually launched with.
#[derive(Debug)]
pub struct LiveAgent {
    pub child: Box<dyn AgentChild>,
    pub mode: PermissionMode,
    pub grant: Option<EnvGrant>,
    pub relay: RelayTag,
    pub child_env: Vec<(String, String)>,
    pub generation: u64,
    pub attestation: LaunchAttestation,
}

/// Result of a live-run mode switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeSwitchOutcome {
    /// Env-only grant: old process killed, a NEW process spawned.
    Restarted {
        old_pid: u32,
        new_pid: u32,
        generation: u64,
        mode: PermissionMode,
    },
    /// Arg-style grant (or unchanged mode): process stayed live on the
    /// same pid and generation.
    ContinuedLive {
        pid: u32,
        generation: u64,
        mode: PermissionMode,
    },
}

/// Spawn callback: `(mode, resolved_env, resolved_args) -> child`.
pub type SpawnFn<'a> = dyn FnMut(PermissionMode, &[(String, String)], &[String]) -> Result<Box<dyn AgentChild>, AgentError>
    + 'a;

/// A supervised live agent run holding at most one process at a time.
#[derive(Debug)]
pub struct LiveAgentSession {
    pub run: u64,
    pub factory_version: String,
    pub intake_mode: Mode,
    pub grant_style: GrantStyle,
    current: Option<LiveAgent>,
}

fn compute_args(style: GrantStyle, grant: Option<&EnvGrant>, base_args: &[String]) -> Vec<String> {
    let mut args = base_args.to_vec();
    if style == GrantStyle::Arg {
        apply_arg_grant(&mut args, grant);
    }
    args
}

fn verify_in_child_env(
    style: GrantStyle,
    mode: PermissionMode,
    grant: Option<&EnvGrant>,
    env: &[(String, String)],
    args: &[String],
    factory_version: &str,
) -> LaunchAttestation {
    match style {
        GrantStyle::Env => LaunchAttestation::for_env(mode, grant, env, factory_version, style),
        GrantStyle::Arg => LaunchAttestation::for_args(mode, grant, args, factory_version),
    }
}

fn build_launch(
    run: u64,
    factory_version: &str,
    intake_mode: Mode,
    mode_override: Option<PermissionMode>,
    directives: &LaunchDirectives,
    inherited_env: &[(String, String)],
    base_args: &[String],
    spawn_fn: &mut SpawnFn<'_>,
) -> Result<LiveAgent, AgentError> {
    let combined_override = match (mode_override, directives.mode_override) {
        (Some(a), Some(b)) => Some(a.narrower(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    let mode = spiral_core::factory::resolve_permission_mode_for(intake_mode, combined_override);
    let style = directives.style;
    let grant = build_grant(mode, factory_version, run, style);
    let env = apply_grant_env(inherited_env, grant.as_ref());
    let args = compute_args(style, grant.as_ref(), base_args);
    let child = spawn_fn(mode, &env, &args)?;
    let relay = RelayTag::for_run(grant.as_ref(), mode, factory_version);
    let attestation =
        verify_in_child_env(style, mode, grant.as_ref(), &env, &args, factory_version);
    Ok(LiveAgent {
        child,
        mode,
        grant,
        relay,
        child_env: env,
        generation: 1,
        attestation,
    })
}

impl LiveAgentSession {
    /// Launch a live agent from factory mode + issue override + raw launch
    /// notes. Unknown or malformed launch notes return
    /// `Err(LaunchError)` (wrapped as [`LaunchOutcomeError::Notes`])
    /// BEFORE `spawn_fn` is ever called: fail closed, no grant applied,
    /// no process spawned.
    pub fn start(
        run: u64,
        factory_version: &str,
        intake_mode: Mode,
        mode_override: Option<PermissionMode>,
        launch_notes: &[String],
        inherited_env: &[(String, String)],
        base_args: &[String],
        spawn_fn: &mut SpawnFn<'_>,
    ) -> Result<Self, LaunchStartError> {
        let directives = parse_launch_notes(launch_notes).map_err(LaunchStartError::Notes)?;
        let current = build_launch(
            run,
            factory_version,
            intake_mode,
            mode_override,
            &directives,
            inherited_env,
            base_args,
            spawn_fn,
        )
        .map_err(LaunchStartError::Spawn)?;
        let grant_style = directives.style;
        Ok(LiveAgentSession {
            run,
            factory_version: factory_version.to_string(),
            intake_mode,
            grant_style,
            current: Some(current),
        })
    }

    /// The currently supervised process, if any.
    pub fn current(&self) -> Option<&LiveAgent> {
        self.current.as_ref()
    }

    /// Switch permission mode on a live run. Env-only grants (the
    /// daemon's style) kill the old process and spawn a new one with the
    /// new overlay; arg-style grants update args state and keep running
    /// on the same pid.
    pub fn switch_mode(
        &mut self,
        new_mode: PermissionMode,
        inherited_env: &[(String, String)],
        base_args: &[String],
        spawn_fn: &mut SpawnFn<'_>,
    ) -> Result<ModeSwitchOutcome, AgentError> {
        let Some(cur) = self.current.as_mut() else {
            return Err(AgentError::Spawn("no live agent to switch mode on".into()));
        };
        // Re-gate full access through the factory capability mode.
        let target =
            spiral_core::factory::resolve_permission_mode_for(self.intake_mode, Some(new_mode));
        match mode_switch_action(self.grant_style, cur.mode, target) {
            ModeSwitchAction::Restart => {
                let old_pid = cur.child.pid();
                cur.child.terminate();
                let style = self.grant_style;
                let grant = build_grant(target, &self.factory_version, self.run, style);
                let env = apply_grant_env(inherited_env, grant.as_ref());
                let args = compute_args(style, grant.as_ref(), base_args);
                let child = spawn_fn(target, &env, &args)?;
                let new_pid = child.pid();
                let relay = RelayTag::for_run(grant.as_ref(), target, &self.factory_version);
                let mut attestation = verify_in_child_env(
                    style,
                    target,
                    grant.as_ref(),
                    &env,
                    &args,
                    &self.factory_version,
                );
                attestation.restarted = true;
                let generation = cur.generation.saturating_add(1);
                *cur = LiveAgent {
                    child,
                    mode: target,
                    grant,
                    relay,
                    child_env: env,
                    generation,
                    attestation,
                };
                Ok(ModeSwitchOutcome::Restarted {
                    old_pid,
                    new_pid,
                    generation,
                    mode: target,
                })
            }
            ModeSwitchAction::ContinueLive => {
                let pid = cur.child.pid();
                if self.grant_style == GrantStyle::Arg {
                    cur.mode = target;
                    cur.grant =
                        build_grant(target, &self.factory_version, self.run, self.grant_style);
                    cur.relay =
                        RelayTag::for_run(cur.grant.as_ref(), target, &self.factory_version);
                    let args = compute_args(self.grant_style, cur.grant.as_ref(), base_args);
                    cur.attestation = verify_in_child_env(
                        self.grant_style,
                        target,
                        cur.grant.as_ref(),
                        &cur.child_env,
                        &args,
                        &self.factory_version,
                    );
                }
                Ok(ModeSwitchOutcome::ContinuedLive {
                    pid,
                    generation: cur.generation,
                    mode: cur.mode,
                })
            }
        }
    }

    /// Annotate a kept or reattached process after verifying its ACTUAL
    /// environment's handshake token — never trusting `annotated` alone.
    pub fn verify_kept(
        annotated: Option<&RelayTag>,
        actual_child_env: &[(String, String)],
    ) -> KeptProcessAttestation {
        verify_kept_process_grant(annotated, actual_child_env)
    }
}

impl Drop for LiveAgentSession {
    fn drop(&mut self) {
        if let Some(cur) = self.current.as_mut() {
            cur.child.terminate();
        }
    }
}

/// Why starting a supervised live session failed.
#[derive(Debug)]
pub enum LaunchStartError {
    /// Unknown or malformed launch notes: aborted before any spawn.
    Notes(LaunchError),
    /// Process spawn failed.
    Spawn(AgentError),
}

impl std::fmt::Display for LaunchStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LaunchStartError::Notes(e) => write!(f, "{e}"),
            LaunchStartError::Spawn(e) => write!(f, "agent spawn failed: {e:?}"),
        }
    }
}

impl std::error::Error for LaunchStartError {}
