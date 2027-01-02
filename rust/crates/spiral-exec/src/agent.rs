//! spiral-exec::agent — the independent verifier's agent runs (issue #29,
//! ADR-0001 D6.3). The verifier judges with a fresh context: [`OpenCodeRunner`]
//! asks `opencode run` to answer one prompt in a new empty temporary
//! directory — no `--auto`, so the agent has no write access and no
//! repository; it reads only the material in the prompt. Like `gh`, every
//! run is bounded (the caller passes the seconds) and the child is killed
//! when the limit closes in; the binary path comes from
//! `$SPIRAL_HOME/local.toml` (`opencode_path`), with `opencode` on `PATH`
//! as the default.
//!
//! The runs sit behind [`AgentRunner`]; tests use [`FakeAgentRunner`], so
//! no test spawns a process or touches the network (ADR-0001 D2). This is
//! the crate's second spawn — still the bottom of the dependency stack
//! (ADR-0001 D12); `spiral-core` stays free of it.

use crate::github::wait_for;
use serde_json::Value;
use spiral_core::factory::PermissionMode;
use spiral_core::permission::{
    apply_grant_to_command, build_grant, command_env_snapshot, parse_launch_notes, EnvGrant,
    GrantStyle, LaunchAttestation,
};
use std::io::{Read, Seek};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The verifier's per-run limit: an agent run still going after this long
/// is killed (issue #29; the executor passes it to [`AgentRunner::complete`]).
pub const VERIFIER_TIMEOUT_SECS: u64 = 900;

/// Why one agent run did not produce an answer. Never a panic: every
/// failure mode is a typed error the executor records in `action_failed`'s
/// `attrs.error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentError {
    /// The agent binary could not start (not on PATH, not executable).
    Spawn(String),
    /// The run was still going when the timeout closed in and was killed.
    TimedOut {
        /// The enforced limit, in seconds.
        seconds: u64,
    },
    /// The agent exited non-zero; `stderr` carries its (trimmed) message.
    Failed { stderr: String },
    /// The agent produced no text answer to read.
    Output(String),
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentError::Spawn(detail) => write!(f, "could not start the agent: {detail}"),
            AgentError::TimedOut { seconds } => {
                write!(f, "agent run killed after the {seconds}s limit")
            }
            AgentError::Failed { stderr } => {
                let detail = if stderr.is_empty() {
                    "(no stderr)"
                } else {
                    stderr
                };
                write!(f, "agent exited non-zero: {detail}")
            }
            AgentError::Output(detail) => write!(f, "agent output was unusable: {detail}"),
        }
    }
}

impl std::error::Error for AgentError {}

/// One builder run's completed outcome (issue #41): `run_build` returns
/// this for every outcome the child reached — success, a non-zero exit,
/// a timeout kill (exit code 124) — and errs only on spawn failure.
/// The runner loop decides status from these fields.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AgentExit {
    /// The child's exit code; `124` when the timeout killed it (the
    /// daemon's rc for a timed-out run), `-1` when none was readable
    /// (which today is exactly the signal-death case: the POSIX status
    /// of a process killed by a signal carries no code).
    pub code: i64,
    /// Issue #145 — the signal that terminated the child, when it died
    /// to a signal (`WIFSIGNALED`): the forensic record of how the
    /// attempt ended. `None` on a normal exit or when unreadable.
    pub terminating_signal: Option<i32>,
    /// Issue #145 — who ended the attempt: `"runner"` when this
    /// runner's own timeout kill closed in, `"external"` when the child
    /// died to a signal nothing the runner sent can explain (an
    /// operator, an OOM-ish killer, a lost terminal session). `None`
    /// on a normal exit.
    pub terminator: Option<String>,
    /// The stream's session id, when the run named one (`ses…`).
    pub session: Option<String>,
    /// The full path of the run transcript the child's output went to.
    pub log: String,
    /// The attempt's wall-clock seconds (spawn → reap).
    pub duration_s: f64,
}

/// The per-run material `run_build` needs that its fixed signature does
/// not carry (issue #41): the run's identity for the agent's
/// environment and the transcript. The runner loop sets it before each
/// job through [`AgentRunner::set_builder_context`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BuilderContext {
    /// The runner's run serial (1-based; the loop owns the counter).
    pub run: u64,
    /// The repo full name (`owner/repo`) the run works on.
    pub repo: String,
    /// The issue number.
    pub issue: u64,
    /// The event type that queued the run.
    pub event: String,
    /// The subscribed action.
    pub action: String,
    /// The transcript's file name (the loop computed it with the same
    /// clock the spans use).
    pub log: String,
    /// The reporter marker the agent's `spiral report` comments end
    /// with.
    pub marker: String,
    /// The external issue URL the job was queued from (issue #121) —
    /// the originating GitHub issue, strictly apart from the run's own
    /// identifiers (`run`, `issue` and `log`). `None` when the queued
    /// payload carried none: the env var then stays unset, never a
    /// placeholder.
    pub issue_url: Option<String>,
    /// The issue's label names, as the queued event carried them
    /// (issue #121). Empty when the payload listed none.
    pub labels: Vec<String>,
    /// The context envelope's file (issue #136): the serialised
    /// [`spiral_core::context::ContextEnvelope`] the runner assembled
    /// for this attempt, written under the spiral home's `runs/`; the
    /// child reads it through `SPIRAL_AGENT_CONTEXT_FILE`. `None`
    /// keeps the env var unset — an envelope that could not be written
    /// is never a placeholder path.
    pub context_file: Option<String>,
    /// The resolved launch permission mode (issue #2200). Defaults to
    /// `ask` — unescalated — when not set by the runner loop.
    pub permission_mode: PermissionMode,
    /// The factory version the grant is tagged with (issue #2200).
    pub factory_version: String,
    /// The pre-built full-access grant for this attempt (issue #2200),
    /// `None` for restricted modes. Re-verified against `permission_mode`
    /// before applying — never applied blindly.
    pub launch_grant: Option<EnvGrant>,
    /// Grant delivery style (issue #2200): the daemon uses `Env`.
    pub grant_style: GrantStyle,
    /// Raw launch notes from the run spec (issue #2200): validated
    /// fail-closed before any spawn; unknown notes abort the launch.
    pub launch_notes: Vec<String>,
}

/// Validate a [`BuilderContext`]'s launch notes and resolve its effective
/// mode and grant (issue #2200). Fail closed on unknown launch notes or
/// mismatched grants: returns `Err` and the caller must not spawn.
pub(crate) fn context_launch_plan(
    context: &BuilderContext,
) -> Result<(PermissionMode, Option<EnvGrant>, GrantStyle), String> {
    let directives = parse_launch_notes(&context.launch_notes).map_err(|e| e.to_string())?;
    let mode = match directives.mode_override {
        Some(note_mode) => context.permission_mode.narrower(note_mode),
        None => context.permission_mode,
    };
    let style = context.grant_style;
    let grant = if mode.authorizes_full_access() {
        match context.launch_grant.clone() {
            Some(g) if g.mode.authorizes_full_access() => Some(g),
            _ => build_grant(mode, &context.factory_version, context.run, style),
        }
    } else {
        None
    };
    Ok((mode, grant, style))
}

/// One agent model behind a trait (issue #29): the prompt in, the
/// assistant's answer text out. `timeout_s` is the enforced limit; the
/// runner kills the run when it closes in.
///
/// Issue #41 adds the builder half: [`AgentRunner::run_build`] runs one
/// model on one prompt inside a repo checkout and isolated worktree,
/// reporting the exit rather than demanding success — the runner loop
/// walks the model chain over these results.
pub trait AgentRunner {
    /// Run one model on one prompt and return the assistant's text.
    fn complete(&self, prompt: &str, model: &str, timeout_s: u64) -> Result<String, AgentError>;

    /// Run one model on the builder's prompt in `repo_dir`, on the
    /// isolated worktree `worktree`, with the agent's own environment;
    /// the outcome is [`AgentExit`] whatever the code. Only a spawn
    /// failure errs.
    fn run_build(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
        model: &str,
        prompt: &str,
        timeout_s: u64,
    ) -> Result<AgentExit, AgentError>;

    /// The builder run's context — the run's identity and transcript —
    /// read by [`AgentRunner::run_build`]. A no-op default: callers that
    /// never `run_build` never set it.
    fn set_builder_context(&self, _context: BuilderContext) {}

    /// The verified launch-permission attestation of the most recent
    /// builder spawn (issue #2200), computed from the environment/args
    /// the spawned child actually received — never an unverified intent.
    /// `None` before any successful spawn.
    fn last_launch_attestation(&self) -> Option<LaunchAttestation> {
        None
    }

    /// The empty-run gate's commit count (issue #177): how many
    /// commits the run's worktree holds beyond the checkout's base.
    /// The real builder branches the run's worktrees as
    /// `opencode/<worktree>` (collision variants `<worktree>-<slug>`);
    /// the count sums every branch of the run's worktrees, so a
    /// multi-attempt chain's later attempts count too. `None` when the
    /// count cannot be read — no worktree, no branches, git missing —
    /// and the gate fails open: a run is never failed for a worktree
    /// its reader could not see. The default: never readable.
    fn worktree_commit_count(&self, repo_dir: &std::path::Path, worktree: &str) -> Option<u64> {
        let _ = (repo_dir, worktree);
        None
    }
}

/// Where the agent's binary path lives: `local.toml` under the spiral
/// home (`$SPIRAL_HOME`, default `~/.spiral`), key `opencode_path`
/// (issue #29). A missing home, file or key is not an error — the
/// default `opencode` on `PATH` takes over.
const LOCAL_TOML: &str = "local.toml";
const DEFAULT_BINARY: &str = "opencode";

/// The `opencode` CLI implementation of [`AgentRunner`] (issue #29).
#[derive(Debug)]
pub struct OpenCodeRunner {
    /// The binary to run: a full path or a `PATH` name.
    binary: String,
    /// The spiral home the builder's environment and transcripts live
    /// under (`from_home`'s; `None` falls back to [`spiral_home`]).
    home: Option<std::path::PathBuf>,
    /// The current builder context, set per job (issue #41): shared by
    /// clones through the mutex, replaced before every job.
    context: std::sync::Mutex<Option<BuilderContext>>,
    /// Last spawned builder's verified grant attestation (issue #2200).
    last_attestation: std::sync::Mutex<Option<LaunchAttestation>>,
}

impl Default for OpenCodeRunner {
    fn default() -> Self {
        OpenCodeRunner {
            binary: DEFAULT_BINARY.into(),
            home: None,
            context: std::sync::Mutex::new(None),
            last_attestation: std::sync::Mutex::new(None),
        }
    }
}

impl OpenCodeRunner {
    /// A runner for the binary of `$SPIRAL_HOME`/`local.toml` under
    /// `home`, defaulting to `opencode` when the file or its
    /// `opencode_path` key is missing. `home` is also where builder
    /// transcripts land (`<home>/runs`).
    pub fn from_home(home: &std::path::Path) -> Self {
        match opencode_path_from_local_toml(&home.join(LOCAL_TOML)) {
            Some(path) if !path.is_empty() => OpenCodeRunner {
                binary: path,
                home: Some(home.to_path_buf()),
                context: std::sync::Mutex::new(None),
                last_attestation: std::sync::Mutex::new(None),
            },
            _ => Self {
                home: Some(home.to_path_buf()),
                ..Self::default()
            },
        }
    }

    /// A runner for an explicit binary — tests use the fake, the CLI
    /// tests an alternate path with this.
    pub fn with_binary(binary: impl Into<String>) -> Self {
        OpenCodeRunner {
            binary: binary.into(),
            home: None,
            context: std::sync::Mutex::new(None),
            last_attestation: std::sync::Mutex::new(None),
        }
    }

    /// Parse the `--format json` stream (one JSON object per line) and
    /// return the assistant's text: the text of every `text` part, in
    /// stream order. Objects without a text part are skipped — the
    /// stream also carries lifecycle events (and, as a quirk, the
    /// auto-compaction's own notes as ordinary text parts).
    fn assistant_text(stream: &str) -> String {
        let mut text = String::new();
        for line in stream.lines() {
            let Ok(value) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            // A text part sits either on the event itself or in the
            // event's `part` field; both shapes answer here.
            let part = match value.get("part") {
                Some(inner) if inner.is_object() => inner.clone(),
                _ => value.clone(),
            };
            if part.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(piece) = part.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(piece);
                }
            }
        }
        text
    }
}

impl AgentRunner for OpenCodeRunner {
    fn complete(&self, prompt: &str, model: &str, timeout_s: u64) -> Result<String, AgentError> {
        // A new empty temporary directory: the agent has no repository
        // and nothing to write over (issue #29).
        let dir = std::env::temp_dir().join(format!(
            "spiral-opencode-{}-{}",
            std::process::id(),
            temp_serial()
        ));
        std::fs::create_dir_all(&dir)
            .map_err(|e| AgentError::Spawn(format!("temporary directory: {e}")))?;

        // `run` without `--auto`: the prompt is the answer's whole input,
        // and nothing the agent does can touch the factory's repo.
        let mut cmd = Command::new(&self.binary);
        cmd.args(["run", "--archived", "--format", "json", "-m", model, prompt])
            .current_dir(&dir)
            .env_remove("SPIRAL_HOME")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Issue #102: OAuth tokens never appear in the agent's
        // environment — the parent's credential-shaped variables are
        // stripped before the spawn, on both run kinds.
        crate::credproxy::strip_credential_env(&mut cmd);
        let spawn = cmd.spawn().map_err(|e| AgentError::Spawn(e.to_string()));
        let result = spawn.and_then(|child| run_child(child, timeout_s));
        // The scratch directory goes away either way; a left-over on a
        // kill is not worth failing over.
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    fn set_builder_context(&self, context: BuilderContext) {
        if let Ok(mut slot) = self.context.lock() {
            *slot = Some(context);
        }
        if let Ok(mut att) = self.last_attestation.lock() {
            *att = None;
        }
    }

    fn last_launch_attestation(&self) -> Option<LaunchAttestation> {
        self.last_attestation
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
    }

    fn run_build(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
        model: &str,
        prompt: &str,
        timeout_s: u64,
    ) -> Result<AgentExit, AgentError> {
        if let Ok(mut att) = self.last_attestation.lock() {
            *att = None;
        }
        let context = self.builder_context()?;
        // Fail closed on unknown launch notes (issue #2200) BEFORE any
        // log file or child process is created.
        let (perm_mode, grant, grant_style) = context_launch_plan(&context)
            .map_err(|e| AgentError::Spawn(format!("launch aborted: {e}")))?;
        // The transcript everything the child says lands in: the run log
        // under `<home>/runs`, the name the loop computed for its spans.
        let home = self
            .home
            .clone()
            .unwrap_or_else(spiral_store::trace::spiral_home);
        let runs_dir = home.join("runs");
        std::fs::create_dir_all(&runs_dir).map_err(|e| AgentError::Spawn(e.to_string()))?;
        let log_path = runs_dir.join(&context.log);
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| AgentError::Spawn(e.to_string()))?;
        use std::io::Write;
        writeln!(
            log,
            "# run {} repo {} issue #{} event {} action {} model {}",
            context.run, context.repo, context.issue, context.event, context.action, model
        )
        .map_err(|e| AgentError::Spawn(e.to_string()))?;

        // The daemon's builder command, `--auto` and an isolated
        // worktree; the prompt is the last argument. An empty chain
        // entry runs the builder's default model (no `-m`).
        let mut cmd = Command::new(&self.binary);
        cmd.args(["run", "--auto", "--archived", "--format", "json"])
            .arg("--worktree")
            .arg(worktree)
            .arg("--title")
            .arg(format!("agent {} #{}", context.repo, context.issue));
        if !model.is_empty() {
            cmd.arg("-m").arg(model);
        }
        builder_env(&mut cmd, model, &self.binary, &context, &home);
        // Issue #102: the builder's child never inherits the parent's
        // credential-shaped variables (OAuth tokens, key vars, master
        // keys) — the runner sanitizes before spawning.
        crate::credproxy::strip_credential_env(&mut cmd);
        // Launch-permission grant layer (issue #2200): scrub every
        // permission-bearing env key (case-insensitively, ambient and
        // explicit) first, then apply the intended grant LAST so scrubbing
        // cannot delete it. Restricted modes get scrub-only, so an ambient
        // SPIRAL_PERMISSION_MODE / FULL_ACCESS cannot leak in. The prompt
        // is appended last, after any arg-style grant flags.
        let mut applied_args: Vec<String> = Vec::new();
        if grant_style == GrantStyle::Arg {
            apply_grant_to_command(&mut cmd, None);
            if let Some(g) = grant.as_ref().filter(|g| g.mode.authorizes_full_access()) {
                cmd.arg("--permission-mode")
                    .arg(g.mode.as_str())
                    .arg("--grant-id")
                    .arg(&g.grant_id);
            }
        } else {
            apply_grant_to_command(&mut cmd, grant.as_ref());
        }
        cmd.arg(prompt)
            .current_dir(repo_dir)
            .stdin(Stdio::null())
            .stdout(
                log.try_clone()
                    .map_err(|e| AgentError::Spawn(e.to_string()))?,
            )
            .stderr(
                log.try_clone()
                    .map_err(|e| AgentError::Spawn(e.to_string()))?,
            );
        applied_args.extend(
            cmd.get_args()
                .filter_map(|a| a.to_str().map(str::to_string)),
        );

        // Own process group: the timeout kills the agent's whole tree,
        // not just the leader (the daemon's spawn, issue #41).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }

        let started = std::time::Instant::now();
        let spawn = cmd.spawn().map_err(|e| AgentError::Spawn(e.to_string()));
        let outcome = match spawn {
            Err(e) => Err(AgentError::Spawn(e.to_string())),
            Ok(mut child) => {
                // Compute the attestation from the environment/args the
                // spawned child ACTUALLY received — a grant scrubbed away
                // or never spawned is never reported as live (issue #2200).
                let child_env = command_env_snapshot(&cmd);
                let attestation = match grant_style {
                    GrantStyle::Env => LaunchAttestation::for_env(
                        perm_mode,
                        grant.as_ref(),
                        &child_env,
                        &context.factory_version,
                        grant_style,
                    ),
                    GrantStyle::Arg => LaunchAttestation::for_args(
                        perm_mode,
                        grant.as_ref(),
                        &applied_args,
                        &context.factory_version,
                    ),
                };
                if let Ok(mut slot) = self.last_attestation.lock() {
                    *slot = Some(attestation);
                }
                let pid = child.id();
                let finished = wait_for(
                    Duration::from_secs(timeout_s),
                    &mut || child.try_wait().map(|status| status.is_some()),
                    &mut |step| std::thread::sleep(step),
                )
                .map_err(|e| AgentError::Spawn(e.to_string()))?;
                if !finished {
                    // TERM the group, one grace pause, then KILL; the
                    // run reports 124, the daemon's timed-out rc.
                    // (Issue #145: this kill is recorded as the runner
                    // terminating the attempt — the terminator field
                    // below carries it.)
                    kill_group(pid, true);
                    std::thread::sleep(Duration::from_secs(3));
                    kill_group(pid, false);
                }
                let status = child.wait().map_err(|e| AgentError::Spawn(e.to_string()))?;
                // Issue #145: a child that died TO A SIGNAL carries its
                // terminating signal in the POSIX status (`WIFSIGNALED`) —
                // the forensic record of how the attempt ended when the
                // runner did not end it (or did). The exit code of such a
                // status is unreadable and stays `-1`, exactly as before.
                #[cfg(unix)]
                let terminating_signal = std::os::unix::process::ExitStatusExt::signal(&status);
                #[cfg(not(unix))]
                let terminating_signal: Option<i32> = None;
                let terminator: Option<String> = if !finished {
                    Some("runner".into())
                } else if terminating_signal.is_some() {
                    // The runner never sent this one: an operator, an
                    // OOM-ish killer, a lost terminal session — the
                    // audit trail's "who ended it" answer where the
                    // sender is recoverable, and the signal number is
                    // the only provenance the OS exposes here.
                    Some("external".into())
                } else {
                    None
                };
                let code: i64 = if !finished {
                    124
                } else {
                    i64::from(status.code().unwrap_or(-1))
                };
                Ok((
                    code,
                    terminating_signal,
                    terminator,
                    started.elapsed().as_secs_f64(),
                    session_from_log(&log_path),
                ))
            }
        };
        match outcome {
            Ok((code, terminating_signal, terminator, duration_s, session)) => Ok(AgentExit {
                code,
                terminating_signal,
                terminator,
                session,
                log: log_path.to_string_lossy().into_owned(),
                duration_s,
            }),
            Err(e) => Err(e),
        }
    }

    fn worktree_commit_count(&self, repo_dir: &std::path::Path, worktree: &str) -> Option<u64> {
        // The base: what the checkout sits on now — the run's worktrees
        // forked from it. A checkout without commits (an unborn branch
        // or an absent repository) is not readable: the gate fails
        // open rather than fail a run it could not measure.
        let base = Command::new("git")
            .args(["-C", &repo_dir.to_string_lossy(), "rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())?;
        let branches = self.worktree_branches(repo_dir, worktree);
        if branches.is_empty() {
            // No worktree branch at all: the builder produced nothing.
            return Some(0);
        }
        let mut total: u64 = 0;
        for branch in branches {
            let output = Command::new("git")
                .args([
                    "-C",
                    &repo_dir.to_string_lossy(),
                    "rev-list",
                    "--count",
                    &branch,
                    "--not",
                    &base,
                ])
                .output()
                .ok()
                .filter(|output| output.status.success())?;
            let count = String::from_utf8_lossy(&output.stdout).trim().to_string();
            total += count.parse::<u64>().ok()?;
        }
        Some(total)
    }
}

impl OpenCodeRunner {
    /// The builder context the loop set; an unset one is a spawn error —
    /// a builder run without its run identity could not report or log.
    fn builder_context(&self) -> Result<BuilderContext, AgentError> {
        self.context
            .lock()
            .map_err(|poisoned| AgentError::Spawn(format!("builder context mutex: {poisoned}")))?
            .clone()
            .ok_or_else(|| {
                AgentError::Spawn("no builder run context was set (set_builder_context)".into())
            })
    }

    /// The branches the run's worktrees carry (issue #177): every
    /// `opencode/<worktree>` branch, plus the collision variants the
    /// builder spins up when an attempt finds the name taken
    /// (`opencode/<worktree>-<slug>`). An empty list is a run whose
    /// builder never created a worktree — an answer with no work at
    /// all.
    fn worktree_branches(&self, repo_dir: &std::path::Path, worktree: &str) -> Vec<String> {
        let literal = format!("refs/heads/opencode/{worktree}");
        let variants = format!("refs/heads/opencode/{worktree}-*");
        let output = match Command::new("git")
            .args([
                "-C",
                &repo_dir.to_string_lossy(),
                "for-each-ref",
                "--format=%(refname)",
                &literal,
                &variants,
            ])
            .output()
        {
            Ok(output) if output.status.success() => output.stdout,
            _ => return Vec::new(),
        };
        String::from_utf8_lossy(&output)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    }
}

/// The child's environment (issue #41): the run's identity the agent's
/// `spiral report` needs (`SPIRAL_RUN_ID`, `SPIRAL_MODEL`,
/// `SPIRAL_REPO`), the home (`SPIRAL_HOME`) and the marker
/// (`SPIRAL_MARKER`); the origin's external issue URL and labels ride
/// as `SPIRAL_ISSUE_URL` and `SPIRAL_ISSUE_LABELS` when the queued
/// event carried them (issue #121) — unset otherwise, never a
/// placeholder. `PATH` gains the binary's directory first, so a
/// `local.toml` `opencode_path` can bring its own tools.
fn builder_env(
    cmd: &mut Command,
    model: &str,
    binary: &str,
    context: &BuilderContext,
    home: &std::path::Path,
) {
    cmd.env("SPIRAL_RUN_ID", context.run.to_string())
        .env("SPIRAL_MODEL", model)
        .env("SPIRAL_REPO", &context.repo)
        .env("SPIRAL_HOME", home)
        .env("SPIRAL_MARKER", &context.marker);
    if let Some(url) = context
        .issue_url
        .as_deref()
        .filter(|url| !url.trim().is_empty())
    {
        cmd.env("SPIRAL_ISSUE_URL", url);
    }
    if !context.labels.is_empty() {
        cmd.env("SPIRAL_ISSUE_LABELS", context.labels.join(","));
    }
    // The context envelope's file (issue #136): the structured payload
    // the run assembled for this attempt rides as a path, never as
    // free text in the prompt. None, never a placeholder.
    if let Some(path) = context
        .context_file
        .as_deref()
        .filter(|path| !path.trim().is_empty())
    {
        cmd.env("SPIRAL_AGENT_CONTEXT_FILE", path);
    }
    if let Some(dir) = std::path::Path::new(binary).parent() {
        if !dir.as_os_str().is_empty() && binary.contains(std::path::MAIN_SEPARATOR) {
            if let Some(path) = std::env::var_os("PATH") {
                let mut prefixed = std::ffi::OsString::from(dir);
                prefixed.push(":");
                prefixed.push(path);
                cmd.env("PATH", prefixed);
            }
        }
    }
}

/// Kill the child's process group: `kill -TERM -<pid>` (or `-KILL`),
/// the group the child leads when it spawned with
/// [`std::os::unix::process::CommandExt::process_group`]` `(0). Outside
/// unix: kill the child itself.
pub(crate) fn kill_group(pid: u32, term: bool) {
    #[cfg(unix)]
    {
        let signal = if term { "-TERM" } else { "-KILL" };
        let kill = Command::new("kill")
            .arg(signal)
            .arg(format!("-{pid}"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if kill.map(|s| !s.success()).unwrap_or(true) {
            // The group kill failed whatever the reason: still kill the
            // leader, so the wait cannot hang on a live child.
            let _ = std::process::Command::new("kill")
                .arg(if term { "-TERM" } else { "-KILL" })
                .arg(pid.to_string())
                .status();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, term);
    }
}

/// The session id out of the run transcript: its last 20000 bytes, the
/// lines walked newest-first, the first JSON object whose
/// `sessionID`/`session_id`/`id` value starts with `ses` wins.
fn session_from_log(log_path: &std::path::Path) -> Option<String> {
    let mut file = std::fs::File::open(log_path).ok()?;
    let len = file.metadata().ok()?.len();
    let tail = len.min(20_000);
    let _ = file.seek(std::io::SeekFrom::End(-(tail as i64)));
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines().rev() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(object) = value.as_object() else {
            continue;
        };
        for key in ["sessionID", "session_id", "id"] {
            if let Some(id) = object.get(key).and_then(Value::as_str) {
                if id.starts_with("ses") {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

/// Wait for the child, kill it at `timeout_s`, and read the answer.
fn run_child(mut child: std::process::Child, timeout_s: u64) -> Result<String, AgentError> {
    let mut stdout_pipe = child.stdout.take().expect("stdout is piped");
    let stderr_pipe = child.stderr.take().expect("stderr is piped");
    // The stream is read to the end from its own thread: an answer longer
    // than the pipe would otherwise block the wait loop.
    let stdout_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buffer);
        buffer
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut pipe = stderr_pipe;
        let mut buffer = Vec::new();
        let _ = pipe.read_to_end(&mut buffer);
        buffer
    });
    let timeout = Duration::from_secs(timeout_s);
    let finished = wait_for(
        timeout,
        &mut || child.try_wait().map(|status| status.is_some()),
        // The shipped path sleeps for real; the fake never gets here in
        // tests (no test spawns a process).
        &mut |step| std::thread::sleep(step),
    )
    .map_err(|e| AgentError::Spawn(e.to_string()))?;
    if !finished {
        let _ = child.kill();
        let _ = child.wait();
        let _ = stdout_reader.join();
        let _ = stderr_reader.join();
        return Err(AgentError::TimedOut { seconds: timeout_s });
    }
    let stdout = String::from_utf8_lossy(&stdout_reader.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_reader.join().unwrap_or_default()).into_owned();
    let status = child.wait().map_err(|e| AgentError::Spawn(e.to_string()))?;
    if !status.success() {
        return Err(AgentError::Failed {
            stderr: stderr.trim().to_string(),
        });
    }
    let text = OpenCodeRunner::assistant_text(&stdout);
    if text.is_empty() {
        return Err(AgentError::Output("no text answer in the output".into()));
    }
    Ok(text)
}

/// A per-process counter for unique temporary directory names.
fn temp_serial() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

/// Read `opencode_path` from a `local.toml`. `None` when the file does
/// not parse — a broken local.toml falls back to the default binary the
/// same as a missing one.
fn opencode_path_from_local_toml(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    // A local.toml is a TOML *document* (a table with keys), not a single
    // standalone value: `text.parse::<toml::Value>()` treats the input as a
    // bare value and fails on the first key (`unexpected content`),
    // silently disabling the custom opencode_path ever since the toml 0.9
    // bump (`toml::from_str::<toml::Value>` parses the document — issue
    // #145's test found it).
    let value: toml::Value = toml::from_str(&text).ok()?;
    value
        .get("opencode_path")
        .and_then(|entry| entry.as_str())
        .map(str::to_string)
}

/// A completed builder call, recorded by [`FakeAgentRunner`] (issue
/// #41): the context the loop set, the prompt the loop rendered, and
/// the arguments of the call — a test's evidence of what would have
/// spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderCall {
    /// The builder context the loop set for this job.
    pub context: BuilderContext,
    /// The model the chain picked (raw chain entry; `""` is default).
    pub model: String,
    /// The rendered builder prompt.
    pub prompt: String,
    /// The checkout the run would have worked in.
    pub repo_dir: String,
    /// The isolated worktree name.
    pub worktree: String,
    /// The enforced limit, in seconds.
    pub timeout_s: u64,
}

/// The in-memory [`AgentRunner`] (ADR-0001 D2): the tests' fake. Answers
/// are configured per model, with a fallthrough answer for models never
/// configured; errors likewise. Every call is counted, so a test can
/// assert which model was invoked how often.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FakeAgentRunner {
    answers: std::collections::BTreeMap<String, String>,
    errors: std::collections::BTreeMap<String, AgentError>,
    fallthrough: Option<String>,
    calls: std::cell::Cell<u64>,
    /// Per-model builder exit codes (issue #41): the codes `run_build`
    /// answers with; unconfigured models exit 0.
    build_exits: std::collections::BTreeMap<String, i64>,
    /// Per-model builder spawn failures, checked before the exits.
    build_errors: std::collections::BTreeMap<String, AgentError>,
    /// Every builder call, in call order.
    builder_calls: std::cell::RefCell<Vec<BuilderCall>>,
    /// How many builder calls were made in total.
    build_calls: std::cell::Cell<u64>,
    /// The context the loop set, consumed by the next `run_build` (issue
    /// #41): `set_builder_context` before the call, the call records it.
    pending_context: std::cell::RefCell<Option<BuilderContext>>,
    /// The count `worktree_commit_count` answers with (issue #177);
    /// `None` is the unreadable worktree the gate fails open on.
    worktree_commits: Option<u64>,
    /// Last simulated builder spawn's grant attestation (issue #2200).
    last_attestation: std::cell::RefCell<Option<LaunchAttestation>>,
}

impl FakeAgentRunner {
    /// An empty fake that answers nothing but the defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Configure the answer of one model.
    pub fn with_answer(mut self, model: &str, text: &str) -> Self {
        self.answers.insert(model.into(), text.into());
        self
    }

    /// Configure a failure of one model.
    pub fn with_error(mut self, model: &str, error: AgentError) -> Self {
        self.errors.insert(model.into(), error);
        self
    }

    /// The answer of every model never configured.
    pub fn with_fallthrough(mut self, text: &str) -> Self {
        self.fallthrough = Some(text.into());
        self
    }

    /// How many calls were made in total.
    pub fn calls(&self) -> u64 {
        self.calls.get()
    }

    /// Configure the builder exit code of one model (issue #41): `124`
    /// simulates the timeout kill, `0` the success.
    pub fn with_build_exit(mut self, model: &str, code: i64) -> Self {
        self.build_exits.insert(model.into(), code);
        self
    }

    /// Configure a spawn failure of one model in `run_build`.
    pub fn with_build_error(mut self, model: &str, error: AgentError) -> Self {
        self.build_errors.insert(model.into(), error);
        self
    }

    /// How many builder calls were made in total (issue #41).
    pub fn build_calls(&self) -> u64 {
        self.build_calls.get()
    }

    /// Every builder call recorded so far, in call order (issue #41).
    pub fn builder_calls(&self) -> Vec<BuilderCall> {
        self.builder_calls.borrow().clone()
    }

    /// Configure what `worktree_commit_count` answers (issue #177): the
    /// configures count every query reads. The default (unset) is
    /// `None` — the unreadable worktree the gate fails open on.
    pub fn with_worktree_commits(mut self, count: u64) -> Self {
        self.worktree_commits = Some(count);
        self
    }
}

impl AgentRunner for FakeAgentRunner {
    fn complete(&self, _prompt: &str, model: &str, _timeout_s: u64) -> Result<String, AgentError> {
        self.calls.set(self.calls.get() + 1);
        if let Some(error) = self.errors.get(model) {
            return Err(error.clone());
        }
        if let Some(text) = self.answers.get(model) {
            return Ok(text.clone());
        }
        match &self.fallthrough {
            Some(text) => Ok(text.clone()),
            None => Ok(String::new()),
        }
    }

    fn set_builder_context(&self, context: BuilderContext) {
        *self.pending_context.borrow_mut() = Some(context);
        *self.last_attestation.borrow_mut() = None;
    }

    fn last_launch_attestation(&self) -> Option<LaunchAttestation> {
        self.last_attestation.borrow().clone()
    }

    fn run_build(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
        model: &str,
        prompt: &str,
        timeout_s: u64,
    ) -> Result<AgentExit, AgentError> {
        *self.last_attestation.borrow_mut() = None;
        self.build_calls.set(self.build_calls.get() + 1);
        let context = self.pending_context.borrow_mut().take().unwrap_or_default();
        let (perm_mode, grant, grant_style) = context_launch_plan(&context)
            .map_err(|e| AgentError::Spawn(format!("launch aborted: {e}")))?;
        self.builder_calls.borrow_mut().push(BuilderCall {
            context: context.clone(),
            model: model.into(),
            prompt: prompt.into(),
            repo_dir: repo_dir.to_string_lossy().into_owned(),
            worktree: worktree.into(),
            timeout_s,
        });
        if let Some(error) = self.build_errors.get(model) {
            return Err(error.clone());
        }
        let mut sim_args: Vec<String> = vec!["run".to_string()];
        if grant_style == GrantStyle::Arg {
            spiral_core::permission::apply_arg_grant(&mut sim_args, grant.as_ref());
        }
        let sim_env = spiral_core::permission::apply_grant_env(&[], grant.as_ref());
        let attestation = match grant_style {
            GrantStyle::Env => LaunchAttestation::for_env(
                perm_mode,
                grant.as_ref(),
                &sim_env,
                &context.factory_version,
                grant_style,
            ),
            GrantStyle::Arg => LaunchAttestation::for_args(
                perm_mode,
                grant.as_ref(),
                &sim_args,
                &context.factory_version,
            ),
        };
        *self.last_attestation.borrow_mut() = Some(attestation);
        let code = self.build_exits.get(model).copied().unwrap_or(0);
        Ok(AgentExit {
            code,
            session: (code == 0).then(|| format!("ses_fake-{model}")),
            log: "fake-run.log".into(),
            duration_s: 0.0,
            ..Default::default()
        })
    }

    fn worktree_commit_count(&self, _repo_dir: &std::path::Path, _worktree: &str) -> Option<u64> {
        self.worktree_commits
    }
}

// ----------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::runner::DEFAULT_MARKER;

    /// The context the env assertions share.
    fn context(url: Option<String>, labels: &[&str]) -> BuilderContext {
        BuilderContext {
            run: 42,
            repo: "octo/spiral".into(),
            issue: 17,
            event: "issues".into(),
            action: "opened".into(),
            log: "log-name".into(),
            marker: DEFAULT_MARKER.into(),
            issue_url: url,
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            context_file: None,
            ..Default::default()
        }
    }

    /// `SPIRAL_ISSUE_URL` and `SPIRAL_ISSUE_LABELS` ride the child's
    /// environment when the queued event carried them (issue #121).
    #[test]
    fn env_carries_the_url_and_the_labels_when_known() {
        let context = context(
            Some("https://github.com/octo/spiral/issues/17".into()),
            &["P2-normal", "enhancement"],
        );
        let mut cmd = Command::new("opencode");
        builder_env(
            &mut cmd,
            "m",
            "opencode",
            &context,
            std::path::Path::new("/home"),
        );
        let envs: std::collections::BTreeMap<String, String> = cmd
            .get_envs()
            .filter_map(|(key, value)| {
                value.map(|v| {
                    (
                        key.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect();
        assert_eq!(
            envs.get("SPIRAL_ISSUE_URL").map(String::as_str),
            Some("https://github.com/octo/spiral/issues/17")
        );
        assert_eq!(
            envs.get("SPIRAL_ISSUE_LABELS").map(String::as_str),
            Some("P2-normal,enhancement")
        );
        // The run's own env still rides.
        assert_eq!(envs.get("SPIRAL_RUN_ID").map(String::as_str), Some("42"));
    }

    /// No URL in the queued payload, no env var: absent, not an empty
    /// string and not a placeholder (issue #121).
    #[test]
    fn env_leaves_the_url_unset_when_the_payload_had_none() {
        let context = context(None, &[]);
        let mut cmd = Command::new("opencode");
        builder_env(
            &mut cmd,
            "m",
            "opencode",
            &context,
            std::path::Path::new("/home"),
        );
        for (key, _) in cmd.get_envs() {
            let key = key.to_string_lossy();
            assert!(!key.starts_with("SPIRAL_ISSUE_"), "{key} was set");
        }
    }

    /// An unusable URL (an empty string) is as good as none: never
    /// handed through as a placeholder (issue #121).
    #[test]
    fn env_refuses_a_placeholder_url() {
        let context = context(Some("   ".into()), &[]);
        let mut cmd = Command::new("opencode");
        builder_env(
            &mut cmd,
            "m",
            "opencode",
            &context,
            std::path::Path::new("/home"),
        );
        assert!(cmd
            .get_envs()
            .all(|(key, _)| key.to_string_lossy() != "SPIRAL_ISSUE_URL"));
    }

    // ------------------------------------------------ the empty-run
    // -------------------------------------------- gate's git read (#177)

    /// A throwaway git repo under the test's temp dir, its identity
    /// set and one base commit on `master` — the checkout the runner
    /// sits on and the run's worktrees fork from.
    fn git_repo(label: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("spiral-agent-git-{}-{label}", std::process::id(),));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the temp repo dir");
        let run = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .expect("git runs");
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["init", "-q", "-b", "master"]);
        run(&["config", "user.email", "test@spiral.local"]);
        run(&["config", "user.name", "spiral test"]);
        std::fs::write(dir.join("base.txt"), "base").expect("the base file");
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "base"]);
        dir
    }

    /// The worktree the builder's `--worktree <name>` creates: branch
    /// `opencode/<name>` at the checkout's HEAD, per the builder's
    /// worktree layout.
    fn add_worktree(repo: &std::path::Path, name: &str) {
        let output = Command::new("git")
            .args([
                "worktree",
                "add",
                "--no-checkout",
                "-b",
                &format!("opencode/{name}"),
                &repo.join("wt").join(name).to_string_lossy(),
            ])
            .current_dir(repo)
            .output()
            .expect("git worktree add runs");
        assert!(
            output.status.success(),
            "worktree add: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// One commit on the worktree branch (in the worktree checkout).
    fn commit_in_worktree(repo: &std::path::Path, name: &str) {
        let dir = repo.join("wt").join(name);
        std::fs::create_dir_all(&dir).expect("the worktree checkout");
        std::fs::write(dir.join("ship.txt"), format!("work of {name}")).expect("the file");
        let run = |args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(&dir)
                .output()
                .expect("git runs");
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "the work"]);
    }

    /// A worktree branch with one commit counts one (issue #177).
    #[test]
    fn worktree_commit_count_counts_the_builder_branch() {
        let repo = git_repo("counts-one");
        add_worktree(&repo, "issue-41-251213120000");
        commit_in_worktree(&repo, "issue-41-251213120000");
        let count = OpenCodeRunner::with_binary("opencode")
            .worktree_commit_count(&repo, "issue-41-251213120000");
        assert_eq!(count, Some(1));
    }

    /// An attempted but empty worktree branch counts zero — the
    /// silent no-op the gate fails (issue #177).
    #[test]
    fn worktree_commit_count_reads_zero_on_an_untouched_branch() {
        let repo = git_repo("counts-zero");
        add_worktree(&repo, "issue-41-251213120001");
        let count = OpenCodeRunner::with_binary("opencode")
            .worktree_commit_count(&repo, "issue-41-251213120001");
        assert_eq!(count, Some(0));
    }

    /// A later attempt's collision branch (`<name>-<slug>`) counts
    /// too: the gate reads every branch of the run's worktrees, so a
    /// fallback's separate worktree is not lost (issue #177).
    #[test]
    fn worktree_commit_count_sums_the_collision_variants() {
        let repo = git_repo("counts-variants");
        add_worktree(&repo, "issue-41-251213120002");
        add_worktree(&repo, "issue-41-251213120002-b1af3e");
        commit_in_worktree(&repo, "issue-41-251213120002");
        commit_in_worktree(&repo, "issue-41-251213120002-b1af3e");
        let count = OpenCodeRunner::with_binary("opencode")
            .worktree_commit_count(&repo, "issue-41-251213120002");
        assert_eq!(count, Some(2));
    }

    /// No worktree branch at all — the builder never created one — is
    /// a measured zero, not an unreadable run (issue #177).
    #[test]
    fn worktree_commit_count_answers_zero_without_any_branch() {
        let repo = git_repo("no-branch");
        let count = OpenCodeRunner::with_binary("opencode")
            .worktree_commit_count(&repo, "issue-41-251213120003");
        assert_eq!(count, Some(0));
    }
}
