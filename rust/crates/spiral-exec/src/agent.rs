//! spiral-exec::agent - the independent verifier's agent runs (issue #29,
//! ADR-0001 D6.3). The verifier judges with a fresh context: [`OpenCodeRunner`]
//! asks `opencode run` to answer one prompt in a new empty temporary
//! directory - no `--auto`, so the agent has no write access and no
//! repository; it reads only the material in the prompt. Like `gh`, every
//! run is bounded (the caller passes the seconds) and the child is killed
//! when the limit closes in; the binary path comes from
//! `$SPIRAL_HOME/local.toml` (`opencode_path`), with `opencode` on `PATH`
//! as the default.
//!
//! The runs sit behind [`AgentRunner`]; tests use [`FakeAgentRunner`], so
//! no test spawns a process or touches the network (ADR-0001 D2). This is
//! the crate's second spawn - still the bottom of the dependency stack
//! (ADR-0001 D12); `spiral-core` stays free of it.

use crate::github::wait_for;
use serde_json::Value;
use spiral_core::factory::PermissionMode;
use spiral_core::governance::DiffSummary;
use spiral_core::permission::{
    apply_grant_to_command, build_grant, command_env_snapshot, parse_launch_notes, EnvGrant,
    GrantStyle, LaunchAttestation,
};
use spiral_core::throughput::{turns_of, Turn};
use spiral_test_timing::WallClock;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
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
/// this for every outcome the child reached - success, a non-zero exit,
/// a timeout kill (exit code 124) - and errs only on spawn failure.
/// The runner loop decides status from these fields.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AgentExit {
    /// The child's exit code; `124` when the timeout killed it (the
    /// daemon's rc for a timed-out run), `-1` when none was readable
    /// (which today is exactly the signal-death case: the POSIX status
    /// of a process killed by a signal carries no code).
    pub code: i64,
    /// Issue #145 - the signal that terminated the child, when it died
    /// to a signal (`WIFSIGNALED`): the forensic record of how the
    /// attempt ended. `None` on a normal exit or when unreadable.
    pub terminating_signal: Option<i32>,
    /// Issue #145 - who ended the attempt: `"runner"` when this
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// The external issue URL the job was queued from (issue #121) -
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
    /// keeps the env var unset - an envelope that could not be written
    /// is never a placeholder path.
    pub context_file: Option<String>,
    /// The run's commit attribution env (issue #203): the author the
    /// `[commit_attribution]` policy resolved the owner to, the
    /// optional committer pair and the optional co-authored-by
    /// trailer - `builder_env` maps them onto
    /// `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL`,
    /// `GIT_COMMITTER_NAME`/`GIT_COMMITTER_EMAIL` and
    /// `SPIRAL_ATTRIBUTION_TRAILER`. `None` is the pre-#203 shape: no
    /// identity env at all, the machine's git config as before.
    pub attribution: Option<spiral_core::commit_attribution::CommitEnv>,
    /// The run's base committer pair (issue #291), when the resolved
    /// identity spells one distinct from its author: the builder
    /// child's `GIT_COMMITTER_NAME`/`GIT_COMMITTER_EMAIL` - the
    /// variant a worktree-local git config cannot spell (its
    /// `user.*` keys name the author). The author pair and the
    /// committer default live in the worktree config, written before
    /// this context ever rides. `None` keeps the env unset - the
    /// config's author pair is the committer's too.
    pub identity_committer: Option<(String, String)>,
    /// The run's one-command wall-clock deadline in seconds (issue
    /// #285), from the factory `[budgets]` `command_deadline_seconds`
    /// (already clamped to the attempt ceiling at the use site). The
    /// agent reads it through `SPIRAL_COMMAND_TIMEOUT_SECONDS` so its
    /// own `timeout` wraps agree with the guard's contract.
    pub command_deadline_seconds: u64,
    /// `[instructions] temp_home_browser_mock_keychain` (issue #5239).
    pub mock_keychain_rule: bool,
    /// The operator's stop (issue #4678): polled while the child runs,
    /// and once before it spawns. `None` runs unstoppable.
    pub stop: Option<StopSignal>,
    /// The provider session a native resume re-enters (issue #4678).
    /// The session keeps its own directory, so no worktree is asked for.
    pub resume_session: Option<String>,
    /// Where the child's process group is recorded while it may be alive
    /// (issue #4679). `None` records nothing.
    pub process_record: Option<PathBuf>,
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

/// "Has an operator asked this run to stop?" (issue #4678).
#[derive(Clone)]
pub struct StopSignal(Arc<dyn Fn() -> bool + Send + Sync>);

impl StopSignal {
    /// Wrap the read that answers.
    pub fn new(requested: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(requested))
    }

    /// Is a stop requested now?
    pub fn requested(&self) -> bool {
        (self.0)()
    }
}

impl std::fmt::Debug for StopSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StopSignal")
    }
}

impl PartialEq for StopSignal {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for StopSignal {}

/// The terminator of an attempt an operator's stop ended with every
/// process confirmed gone (issue #4678).
pub const TERMINATOR_OPERATOR: &str = "operator";
/// The same stop, with a process that outlived the kill.
pub const TERMINATOR_UNCONFIRMED: &str = "operator_unconfirmed";

/// How often a running child's stop signal is read.
const STOP_POLL: Duration = Duration::from_millis(500);
/// What a stopped tree gets to exit on TERM before KILL.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// A context without the loop's values is still complete: every field
/// an identity carries its zero or empty value - except the command
/// deadline (issue #285), whose default is the guard's, because a
/// zero-second deadline is not "immediate", it is a configuration
/// error never shipped by accident.
impl Default for BuilderContext {
    fn default() -> Self {
        BuilderContext {
            run: 0,
            repo: String::new(),
            issue: 0,
            event: String::new(),
            action: String::new(),
            log: String::new(),
            marker: String::new(),
            issue_url: None,
            labels: Vec::new(),
            context_file: None,
            attribution: None,
            identity_committer: None,
            command_deadline_seconds: spiral_core::cmd_safety::DEFAULT_COMMAND_DEADLINE_SECS,
            mock_keychain_rule: false,
            stop: None,
            resume_session: None,
            process_record: None,
            permission_mode: PermissionMode::default(),
            factory_version: String::new(),
            launch_grant: None,
            grant_style: GrantStyle::default(),
            launch_notes: Vec::new(),
        }
    }
}

/// Validate a [`BuilderContext`]'s launch notes and resolve its effective
/// mode and grant (issue #2200). Fail closed on unknown launch notes:
/// returns `Err` and the caller must not spawn.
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

/// The step's resolved tuning (issue #213) one builder invocation
/// carries as explicit parameters - never env vars and never settings
/// files in the run's private home: `effort` is the applied
/// reasoning-effort level's name (the catalog-proven one, `None` when
/// none applies) and `advisor` the step's resolved advisor-model
/// identifier. Every harness implementation maps them onto its own
/// invocation surface; a value the surface cannot carry is the
/// implementation's honesty to record, never to drop silently.
#[derive(Debug, Clone, Copy, Default)]
pub struct StepTuning<'a> {
    pub effort: Option<&'a str>,
    pub advisor: Option<&'a str>,
}

/// One agent model behind a trait (issue #29): the prompt in, the
/// assistant's answer text out. `timeout_s` is the enforced limit; the
/// runner kills the run when it closes in.
///
/// Issue #41 adds the builder half: [`AgentRunner::run_build`] runs one
/// model on one prompt inside a repo checkout and isolated worktree,
/// reporting the exit rather than demanding success - the runner loop
/// walks the model chain over these results.
pub trait AgentRunner {
    /// Run one model on one prompt and return the assistant's text.
    fn complete(&self, prompt: &str, model: &str, timeout_s: u64) -> Result<String, AgentError>;

    /// Run one model on the builder's prompt in `repo_dir`, on the
    /// isolated worktree `worktree`, with the agent's own environment;
    /// the outcome is [`AgentExit`] whatever the code. Only a spawn
    /// failure errs.
    ///
    /// The resolved step tuning rides in [`StepTuning`] - one explicit
    /// parameter per invocation, so a harness switch or a fallback
    /// chain carries the same pair with it.
    fn run_build(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
        model: &str,
        prompt: &str,
        timeout_s: u64,
        tuning: StepTuning<'_>,
    ) -> Result<AgentExit, AgentError>;

    /// The builder run's context - the run's identity and transcript -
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

    /// The CLI a run would launch (issue #5060); `None` when unknown.
    fn cli_info(&self) -> Option<CliInfo> {
        None
    }

    /// The empty-run gate's commit count (issue #177): how many
    /// commits the run's worktree holds beyond the checkout's base.
    /// The run's worktrees are named `<worktree>` (rerun and collision
    /// variants `<worktree>-<slug>`); the count sums the tip of every
    /// one, so a multi-attempt chain's later attempts count too. `None`
    /// when the count cannot be read - git missing, say - and the gate
    /// fails open: a run is never failed for a worktree
    /// its reader could not see. The default: never readable.
    fn worktree_commit_count(&self, repo_dir: &std::path::Path, worktree: &str) -> Option<u64> {
        let _ = (repo_dir, worktree);
        None
    }

    /// The run's base identity edge (issue #291): write the resolved
    /// identity into the checkout's git config before the builder
    /// spawns (`git config --local user.name`/`user.email` - the pair
    /// every worktree of that checkout's commits reads: the author
    /// pair, and the committer default where the block names no
    /// distinct committer). A distinct committer pair does not fit the
    /// config's `user.*` keys; it rides the child's `GIT_COMMITTER_*`
    /// env off the [`BuilderContext`] instead. The default is the
    /// unwired edge - the error the resolution's fail-closed posture
    /// reports (a run whose configured identity could not be written
    /// is denied, never left to an ambient commit).
    fn write_worktree_identity(
        &self,
        repo_dir: &std::path::Path,
        identity: &spiral_core::git_identity::GitIdentity,
    ) -> Result<(), String> {
        let _ = identity;
        Err(format!(
            "the agent runner's identity edge is unwired (repo_dir {})",
            repo_dir.display()
        ))
    }

    /// The commit-attribution step's read (issue #203): every commit
    /// the run's worktrees hold beyond the checkout's base,
    /// each as the raw git metadata spells it - author name, author
    /// email, committer email. The same worktree walk
    /// [`AgentRunner::worktree_commit_count`] makes; `None` when the
    /// read fails (no worktree, no git) and the step fails open - a
    /// run is never failed for commits its reader could not see, the
    /// record rides the observed span instead. The default: never
    /// readable.
    fn worktree_commit_authors(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
    ) -> Option<Vec<spiral_core::commit_attribution::CommitAuthor>> {
        let _ = (repo_dir, worktree);
        None
    }

    /// The five measures of the run's worktree diff (issue #180): the
    /// file count, the added/removed lines, the new type declarations
    /// and the net deleted test assertions - the anti-churn gate's
    /// `DiffSummary`, read from git (`diff --numstat` for the counts,
    /// a bounded `-U0` patch scan for the declarations and asserts).
    /// `None` when the diff cannot be read - no worktree,
    /// git missing - and the gate fails open: a run is never failed
    /// for a worktree its reader could not see. The default: never
    /// readable.
    fn worktree_diff_summary(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
    ) -> Option<DiffSummary> {
        let _ = (repo_dir, worktree);
        None
    }

    /// The per-path measure of the run's worktree diff (issue #243):
    /// one [`ChangeRow`] per numstat row, added and deleted lines kept
    /// apart - the diff-size guardrail's input, the paths and the
    /// counts its count and its top-contributor read both come from.
    /// `None` when the diff cannot be read - no worktree,
    /// git missing - and the gate fails open, the same fail-open every
    /// gate carries. The default: never readable.
    fn worktree_numstat(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
    ) -> Option<Vec<spiral_core::diff_guard::ChangeRow>> {
        let _ = (repo_dir, worktree);
        None
    }

    /// The run's primary worktree checkout on disk (issue #231): the
    /// latest attempt's directory among those `git worktree list` names
    /// for the run - the delivery playbook's format check walks it,
    /// untracked files included. `None` when the run has no worktree
    /// (or git could not say) - the step fails
    /// open, the run is never failed for a checkout its reader could
    /// not see. The default: never readable.
    fn worktree_path(&self, repo_dir: &std::path::Path, worktree: &str) -> Option<PathBuf> {
        let _ = (repo_dir, worktree);
        None
    }

    /// The run's worktree's head SHA (issue #231): what the build's
    /// commits sit at - the SHA the recorded step outcomes stamp, so the
    /// delivery gate scoped to a head SHA reads only this cycle's
    /// outcomes. `None` when the worktree cannot be read - fail open, as the gates do.
    /// The default: never readable.
    fn worktree_head_sha(&self, repo_dir: &std::path::Path, worktree: &str) -> Option<String> {
        let _ = (repo_dir, worktree);
        None
    }

    /// The model turns a session's transcript reports since `since_ms`
    /// (issue #5292). The default: an agent with no transcript has none.
    fn model_turns(&self, session: &str, since_ms: u64) -> Result<Vec<Turn>, String> {
        let _ = (session, since_ms);
        Ok(Vec::new())
    }
}

/// Where the agent's binary path lives: `local.toml` under the spiral
/// home (`$SPIRAL_HOME`, default `~/.spiral`), key `opencode_path`
/// (issue #29). A missing home, file or key is not an error - the
/// default `opencode` on `PATH` takes over.
const LOCAL_TOML: &str = "local.toml";
const DEFAULT_BINARY: &str = "opencode";
/// The most transcript pages one attempt's turns are read from.
const MAX_TRANSCRIPT_PAGES: usize = 50;
/// How long one transcript read may take.
const TRANSCRIPT_LIMIT: Duration = Duration::from_secs(10);

use spiral_core::cli_version::CliInfo;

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

    /// A runner for an explicit binary - tests use the fake, the CLI
    /// tests an alternate path with this.
    pub fn with_binary(binary: impl Into<String>) -> Self {
        OpenCodeRunner {
            binary: binary.into(),
            home: None,
            context: std::sync::Mutex::new(None),
            last_attestation: std::sync::Mutex::new(None),
        }
    }

    /// `GET <path>` on the agent's own server: where a session's
    /// transcript is read while it runs (issue #5310).
    pub fn transcript_get(&self, path: &str) -> Result<Value, String> {
        let mut cmd = Command::new(&self.binary);
        cmd.args(["api", "get", path]);
        let out = crate::branch_status::output_within(&mut cmd, TRANSCRIPT_LIMIT)?;
        if !out.status.success() {
            let why = String::from_utf8_lossy(&out.stderr);
            return Err(spiral_core::redact::redact(why.trim()));
        }
        serde_json::from_slice(&out.stdout).map_err(|e| format!("transcript answer: {e}"))
    }

    /// Parse the `--format json` stream (one JSON object per line) and
    /// return the assistant's text: the text of every `text` part, in
    /// stream order. Objects without a text part are skipped - the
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

/// How long `--version` and a version manager's `which` may take.
const VERSION_LIMIT: Duration = Duration::from_secs(10);

/// The binary behind a command name: found on `PATH`, a version-manager
/// shim asked for its target, then every link followed.
fn real_binary(binary: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    let found = if binary.contains('/') {
        PathBuf::from(binary)
    } else {
        std::env::split_paths(path_var)
            .map(|dir| dir.join(binary))
            .find(|path| path.is_file())?
    };
    let shown = found.to_string_lossy();
    let manager = [("/mise/shims/", "mise"), ("/.asdf/shims/", "asdf")]
        .into_iter()
        .find_map(|(mark, manager)| shown.contains(mark).then_some(manager));
    let target = manager.and_then(|manager| {
        let mut cmd = Command::new(manager);
        cmd.arg("which").arg(found.file_name()?);
        let out = crate::branch_status::output_within(&mut cmd, VERSION_LIMIT).ok()?;
        out.status
            .success()
            .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
    });
    std::fs::canonicalize(target.unwrap_or(found)).ok()
}

impl AgentRunner for OpenCodeRunner {
    fn cli_info(&self) -> Option<CliInfo> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let real = real_binary(&self.binary, &path)?;
        // Asked of the configured command, so a shim picks as a run would.
        let mut cmd = Command::new(&self.binary);
        cmd.arg("--version");
        crate::credproxy::strip_credential_env(&mut cmd);
        let version = crate::branch_status::output_within(&mut cmd, VERSION_LIMIT)
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| {
                spiral_core::cli_version::version_in(&String::from_utf8_lossy(&out.stdout))
            });
        let home = self.home.as_ref().map(|home| home.to_string_lossy());
        let path = real.to_string_lossy().into_owned();
        Some(CliInfo {
            ownership: spiral_core::cli_version::ownership(&path, home.as_deref().unwrap_or("")),
            path,
            version,
        })
    }

    /// Newest page first, back to the first message older than
    /// `since_ms`. A child session's turns are not in the answer.
    fn model_turns(&self, session: &str, since_ms: u64) -> Result<Vec<Turn>, String> {
        let base = format!("/api/session/{session}/message?limit=200");
        let mut path = format!("{base}&order=desc");
        let mut turns = Vec::new();
        for _ in 0..MAX_TRANSCRIPT_PAGES {
            let page = self.transcript_get(&path)?;
            let Some(messages) = page["data"].as_array() else {
                return Err("transcript answer: no messages".into());
            };
            turns.extend(turns_of(messages, since_ms));
            let older = messages
                .last()
                .and_then(|message| message["time"]["created"].as_u64())
                .is_some_and(|at| at >= since_ms);
            match page["cursor"]["next"].as_str() {
                Some(next) if older => path = format!("{base}&cursor={next}"),
                _ => return Ok(turns),
            }
        }
        // A part of the run's turns would read as all of them.
        Err(format!(
            "transcript: more than {MAX_TRANSCRIPT_PAGES} pages"
        ))
    }

    /// The run's primary worktree checkout on disk (issue #231): the
    /// latest attempt's - the delivery playbook's format check walks
    /// it, untracked files included. `None` fails the step open.
    fn worktree_path(&self, repo_dir: &std::path::Path, worktree: &str) -> Option<PathBuf> {
        let (path, _) = Self::run_worktrees(repo_dir, worktree).into_iter().next()?;
        Some(path)
    }

    /// The run's worktree's head SHA (issue #231): what the build's
    /// commits sit at, detached or on a branch - the SHA the recorded
    /// step outcomes stamp, so the delivery gate scoped to a head SHA
    /// reads only this cycle's outcomes. `None` when the run has no
    /// worktree; fail open, as the gates do.
    fn worktree_head_sha(&self, repo_dir: &std::path::Path, worktree: &str) -> Option<String> {
        let (_, head) = Self::run_worktrees(repo_dir, worktree).into_iter().next()?;
        Some(head)
    }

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
        // environment - the parent's credential-shaped variables are
        // stripped before the spawn, on both run kinds.
        crate::credproxy::strip_credential_env(&mut cmd);
        crate::headless::apply(&mut cmd, &spiral_store::trace::spiral_home(), None);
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
        tuning: StepTuning<'_>,
    ) -> Result<AgentExit, AgentError> {
        if let Ok(mut att) = self.last_attestation.lock() {
            *att = None;
        }
        let StepTuning { effort, advisor } = tuning;
        let context = self.builder_context()?;
        // Fail closed on unknown launch notes (issue #2200) BEFORE any
        // log file or child process is created.
        let (perm_mode, grant, grant_style) = context_launch_plan(&context)
            .map_err(|e| AgentError::Spawn(format!("launch aborted: {e}")))?;
        self.mark_checkpoint(repo_dir, worktree);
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
            "# run {} repo {} issue #{} event {} action {} model {} effort {} advisor {}",
            context.run,
            context.repo,
            context.issue,
            context.event,
            context.action,
            model,
            effort.unwrap_or("default"),
            advisor.unwrap_or("none")
        )
        .map_err(|e| AgentError::Spawn(e.to_string()))?;

        // The daemon's builder command, `--auto` and an isolated
        // worktree; the prompt is the last argument. An empty chain
        // entry runs the builder's default model (no `-m`).
        //
        // The effort knob (issue #213): the step's applied level rides
        // the `-m` argument as the harness's documented variant suffix
        // (`provider/model#variant`) - an explicit parameter of the
        // invocation line, not an env variable and never a settings
        // file in the run's private home. Only a catalog-proven level
        // arrives here (the runner's enforcement downgrades what the
        // model cannot prove), and an empty chain entry - the builder's
        // default model - carries no `-m` at all, so no level can ride
        // it either. A harness that grew a dedicated effort flag would
        // swap this spelling in one place.
        let tuned_model = match effort {
            Some(level) if !model.is_empty() => format!("{model}#{level}"),
            _ => model.to_string(),
        };
        // The advisor model (issue #213) rides the prompt - the
        // invocation's last argument - as an explicit directive the
        // same command line carries: no env var, no settings file in
        // the run's home, and the value survives a harness switch the
        // way the effort parameter does, because the runner passes
        // both on every attempt from the pipeline definition alone.
        // (opencode carries no dedicated advisor flag today; when one
        // appears, this spelling swaps for it in one place.)
        let tuned_prompt = match advisor {
            Some(id) => format!(
                "{prompt}\n\nAdvisor model (the pipeline definition \
                 named it for this step): `{id}`. Where the task calls \
                 for a second opinion, consult it before committing a \
                 change of direction."
            ),
            None => prompt.to_string(),
        };
        let mut cmd = Command::new(&self.binary);
        cmd.args(["run", "--auto", "--archived", "--format", "json"]);
        match context.resume_session.as_deref() {
            // The native resume (issue #4678): the session continues in
            // the directory it was started in.
            Some(session) => {
                cmd.arg("--session").arg(session);
            }
            None => {
                // The value is optional to opencode, so it must be
                // attached: a separate argument is read as message text
                // and the worktree gets a random name (issue #4940).
                cmd.arg(format!("--worktree={worktree}"));
            }
        }
        cmd.arg("--title")
            .arg(format!("agent {} #{}", context.repo, context.issue));
        if !tuned_model.is_empty() {
            cmd.arg("-m").arg(&tuned_model);
        }
        builder_env(&mut cmd, model, &self.binary, &context, &home);
        // Unattended: no window, no prompt (issue #5197).
        let windows = crate::headless::record_beside(&log_path);
        crate::headless::apply(&mut cmd, &home, Some(&windows));
        if context.mock_keychain_rule {
            crate::headless::require_mock_keychain(&mut cmd, &home)
                .map_err(|e| AgentError::Spawn(format!("browser rule: {e}")))?;
        }
        // Issue #102: the builder's child never inherits the parent's
        // credential-shaped variables (OAuth tokens, key vars, master
        // keys) - the runner sanitizes before spawning.
        crate::credproxy::strip_credential_env(&mut cmd);
        // Launch-permission grant layer (issue #2200): scrub every
        // permission-bearing env key (case-insensitively, ambient and
        // explicit) first, then apply the intended grant LAST so scrubbing
        // cannot delete it. Restricted modes get scrub-only, so an ambient
        // SPIRAL_PERMISSION_MODE / FULL_ACCESS cannot leak in. The prompt
        // is appended last, after any arg-style grant flags.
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
        cmd.arg(tuned_prompt)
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
        let applied_args: Vec<String> = cmd
            .get_args()
            .filter_map(|a| a.to_str().map(str::to_string))
            .collect();

        // Own process group: the timeout kills the agent's whole tree,
        // not just the leader (the daemon's spawn, issue #41).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }

        let started = std::time::Instant::now();
        let stop = context.stop.clone();
        // A stop that arrived before the spawn starts nothing.
        if stop.as_ref().is_some_and(StopSignal::requested) {
            return Ok(AgentExit {
                code: -1,
                terminator: Some(TERMINATOR_OPERATOR.into()),
                log: log_path.to_string_lossy().into_owned(),
                ..AgentExit::default()
            });
        }
        let spawn = cmd.spawn().map_err(|e| AgentError::Spawn(e.to_string()));
        let outcome = match spawn {
            Err(e) => Err(AgentError::Spawn(e.to_string())),
            Ok(mut child) => {
                let pid = child.id();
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
                if let (Some(path), Ok(item)) = (
                    context.process_record.as_deref(),
                    spiral_core::span::ItemRef::parse(&format!(
                        "{}#{}",
                        context.repo, context.issue
                    )),
                ) {
                    crate::run_recheck::record_process(path, &item, context.run, pid);
                }
                let mut stopped = false;
                let mut last_look = std::time::Instant::now();
                let exited = wait_for(
                    Duration::from_secs(timeout_s),
                    &mut || {
                        if child.try_wait()?.is_some() {
                            return Ok(true);
                        }
                        if let Some(stop) = &stop {
                            if last_look.elapsed() >= STOP_POLL {
                                last_look = std::time::Instant::now();
                                stopped = stop.requested();
                            }
                        }
                        Ok(stopped)
                    },
                    &mut WallClock::new(),
                )
                .map_err(|e| AgentError::Spawn(e.to_string()))?;
                let finished = exited && !stopped;
                let (stop_confirmed, survivors) = if stopped {
                    stop_tree_reporting(pid, &mut || child.try_wait().map(|s| s.is_some()))
                } else {
                    (false, Vec::new())
                };
                if !exited {
                    // TERM the group, one grace pause, then KILL; the
                    // run reports 124, the daemon's timed-out rc.
                    // (Issue #145: this kill is recorded as the runner
                    // terminating the attempt - the terminator field
                    // below carries it.)
                    kill_group(pid, true);
                    std::thread::sleep(Duration::from_secs(3));
                    kill_group(pid, false);
                }
                let status = child.wait().map_err(|e| AgentError::Spawn(e.to_string()))?;
                // A builder that ended on its own leaves its background
                // children in the group this spawn made (issue #5156).
                if finished {
                    reclaim_group(pid);
                }
                // A process that outlived an interrupt stays on record for
                // the next start to stop.
                if let Some(path) = context.process_record.as_deref() {
                    if !stopped || stop_confirmed {
                        let _ = std::fs::remove_file(path);
                    } else {
                        crate::run_recheck::record_survivors(path, &survivors);
                    }
                }
                // Issue #145: a child that died TO A SIGNAL carries its
                // terminating signal in the POSIX status (`WIFSIGNALED`) -
                // the forensic record of how the attempt ended when the
                // runner did not end it (or did). The exit code of such a
                // status is unreadable and stays `-1`, exactly as before.
                #[cfg(unix)]
                let terminating_signal = std::os::unix::process::ExitStatusExt::signal(&status);
                #[cfg(not(unix))]
                let terminating_signal: Option<i32> = None;
                let terminator: Option<String> = if stopped {
                    Some(
                        if stop_confirmed {
                            TERMINATOR_OPERATOR
                        } else {
                            TERMINATOR_UNCONFIRMED
                        }
                        .into(),
                    )
                } else if !finished {
                    Some("runner".into())
                } else if terminating_signal.is_some() {
                    // The runner never sent this one: an operator, an
                    // OOM-ish killer, a lost terminal session - the
                    // audit trail's "who ended it" answer where the
                    // sender is recoverable, and the signal number is
                    // the only provenance the OS exposes here.
                    Some("external".into())
                } else {
                    None
                };
                let code: i64 = if !exited {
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

    fn write_worktree_identity(
        &self,
        repo_dir: &std::path::Path,
        identity: &spiral_core::git_identity::GitIdentity,
    ) -> Result<(), String> {
        write_local_identity(repo_dir, identity)
    }

    fn worktree_commit_count(&self, repo_dir: &std::path::Path, worktree: &str) -> Option<u64> {
        // An unreadable piece is `None`: the gate fails open rather than
        // fail a run it could not measure.
        let (excluded, tips) = self.run_work(repo_dir, worktree)?;
        commit_count(repo_dir, &tips, &excluded)
    }

    /// The run's observed commit identities (issue #203): per worktree
    /// tip - the collision variants included - the commits beyond
    /// the checkout's base with their raw git metadata (`git log`
    /// `%an%x09%ae%x09%cn%x09%ce`), oldest first, the walk the
    /// commit count makes. `None` on an unreadable piece: the
    /// attribution step fails open, the same shape every gate's
    /// unmeasured worktree takes.
    fn worktree_commit_authors(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
    ) -> Option<Vec<spiral_core::commit_attribution::CommitAuthor>> {
        let (excluded, tips) = self.run_work(repo_dir, worktree)?;
        if tips.is_empty() {
            // No worktree at all: the builder produced nothing.
            return Some(Vec::new());
        }
        let mut authors = Vec::new();
        {
            let output = Command::new("git")
                .arg("-C")
                .arg(repo_dir)
                .args(["log", "--format=%an%x09%ae%x09%cn%x09%ce"])
                .args(&tips)
                .arg("--not")
                .args(&excluded)
                .output()
                .ok()
                .filter(|output| output.status.success())?;
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let mut cells = line.splitn(4, '\t');
                let author_name = cells.next()?;
                let author_email = cells.next()?;
                // The committer's name rides column three; the
                // identity the record and the allowed set speak is
                // only its email (column four). All four cells are
                // consumed, so a row missing any is the malformed
                // read the comment below admits.
                let _committer_name = cells.next()?;
                let committer_email = cells.next()?;
                if author_name.trim().is_empty() || author_email.trim().is_empty() {
                    // A malformed row is never a parse: the read is
                    // honest about not reading.
                    return None;
                }
                authors.push(spiral_core::commit_attribution::CommitAuthor::new(
                    author_name,
                    author_email,
                    committer_email,
                ));
            }
        }
        Some(authors)
    }

    /// The run's measured diff (issue #180): per worktree tip - the
    /// collision variants included, every tip counts its lines -
    /// the numstat read gives the file and line counts, and a bounded
    /// `-U0` patch scan the new type declarations and the net deleted
    /// test assertions. The scan runs only while the summed totals sit
    /// under the gate's megadiff ceiling: a branch whose totals alone
    /// already decide `megadiff` never gets its huge patch read. Any
    /// unreadable piece (no git, no branch, no parse) is `None` - the
    /// gate fails open.
    fn worktree_diff_summary(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
    ) -> Option<DiffSummary> {
        let (excluded, tips) = self.run_work(repo_dir, worktree)?;
        if tips.is_empty() {
            // No worktree: an empty diff. The empty-run gate
            // (issue #177) owns this shape; the anti-churn gate never
            // sees it in a real run.
            return Some(DiffSummary::default());
        }
        let mut summary = DiffSummary::default();
        let mut added_asserts = 0_u64;
        for tip in tips {
            let Some(from) = diff_start(repo_dir, &tip, &excluded)? else {
                continue;
            };
            // The padding windows begin fresh per branch: a branch's
            // last test never reaches into the next branch's patch.
            let mut pending_window: Option<(u64, bool)> = None;
            let mut branch_padding = 0_u64;
            let numstat = Command::new("git")
                .args([
                    "-C",
                    &repo_dir.to_string_lossy(),
                    "diff",
                    "--numstat",
                    &format!("{from}..{tip}"),
                ])
                .output()
                .ok()
                .filter(|output| output.status.success())?;
            for line in String::from_utf8_lossy(&numstat.stdout).lines() {
                let mut columns = line.splitn(3, '\t');
                let added = columns.next().unwrap_or("-");
                let removed = columns.next().unwrap_or("-");
                // A tab in the path's tail belongs to the name; the
                // counts are the first two cells. A binary file reads
                // `-` in both: it counts as a file, never lines.
                match (added.parse::<u64>(), removed.parse::<u64>()) {
                    (Ok(added), Ok(removed)) => {
                        summary.files_changed += 1;
                        summary.lines_added += added;
                        summary.lines_removed += removed;
                    }
                    _ => summary.files_changed += 1,
                }
            }
            // The patch scan, bounded: a branch whose summed totals
            // already exceed the megadiff ceiling is decided by its
            // counts alone - `megadiff` - and its huge patch is never
            // read.
            if summary.lines_changed() > spiral_core::governance::MAX_LINES_CHANGED {
                continue;
            }
            let patch = Command::new("git")
                .args([
                    "-C",
                    &repo_dir.to_string_lossy(),
                    "diff",
                    "-U0",
                    &format!("{from}..{tip}"),
                ])
                .output()
                .ok()
                .filter(|output| output.status.success())?;
            for line in String::from_utf8_lossy(&patch.stdout).lines() {
                // The `-U0` headers (`+++ <path>` / `--- <path>`) are
                // never content; a source line that begins with three
                // markers and a space is misread rather than parsed -
                // the heuristic's documented edge. Each file's header
                // also closes the padding window: a test body never
                // reaches across a file.
                if line.starts_with("+++ ") || line == "+++" {
                    flush_padding_window(&mut pending_window, &mut branch_padding);
                    continue;
                }
                if line.starts_with("--- ") || line == "---" {
                    flush_padding_window(&mut pending_window, &mut branch_padding);
                    continue;
                }
                if line.starts_with("diff --git ") {
                    flush_padding_window(&mut pending_window, &mut branch_padding);
                    continue;
                }
                if let Some(rest) = line.strip_prefix('+') {
                    // An added line: the declaration scan, and the
                    // assert twin that offsets its own removal - a
                    // moved test counts in both directions. The
                    // padding scan opens a window on a test body's
                    // first line and counts the window out unless a
                    // behavior check lands inside it.
                    if carried_test_assertion(rest) {
                        added_asserts += 1;
                    }
                    if starts_test_definition(rest) {
                        flush_padding_window(&mut pending_window, &mut branch_padding);
                        pending_window = Some((1, carries_behavior_check(rest)));
                    } else if let Some((lines, asserted)) = pending_window.as_mut() {
                        *lines += 1;
                        if carries_behavior_check(rest) {
                            *asserted = true;
                        }
                        if *lines >= PADDING_WINDOW_LINES {
                            flush_padding_window(&mut pending_window, &mut branch_padding);
                        }
                    }
                    let text = rest.trim();
                    let stripped = text.strip_prefix("pub ").unwrap_or(text);
                    if starts_type_declaration(stripped) {
                        summary.new_types += 1;
                    }
                } else if let Some(rest) = line.strip_prefix('-') {
                    // A removed line: the coverage the diff took
                    // away, counted down again above when the diff
                    // moved the assert instead of deleting it.
                    if carried_test_assertion(rest) {
                        summary.removed_asserts += 1;
                    }
                }
            }
            // The patch is over: the last window counts as any other.
            flush_padding_window(&mut pending_window, &mut branch_padding);
            summary.padding_tests += branch_padding;
        }
        // A moved test's `#[test]` twin offsets its removal - only the
        // net deletions are the coverage the diff took away.
        summary.removed_asserts = summary.removed_asserts.saturating_sub(added_asserts);
        Some(summary)
    }

    /// The run's per-path diff measure (issue #243): per worktree
    /// tip - the collision variants included, every tip counts -
    /// the `git diff --numstat` rows, merged additively per path the
    /// way the commit count and the anti-churn summary merge. A
    /// binary row (`-` in both counts) merges too, measuring `0/0` -
    /// it counts a changed file, never lines. Any unreadable piece
    /// (no git, a failed read) is `None` - the gate
    /// fails open.
    fn worktree_numstat(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
    ) -> Option<Vec<spiral_core::diff_guard::ChangeRow>> {
        let (excluded, tips) = self.run_work(repo_dir, worktree)?;
        if tips.is_empty() {
            // No worktree at all: the builder produced nothing -
            // an empty changeset, no rows.
            return Some(Vec::new());
        }
        let mut rows: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        for tip in tips {
            let Some(from) = diff_start(repo_dir, &tip, &excluded)? else {
                continue;
            };
            let numstat = Command::new("git")
                .args([
                    "-C",
                    &repo_dir.to_string_lossy(),
                    "diff",
                    "--numstat",
                    &format!("{from}..{tip}"),
                ])
                .output()
                .ok()
                .filter(|output| output.status.success())?;
            for line in String::from_utf8_lossy(&numstat.stdout).lines() {
                // The numstat columns: `added`, `removed`, then the
                // path (a tab in the path's tail belongs to the name;
                // the counts are the first two cells). A binary file
                // reads `-` in both counts: it merges too, measuring
                // `0/0` - a changed file, never lines.
                let mut columns = line.splitn(3, '\t');
                let added = columns.next().unwrap_or("");
                let removed = columns.next().unwrap_or("");
                let path = columns.next().unwrap_or("").trim_end_matches('\r');
                if path.is_empty() {
                    // A pathless row carries nothing - never read.
                    continue;
                }
                let entry = rows.entry(path.to_string()).or_insert((0, 0));
                entry.0 += added.parse::<u64>().unwrap_or(0);
                entry.1 += removed.parse::<u64>().unwrap_or(0);
            }
        }
        Some(
            rows.into_iter()
                .map(
                    |(path, (added, deleted))| spiral_core::diff_guard::ChangeRow {
                        path,
                        added,
                        deleted,
                    },
                )
                .collect(),
        )
    }
}

/// The refs that keep where the checkout stood when `worktree`'s
/// attempts started. Refs, so a later process reads them too and a
/// deleted or rewritten branch does not take the commit away.
fn checkpoint_refs(worktree: &str) -> String {
    format!("refs/spiral/checkpoint/{worktree}")
}

fn checkpoints(repo_dir: &std::path::Path, worktree: &str) -> Vec<String> {
    let refs = checkpoint_refs(worktree);
    let args = ["for-each-ref", "--format=%(objectname)", &refs];
    let found = git_line(repo_dir, &args).unwrap_or_default();
    found.lines().map(str::to_string).collect()
}

/// One line of git's answer in `repo_dir`; `None` when git refuses.
fn git_line(repo_dir: &std::path::Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The commits reachable from `tips` and from none of `excluded`, each
/// counted once however many tips share it.
fn commit_count(repo_dir: &std::path::Path, tips: &[String], excluded: &[String]) -> Option<u64> {
    if tips.is_empty() {
        return Some(0);
    }
    let mut args = vec!["rev-list", "--count"];
    args.extend(tips.iter().map(String::as_str));
    args.push("--not");
    args.extend(excluded.iter().map(String::as_str));
    git_line(repo_dir, &args)?.parse().ok()
}

/// Where the diff of `tip`'s own work starts: its latest fork from any
/// of `excluded`, so neither a moved checkout nor merged-in upstream
/// commits show up in it. `Some(None)` for a tip with nothing of its
/// own, `None` when git cannot say.
fn diff_start(
    repo_dir: &std::path::Path,
    tip: &str,
    excluded: &[String],
) -> Option<Option<String>> {
    if commit_count(repo_dir, &[tip.to_string()], excluded)? == 0 {
        return Some(None);
    }
    let mut start: Option<String> = None;
    for rev in excluded {
        // A checkpoint may share no history with the tip.
        let Some(fork) = git_line(repo_dir, &["merge-base", rev, tip]) else {
            continue;
        };
        let later = start.as_deref().is_none_or(|start| {
            git_line(repo_dir, &["merge-base", "--is-ancestor", start, &fork]).is_some()
        });
        if later {
            start = Some(fork);
        }
    }
    // Own commits and no fork anywhere: git cannot say.
    start.map(Some)
}

/// Whether one source line declares a new type (issue #180): the
/// `struct`/`enum`/`trait`/`type` keywords at line start in
/// definition position - a leading `pub ` already stripped by the
/// caller. A line that merely uses a type never declares one; the
/// heuristic the anti-churn gate's speculative rule reads.
fn starts_type_declaration(text: &str) -> bool {
    ["struct ", "enum ", "trait ", "type "]
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

/// Whether one source line opens a test body (issue #180, handoff 4):
/// the test definitions the coverage-padding scan tracks - Rust's
/// `#[test]` attributes and `test_*` functions, Python's `test_*`,
/// Go's `TestXxx`. Helpers and non-test types never open one.
fn starts_test_definition(text: &str) -> bool {
    let text = text.trim().trim_start_matches("pub ").trim_start();
    [
        "#[test]",
        "#[tokio::test]",
        "fn test_",
        "def test_",
        "func Test",
    ]
    .iter()
    .any(|needle| text.starts_with(needle))
}

/// Whether one source line carries a behavior check (issue #180,
/// handoff 4): the assertion macros the padding scan reads as
/// evidence a test verifies something. Deliberately narrower than
/// [`carried_test_assertion`] - a `#[test]` attribute is a
/// definition, not a verification - so a test that owns its
/// attribute but asserts on nothing still reads as padding.
fn carries_behavior_check(text: &str) -> bool {
    [
        "assert!",
        "assert_eq!",
        "assert_ne!",
        "assert_matches!",
        "assert(",
        "assert_raises",
        "assertRaises",
        "panic!",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// The padding window a new test body gets to prove itself in
/// (issue #180, handoff 4): a test whose first this-many added lines
/// carry no behavior check is padding - a test written to satisfy a
/// coverage number, not to verify behavior.
const PADDING_WINDOW_LINES: u64 = 8;

/// The padding window's flush (issue #180, handoff 4): an unasserted
/// window counts one padded test, then the slot closes whether it
/// counted or not.
fn flush_padding_window(window: &mut Option<(u64, bool)>, padding: &mut u64) {
    if let Some((_, asserted)) = window.take() {
        if !asserted {
            *padding += 1;
        }
    }
}

/// Whether one source line carries a test assertion or test
/// scaffolding (issue #180): the assertion macros, the panics and the
/// `#[test]` attributes - the coverage a run may not take away. The
/// diff's net over moved-and-deleted lines is what the gate reads.
fn carried_test_assertion(text: &str) -> bool {
    [
        "assert!",
        "assert_eq!",
        "assert_ne!",
        "assert_matches!",
        "panic!",
        "#[test]",
        "#[tokio::test]",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

impl OpenCodeRunner {
    /// The builder context the loop set; an unset one is a spawn error -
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

    /// Keep the checkout's HEAD before an attempt. Not one that holds the
    /// run's own commits, as on a retry with the run's branch checked
    /// out: kept, it would hide them for good. Fails open, as the gates
    /// that read it do.
    fn mark_checkpoint(&self, repo_dir: &std::path::Path, worktree: &str) {
        let Some(head) = git_line(repo_dir, &["rev-parse", "-q", "--verify", "HEAD"]) else {
            return;
        };
        let tips = self.worktree_tips(repo_dir, worktree);
        if !tips.is_empty() {
            let mut excluded = checkpoints(repo_dir, worktree);
            let before = commit_count(repo_dir, &tips, &excluded);
            excluded.push(head.clone());
            if commit_count(repo_dir, &tips, &excluded) != before {
                return;
            }
        }
        let name = format!("{}/{head}", checkpoint_refs(worktree));
        let _ = git_line(repo_dir, &["update-ref", &name, &head]);
    }

    /// What the run itself committed: the revisions to leave out, and
    /// its tips. Left out are where the checkout stood as each attempt
    /// started (issue #5293), where it stands now, and the remote's
    /// default branch, so neither a branch switch mid-run nor upstream
    /// commits a run rebased or merged in count as its own. `None` when that hides every
    /// commit past HEAD: merged work and pulled commits look alike, and
    /// the gates fail open.
    fn run_work(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
    ) -> Option<(Vec<String>, Vec<String>)> {
        let base = git_line(repo_dir, &["rev-parse", "HEAD"])?;
        let tips = self.worktree_tips(repo_dir, worktree);
        let mut excluded = vec![base];
        excluded.extend(checkpoints(repo_dir, worktree));
        let upstream = ["rev-parse", "-q", "--verify", "refs/remotes/origin/HEAD"];
        if let Some(upstream) = git_line(repo_dir, &upstream) {
            let past_head = commit_count(repo_dir, &tips, &excluded)?;
            excluded.push(upstream);
            if past_head > 0 && commit_count(repo_dir, &tips, &excluded)? == 0 {
                return None;
            }
        }
        Some((excluded, tips))
    }

    /// The run's worktrees as `(path, head sha)`, latest attempt first
    /// (issue #4951). opencode creates them on a detached HEAD and the
    /// builder picks its own branch, so the folder name is what ties a
    /// worktree to its run: `<worktree>`, or a `<worktree>-<slug>`
    /// variant of it. A numbered rerun (`-2`, `-3`) is newer than the
    /// name itself; any other variant is older.
    fn run_worktrees(repo_dir: &std::path::Path, worktree: &str) -> Vec<(PathBuf, String)> {
        let variant = format!("{worktree}-");
        let mut found: Vec<_> = Self::git_worktrees(repo_dir)
            .into_iter()
            .filter_map(|(path, head)| {
                let name = path.file_name()?.to_str()?.to_string();
                let slug = name.strip_prefix(&variant);
                if name != worktree && slug.is_none() {
                    return None;
                }
                let rerun = slug.and_then(|slug| slug.parse::<u32>().ok());
                Some(((rerun, name == worktree, name), path, head))
            })
            .collect();
        found.sort_by(|a, b| b.0.cmp(&a.0));
        found
            .into_iter()
            .map(|(_, path, head)| (path, head))
            .collect()
    }

    /// The commits the run's work sits at (issue #177): the head of
    /// every worktree of the run, plus every `opencode/<worktree>`
    /// branch (and its variants), which outlives a removed worktree. An
    /// empty list is a run whose builder never created a worktree - an
    /// answer with no work at all.
    fn worktree_tips(&self, repo_dir: &std::path::Path, worktree: &str) -> Vec<String> {
        let mut tips: BTreeSet<String> = Self::run_worktrees(repo_dir, worktree)
            .into_iter()
            .map(|(_, head)| head)
            .collect();
        let literal = format!("refs/heads/opencode/{worktree}");
        let variants = format!("refs/heads/opencode/{worktree}-*");
        let output = Command::new("git")
            .args([
                "-C",
                &repo_dir.to_string_lossy(),
                "for-each-ref",
                "--format=%(objectname)",
                &literal,
                &variants,
            ])
            .output();
        if let Ok(output) = output {
            if output.status.success() {
                tips.extend(
                    String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .map(|line| line.trim().to_string()),
                );
            }
        }
        tips.into_iter().collect()
    }

    /// `git worktree list --porcelain`'s blocks, one `(path, head sha)`
    /// pair per worktree, detached or not; an unreadable list is an
    /// empty one - the reader fails open.
    fn git_worktrees(repo_dir: &std::path::Path) -> Vec<(PathBuf, String)> {
        let Ok(output) = Command::new("git")
            .args([
                "-C",
                &repo_dir.to_string_lossy(),
                "worktree",
                "list",
                "--porcelain",
            ])
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        let mut blocks: Vec<(PathBuf, String)> = Vec::new();
        let mut path: Option<PathBuf> = None;
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if let Some(next) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(next.trim()));
            } else if let Some(head) = line.strip_prefix("HEAD ") {
                if let Some(path) = path.take() {
                    blocks.push((path, head.trim().to_string()));
                }
            }
        }
        blocks
    }
}

/// The child's environment (issue #41): the run's identity the agent's
/// `spiral report` needs (`SPIRAL_RUN_ID`, `SPIRAL_MODEL`,
/// `SPIRAL_REPO`), the home (`SPIRAL_HOME`), the marker
/// (`SPIRAL_MARKER`) and the command deadline
/// (`SPIRAL_COMMAND_TIMEOUT_SECONDS`, issue #285); the origin's
/// external issue URL and labels ride as `SPIRAL_ISSUE_URL` and
/// `SPIRAL_ISSUE_LABELS` when the queued event carried them (issue
/// #121) - unset otherwise, never a placeholder. `PATH` gains the
/// binary's directory first, so a `local.toml` `opencode_path` can
/// bring its own tools.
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
        .env("SPIRAL_MARKER", &context.marker)
        // The one-command deadline the guard enforces (issue #285) - so
        // the agent's own `timeout` wraps and the run's contract agree
        // on one number, the factory's.
        .env(
            "SPIRAL_COMMAND_TIMEOUT_SECONDS",
            context.command_deadline_seconds.to_string(),
        );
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
    // The run's base committer pair (issue #291): the identity variant
    // the worktree's local git config cannot spell - a committer
    // distinct from the author rides the env every `git commit` in the
    // worktree reads. Set ahead of the attribution's env (issue #203):
    // the run's explicit authorship policy overrides the base identity
    // where both name the same variable.
    if let Some((name, email)) = &context.identity_committer {
        cmd.env("GIT_COMMITTER_NAME", name)
            .env("GIT_COMMITTER_EMAIL", email);
    }
    // The commit attribution (issue #203): the identity env one
    // `git commit` in the worktree reads - the author the policy
    // resolved, the optional committer pair (unset keeps the
    // machine's own git config as the committer) and the optional
    // co-authored-by trailer the builder appends to its messages.
    // None rides nothing: the pre-#203 shape, exactly.
    if let Some(env) = &context.attribution {
        cmd.env("GIT_AUTHOR_NAME", &env.author_name)
            .env("GIT_AUTHOR_EMAIL", &env.author_email);
        if let (Some(name), Some(email)) = (&env.committer_name, &env.committer_email) {
            cmd.env("GIT_COMMITTER_NAME", name)
                .env("GIT_COMMITTER_EMAIL", email);
        }
        if let Some(trailer) = &env.trailer {
            cmd.env("SPIRAL_ATTRIBUTION_TRAILER", trailer);
        }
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

/// The identity write the edge performs (issue #291): `git config
/// --local user.name`/`user.email` on the checkout - the pair every
/// worktree of that checkout's commits reads, the author pair, and the
/// committer's too wherever the block names no distinct committer
/// (a distinct committer rides the child's `GIT_COMMITTER_*` env off
/// the [`BuilderContext`]). Both keys before the builder spawns; the
/// first failure is the caller's denial - never a half-set identity.
fn write_local_identity(
    repo_dir: &std::path::Path,
    identity: &spiral_core::git_identity::GitIdentity,
) -> Result<(), String> {
    for (key, value) in [
        ("user.name", identity.author_name.as_str()),
        ("user.email", identity.author_email.as_str()),
    ] {
        let outcome = Command::new("git")
            .args([
                "-C",
                &repo_dir.to_string_lossy(),
                "config",
                "--local",
                key,
                value,
            ])
            .output()
            .map_err(|e| format!("git config --local {key} spawned not: {e}"))?;
        if !outcome.status.success() {
            return Err(format!(
                "git config --local {key} failed ({}): {}",
                outcome.status,
                String::from_utf8_lossy(&outcome.stderr).trim()
            ));
        }
    }
    Ok(())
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

/// End what is left of a finished builder's own process group: TERM, a
/// grace, KILL. Only that group, which this process created: a helper
/// that detached into a group of its own (a shared agent server) is not
/// provably the run's and is left alone. An empty group is not signalled
/// again.
fn reclaim_group(group: u32) {
    #[cfg(unix)]
    {
        let signal = |signal: &str| {
            Command::new("kill")
                .arg(signal)
                .arg(format!("-{group}"))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        };
        if !signal("-TERM") {
            return;
        }
        let asked = std::time::Instant::now();
        while asked.elapsed() < STOP_GRACE {
            std::thread::sleep(Duration::from_millis(100));
            if !signal("-0") {
                return;
            }
        }
        signal("-KILL");
    }
    #[cfg(not(unix))]
    {
        let _ = group;
    }
}

/// The processes a stop must reach, as far as they have been seen: the
/// child's descendants, and the process groups it and they lead or join.
/// A member that was reparented away stays reachable through its group.
#[cfg(unix)]
struct Tree {
    pids: BTreeSet<u32>,
    groups: BTreeSet<u32>,
    /// `(pid, group)` of the members running at the last look; `None`
    /// until the process table was read.
    live: Option<Vec<(u32, u32)>>,
}

#[cfg(unix)]
impl Tree {
    fn of(root: u32) -> Self {
        Self {
            pids: BTreeSet::from([root]),
            // The builder child leads its own group.
            groups: BTreeSet::from([root]),
            live: None,
        }
    }

    /// Take in what the process table shows now and answer who is still
    /// running (a zombie has exited). `None` when the table is
    /// unreadable, which proves nothing.
    fn living(&mut self) -> Option<Vec<u32>> {
        let table = Command::new("ps")
            .args(["-A", "-o", "pid=,ppid=,pgid=,stat="])
            .output()
            .ok()
            .filter(|output| output.status.success())?;
        let rows: Vec<(u32, u32, u32, bool)> = String::from_utf8_lossy(&table.stdout)
            .lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let pid = fields.next()?.parse().ok()?;
                let parent = fields.next()?.parse().ok()?;
                let group = fields.next()?.parse().ok()?;
                Some((pid, parent, group, fields.next()?.starts_with('Z')))
            })
            .collect();
        let own = rows
            .iter()
            .find(|row| row.0 == std::process::id())
            .map(|row| row.2);
        loop {
            let mut grew = false;
            for &(pid, parent, group, _) in &rows {
                if self.pids.contains(&parent) || self.groups.contains(&group) {
                    grew |= self.pids.insert(pid);
                }
                // Never this process's own group.
                if self.pids.contains(&pid) && Some(group) != own && group > 1 {
                    grew |= self.groups.insert(group);
                }
            }
            if !grew {
                break;
            }
        }
        let live: Vec<(u32, u32)> = rows
            .iter()
            .filter(|row| !row.3 && self.pids.contains(&row.0))
            .map(|row| (row.0, row.2))
            .collect();
        self.live = Some(live.clone());
        Some(live.into_iter().map(|(pid, _)| pid).collect())
    }

    /// Signal what still runs: a dead id is never signalled, since the
    /// system may hand it to someone else.
    fn signal(&self, term: bool) {
        let Some(live) = &self.live else {
            // No table to go by: the child's own group, at least.
            for &group in &self.groups {
                kill_group(group, term);
            }
            return;
        };
        let groups: BTreeSet<u32> = live
            .iter()
            .map(|&(_, group)| group)
            .filter(|group| self.groups.contains(group))
            .collect();
        for &group in &groups {
            kill_group(group, term);
        }
        for &(pid, group) in live {
            if !groups.contains(&group) {
                kill_group(pid, term);
            }
        }
    }
}

/// Stop the child and everything below it (issue #4678). The builder
/// spawns helpers in process groups of their own, so the tree is listed
/// while it is still connected, then each member and group is signalled:
/// TERM, a grace, KILL. `true` only when the child was reaped and nothing
/// listed or in a listed group survives.
#[cfg(unix)]
pub(crate) fn stop_tree(root: u32, reaped: &mut dyn FnMut() -> std::io::Result<bool>) -> bool {
    stop_tree_reporting(root, reaped).0
}

/// [`stop_tree`], naming what still ran at the last look.
#[cfg(unix)]
fn stop_tree_reporting(
    root: u32,
    reaped: &mut dyn FnMut() -> std::io::Result<bool>,
) -> (bool, Vec<u32>) {
    let mut tree = Tree::of(root);
    let listed = tree.living().is_some();
    let mut gone = false;
    for term in [true, false] {
        tree.signal(term);
        let asked = std::time::Instant::now();
        while asked.elapsed() < STOP_GRACE && !gone {
            std::thread::sleep(Duration::from_millis(100));
            let exited = matches!(reaped(), Ok(true));
            // Members started since the last look join the kill.
            gone = tree.living().is_some_and(|live| live.is_empty()) && exited;
        }
        if gone {
            break;
        }
    }
    let left = tree.live.iter().flatten().map(|&(pid, _)| pid).collect();
    (listed && gone, left)
}

#[cfg(not(unix))]
pub(crate) fn stop_tree(_root: u32, _reaped: &mut dyn FnMut() -> std::io::Result<bool>) -> bool {
    false
}

#[cfg(not(unix))]
fn stop_tree_reporting(
    _root: u32,
    _reaped: &mut dyn FnMut() -> std::io::Result<bool>,
) -> (bool, Vec<u32>) {
    (false, Vec::new())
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

/// The most one child pipe contributes to the capture (issue #255's
/// run-infra hardening): the reader keeps this many *trailing* bytes -
/// the answer and the error tail live at the end of a stream, the same
/// tail-read shape as the serve log tails - instead of reading to the
/// end unbounded. A transcript longer than this was already not a
/// usable answer; the cap only stops it from costing memory too.
const CHILD_OUTPUT_CAP: usize = 1024 * 1024;

/// Read `pipe` to the end, keeping at most `cap` trailing bytes. The
/// window slides half a cap at a time once the buffer is full, so the
/// copying stays amortised-O(1) per byte even for a child writing
/// gigabytes - no quadratic drain per chunk.
fn read_capped<R: std::io::Read>(mut pipe: R, cap: usize) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                tail.extend_from_slice(&chunk[..n]);
                if tail.len() >= cap + cap / 2 {
                    let keep_from = tail.len() - cap;
                    tail.drain(..keep_from);
                }
            }
            Err(_) => break,
        }
    }
    if tail.len() > cap {
        let keep_from = tail.len() - cap;
        tail.drain(..keep_from);
    }
    tail
}

/// Wait for the child, kill it at `timeout_s`, and read the answer.
fn run_child(mut child: std::process::Child, timeout_s: u64) -> Result<String, AgentError> {
    let stdout_pipe = child.stdout.take().expect("stdout is piped");
    let stderr_pipe = child.stderr.take().expect("stderr is piped");
    // The stream is drained from its own thread - an answer longer than
    // the pipe would otherwise block the wait loop - but the capture
    // itself is bounded (issue #255's run-infra hardening): the reader
    // keeps at most [`CHILD_OUTPUT_CAP`] trailing bytes per pipe instead
    // of the previous read-to-end, so a runaway child writing gigabytes
    // cannot balloon the memory while the wait loop runs.
    let stdout_reader = std::thread::spawn(move || read_capped(stdout_pipe, CHILD_OUTPUT_CAP));
    let stderr_reader = std::thread::spawn(move || read_capped(stderr_pipe, CHILD_OUTPUT_CAP));
    let timeout = Duration::from_secs(timeout_s);
    let finished = wait_for(
        timeout,
        &mut || child.try_wait().map(|status| status.is_some()),
        // The shipped path drives the wall clock; the fake never gets
        // here in tests (no test spawns a process).
        &mut WallClock::new(),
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
/// not parse - a broken local.toml falls back to the default binary the
/// same as a missing one.
fn opencode_path_from_local_toml(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    // A local.toml is a TOML *document* (a table with keys), not a single
    // standalone value: `text.parse::<toml::Value>()` treats the input as a
    // bare value and fails on the first key (`unexpected content`),
    // silently disabling the custom opencode_path ever since the toml 0.9
    // bump (`toml::from_str::<toml::Value>` parses the document - issue
    // #145's test found it).
    let value: toml::Value = toml::from_str(&text).ok()?;
    value
        .get("opencode_path")
        .and_then(|entry| entry.as_str())
        .map(str::to_string)
}

/// A completed builder call, recorded by [`FakeAgentRunner`] (issue
/// #41): the context the loop set, the prompt the loop rendered, and
/// the arguments of the call - a test's evidence of what would have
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
    /// The resolved reasoning effort the step ran at (issue #213),
    /// `None` when none was - the record of what the harness would
    /// have been sent.
    pub effort: Option<String>,
    /// The resolved advisor model the step named (issue #213), `None`
    /// when none was.
    pub advisor: Option<String>,
}

/// The in-memory [`AgentRunner`] (ADR-0001 D2): the tests' fake. Answers
/// are configured per model, with a fallthrough answer for models never
/// configured; errors likewise. Every call is counted, so a test can
/// assert which model was invoked how often.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FakeAgentRunner {
    cli: Option<CliInfo>,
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
    /// The summary `worktree_diff_summary` answers with (issue #180);
    /// `None` is the unreadable diff the gate fails open on.
    diff_summary: Option<DiffSummary>,
    /// The rows `worktree_numstat` answers with (issue #243); `None`
    /// is the unreadable diff the gate fails open on.
    numstat: Option<Vec<spiral_core::diff_guard::ChangeRow>>,
    /// The commits `worktree_commit_authors` answers with (issue #203);
    /// `None` is the unreadable worktree the step fails open on.
    worktree_authors: Option<Vec<spiral_core::commit_attribution::CommitAuthor>>,
    /// The per-model kill evidence (`terminating_signal`, `terminator`)
    /// the exit record carries (issue #217): the signal-death shape -
    /// code `-1`, a signal, a terminator - a limit kill's `124`
    /// sibling. Unconfigured models carry none.
    build_kills: std::collections::BTreeMap<String, (Option<i32>, Option<String>)>,
    /// The directory `worktree_path` answers with (issue #217): the
    /// worktree checkout the status-file read lands in; `None` is the
    /// unreadable worktree the read fails open on.
    worktree_dir: Option<std::path::PathBuf>,
    /// The per-worktree directories `worktree_path` answers with
    /// (issue #160): a named worktree reads its own directory, so one
    /// fake can carry a pausing worktree and a finishing one. The map
    /// is consulted first; a name it does not carry falls through to
    /// [`Self::worktree_dir`].
    worktree_dirs: std::collections::BTreeMap<String, std::path::PathBuf>,
    /// The per-model attempt transcripts (issue #158): text the
    /// `run_build` appends to the attempt's transcript file (under
    /// [`Self::runs_dir`], the name the context carries) and answers
    /// with as the exit's `log` path - the file the runner's quota
    /// probe reads its bounded tail from. Unconfigured models (and
    /// every test before the feature) keep the inert `"fake-run.log"`
    /// path the probe fails open on.
    attempt_logs: std::collections::BTreeMap<String, String>,
    /// The directory the attempt transcripts land in (issue #158);
    /// `None` keeps the fake's inert log path.
    runs_dir: Option<std::path::PathBuf>,
    /// The git identities the [`AgentRunner::write_worktree_identity`]
    /// edge (issue #291) recorded, in call order - the resolved spell
    /// the runner handed the edge. Empty when no run wrote one.
    identity_writes: std::cell::RefCell<Vec<spiral_core::git_identity::GitIdentity>>,
    /// Whether an identity write was recorded before the current
    /// builder call (issue #291): the order guard - the config write
    /// rides ahead of the builder spawn, never behind.
    identity_write_led_build: std::cell::Cell<bool>,
    /// Whether the identity edge answers with a failure (issue #291):
    /// the broken machine config write, the run must deny fail-closed,
    /// never commit under an ambient stranger.
    identity_write_fails: std::cell::Cell<bool>,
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

    /// The CLI [`AgentRunner::cli_info`] answers (issue #5060).
    pub fn with_cli(mut self, cli: CliInfo) -> Self {
        self.cli = Some(cli);
        self
    }

    /// Configure the identity edge (issue #291) to fail: the broken
    /// `git config --local` write, the run deny path's sibling shape.
    pub fn with_failing_identity_write(self) -> Self {
        self.identity_write_fails.set(true);
        self
    }

    /// The identities the write edge recorded, in call order (issue
    /// #291).
    pub fn identity_writes(&self) -> Vec<spiral_core::git_identity::GitIdentity> {
        self.identity_writes.borrow().clone()
    }

    /// Whether an identity write preceded the builder's first call
    /// (issue #291): the order guard.
    pub fn identity_write_led_build(&self) -> bool {
        self.identity_write_led_build.get()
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
    /// `None` - the unreadable worktree the gate fails open on.
    pub fn with_worktree_commits(mut self, count: u64) -> Self {
        self.worktree_commits = Some(count);
        self
    }

    /// Configure the kill evidence of one model (issue #217): the
    /// signal-death shape of an attempt's end - a code `-1`, the
    /// terminating signal and the terminator (`"runner"` or
    /// `"external"`). `124` via [`Self::with_build_exit`] simulates
    /// the limit kill.
    pub fn with_build_kill(mut self, model: &str, signal: i32, terminator: &str) -> Self {
        self.build_kills
            .insert(model.into(), (Some(signal), Some(terminator.into())));
        self
    }

    /// Configure the directory `worktree_path` answers (issue #217):
    /// the worktree checkout the status-file read reads.
    pub fn with_worktree_path(mut self, path: &std::path::Path) -> Self {
        self.worktree_dir = Some(path.to_path_buf());
        self
    }

    /// Configure the directory one named worktree's status-file read
    /// answers with (issue #160): the pause mark is a worktree's own,
    /// so one fake can carry the pausing worktree and - in a later
    /// run - the finishing one. The per-worktree map outranks the
    /// global [`Self::with_worktree_path`].
    pub fn with_worktree_mark_dir(mut self, worktree: &str, path: &std::path::Path) -> Self {
        self.worktree_dirs
            .insert(worktree.to_string(), path.to_path_buf());
        self
    }

    /// Configure what `worktree_diff_summary` answers (issue #180):
    /// the measured five-count `DiffSummary` the anti-churn gate's
    /// `classify` reads. The default (unset) is `None` - the
    /// unreadable diff the gate fails open on.
    pub fn with_diff_summary(mut self, summary: DiffSummary) -> Self {
        self.diff_summary = Some(summary);
        self
    }

    /// Configure what `worktree_numstat` answers (issue #243): the
    /// measured per-path rows the diff-size guardrail's `assess`
    /// reads. The default (unset) is `None` - the unreadable diff the
    /// gate fails open on.
    pub fn with_numstat(mut self, rows: Vec<spiral_core::diff_guard::ChangeRow>) -> Self {
        self.numstat = Some(rows);
        self
    }

    /// Configure what `worktree_commit_authors` answers (issue #203):
    /// the observed commit identities the attribution's `verify` reads.
    /// The default (unset) is `None` - the unreadable worktree the
    /// step fails open on. An empty vec is the no-commits worktree.
    pub fn with_commit_authors(
        mut self,
        authors: Vec<spiral_core::commit_attribution::CommitAuthor>,
    ) -> Self {
        self.worktree_authors = Some(authors);
        self
    }
    /// Configure the per-attempt transcript of one model (issue #158):
    /// the text `run_build` appends to the attempt's transcript and
    /// answers with as the exit's `log` path - a model whose exit is
    /// non-zero and whose transcript names a quota makes the runner's
    /// probe see it, exactly the production shape.
    pub fn with_attempt_transcript(mut self, model: &str, text: &str) -> Self {
        self.attempt_logs.insert(model.into(), text.into());
        self
    }

    /// Configure the directory the attempt transcripts land in (issue
    /// #158). Unset, the transcripts with [`Self::with_attempt_transcript`]
    /// have nowhere to land and the exit keeps the inert log path.
    pub fn with_runs_dir(mut self, path: &std::path::Path) -> Self {
        self.runs_dir = Some(path.to_path_buf());
        self
    }
}

impl AgentRunner for FakeAgentRunner {
    fn cli_info(&self) -> Option<CliInfo> {
        self.cli.clone()
    }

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

    fn write_worktree_identity(
        &self,
        _repo_dir: &std::path::Path,
        identity: &spiral_core::git_identity::GitIdentity,
    ) -> Result<(), String> {
        // The failure knob (issue #291): the broken `git config
        // --local` the real edge reports, the run's deny shape.
        if self.identity_write_fails.get() {
            return Err(
                "git config --local user.name failed: the fake's broken config".to_string(),
            );
        }
        self.identity_writes.borrow_mut().push(identity.clone());
        Ok(())
    }

    fn run_build(
        &self,
        repo_dir: &std::path::Path,
        worktree: &str,
        model: &str,
        prompt: &str,
        timeout_s: u64,
        tuning: StepTuning<'_>,
    ) -> Result<AgentExit, AgentError> {
        *self.last_attestation.borrow_mut() = None;
        let StepTuning { effort, advisor } = tuning;
        self.build_calls.set(self.build_calls.get() + 1);
        // The order guard (issue #291): an identity already written
        // when the builder's first attempt rides means the config
        // write led the spawn.
        if !self.identity_writes.borrow().is_empty() {
            self.identity_write_led_build.set(true);
        }
        let context = self.pending_context.borrow_mut().take().unwrap_or_default();
        let (perm_mode, grant, grant_style) = context_launch_plan(&context)
            .map_err(|e| AgentError::Spawn(format!("launch aborted: {e}")))?;
        let context_log = context.log.clone();
        self.builder_calls.borrow_mut().push(BuilderCall {
            context: context.clone(),
            model: model.into(),
            prompt: prompt.into(),
            repo_dir: repo_dir.to_string_lossy().into_owned(),
            worktree: worktree.into(),
            timeout_s,
            // The resolved step tuning (issue #213), recorded verbatim -
            // the evidence of what the harness would have been sent.
            effort: effort.map(str::to_string),
            advisor: advisor.map(str::to_string),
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
        // The attempt transcript (issue #158): a model configured with
        // one appends its text to the transcript file under the
        // configured runs dir - the same shape the production agent
        // writes (`<home>/runs/<log>`, attempts appended) - and the
        // exit's `log` carries the file's path, what the runner's
        // quota probe reads its bounded tail from. A write that
        // cannot land (or a model with nothing configured) keeps the
        // inert path: fail-open, the probe reads nothing.
        let mut log: String = "fake-run.log".into();
        if let (Some(dir), Some(text)) = (self.runs_dir.as_ref(), self.attempt_logs.get(model)) {
            let name = if context_log.is_empty() {
                format!("fake-{model}.log")
            } else {
                context_log
            };
            let path = dir.join(name);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let written = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut file| std::io::Write::write_all(&mut file, text.as_bytes()));
            if written.is_ok() {
                log = path.to_string_lossy().into_owned();
            }
        }
        let code = self.build_exits.get(model).copied().unwrap_or(0);
        let (terminating_signal, terminator) =
            self.build_kills.get(model).cloned().unwrap_or((None, None));
        Ok(AgentExit {
            code,
            session: (code == 0).then(|| format!("ses_fake-{model}")),
            log,
            duration_s: 0.0,
            terminating_signal,
            terminator,
        })
    }

    fn worktree_commit_count(&self, _repo_dir: &std::path::Path, _worktree: &str) -> Option<u64> {
        self.worktree_commits
    }

    fn worktree_commit_authors(
        &self,
        _repo_dir: &std::path::Path,
        _worktree: &str,
    ) -> Option<Vec<spiral_core::commit_attribution::CommitAuthor>> {
        self.worktree_authors.clone()
    }

    fn worktree_path(
        &self,
        _repo_dir: &std::path::Path,
        worktree: &str,
    ) -> Option<std::path::PathBuf> {
        self.worktree_dirs
            .get(worktree)
            .cloned()
            .or_else(|| self.worktree_dir.clone())
    }

    fn worktree_diff_summary(
        &self,
        _repo_dir: &std::path::Path,
        _worktree: &str,
    ) -> Option<DiffSummary> {
        self.diff_summary
    }

    fn worktree_numstat(
        &self,
        _repo_dir: &std::path::Path,
        _worktree: &str,
    ) -> Option<Vec<spiral_core::diff_guard::ChangeRow>> {
        self.numstat.clone()
    }
}

// ----------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::runner::DEFAULT_MARKER;

    /// A helper reparented away but still in the child's group is waited
    /// for and killed, not forgotten.
    #[cfg(unix)]
    #[test]
    fn a_reparented_group_member_is_killed_by_a_stop() {
        use std::io::BufRead;
        use std::os::unix::process::CommandExt;
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("( sh -c 'trap \"\" TERM; exec sleep 60' >/dev/null & echo $! ); exec sleep 60")
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .expect("spawns");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().expect("piped"))
            .read_line(&mut line)
            .expect("the helper's pid");
        let helper: u32 = line.trim().parse().expect("a pid");
        // Let the helper set its trap.
        std::thread::sleep(Duration::from_millis(300));
        let root = child.id();
        assert!(stop_tree(root, &mut || child
            .try_wait()
            .map(|s| s.is_some())));
        let stat = Command::new("ps")
            .args(["-o", "stat=", "-p", &helper.to_string()])
            .output()
            .expect("ps runs");
        let stat = String::from_utf8_lossy(&stat.stdout);
        assert!(
            stat.trim().is_empty() || stat.trim().starts_with('Z'),
            "the helper survived: {stat}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn model_turns_reads_every_page_of_this_attempt() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("a directory");
        let binary = dir.path().join("opencode");
        let page = |at: u64, next: &str| {
            format!(
                r#"{{"data":[{{"type":"assistant","time":{{"created":{at}}},"tokens":{{"output":{at}}}}}],"cursor":{{"next":"{next}"}}}}"#
            )
        };
        let script = format!(
            "#!/bin/sh\ncase \"$3\" in\n*cursor=two*) echo '{}';;\n\
             *cursor=one*) echo '{}';;\n*) echo '{}';;\nesac\n",
            page(10, "three"),
            page(200, "two"),
            page(300, "one"),
        );
        std::fs::write(&binary, script).expect("the script");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
            .expect("executable");
        let runner = OpenCodeRunner::with_binary(binary.to_string_lossy());
        // The page that reaches back past the start ends the walk.
        let turns = runner.model_turns("ses_1", 100).expect("the transcript");
        let outputs: Vec<u64> = turns.iter().map(|turn| turn.usage.output).collect();
        assert_eq!(outputs, [300, 200]);
        // A transcript that never ends is given up on.
        std::fs::write(&binary, format!("#!/bin/sh\necho '{}'\n", page(300, "on")))
            .expect("the script");
        let endless = runner.model_turns("ses_1", 100);
        assert!(endless.is_err_and(|why| why.contains("50 pages")));
    }

    /// The context the env assertions share.
    fn context(url: Option<String>, labels: &[&str]) -> BuilderContext {
        BuilderContext {
            mock_keychain_rule: false,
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
            attribution: None,
            identity_committer: None,
            command_deadline_seconds: 300,
            stop: None,
            resume_session: None,
            process_record: None,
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

    /// The attribution env (issue #203): the context's resolved
    /// `CommitEnv` rides as `GIT_AUTHOR_*`, the committer pair only
    /// when the policy named one, the trailer only in trailer mode.
    /// `None` rides nothing - the pre-#203 child env, exactly.
    #[test]
    fn env_carries_the_attribution_identity_when_resolved() {
        let mut context = context(None, &[]);
        context.attribution = Some(spiral_core::commit_attribution::CommitEnv {
            author_name: "Ada Lovelace".into(),
            author_email: "ada@example.com".into(),
            committer_name: Some("OpenCode Builder".into()),
            committer_email: Some("builder@spiral.local".into()),
            trailer: None,
        });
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
            envs.get("GIT_AUTHOR_NAME").map(String::as_str),
            Some("Ada Lovelace")
        );
        assert_eq!(
            envs.get("GIT_AUTHOR_EMAIL").map(String::as_str),
            Some("ada@example.com")
        );
        assert_eq!(
            envs.get("GIT_COMMITTER_NAME").map(String::as_str),
            Some("OpenCode Builder")
        );
        assert_eq!(
            envs.get("GIT_COMMITTER_EMAIL").map(String::as_str),
            Some("builder@spiral.local")
        );
        assert_eq!(envs.get("SPIRAL_ATTRIBUTION_TRAILER"), None);
    }

    /// No attribution resolved: no git identity env at all (issue
    /// #203) - the unset vars are the machine-config fallback, and the
    /// trailer var is never a placeholder.
    #[test]
    fn env_leaves_the_identity_unset_without_a_resolution() {
        {
            let no_attribution = context(None, &[]);
            let mut cmd = Command::new("opencode");
            builder_env(
                &mut cmd,
                "m",
                "opencode",
                &no_attribution,
                std::path::Path::new("/home"),
            );
            for key in [
                "GIT_AUTHOR_NAME",
                "GIT_AUTHOR_EMAIL",
                "GIT_COMMITTER_NAME",
                "GIT_COMMITTER_EMAIL",
                "SPIRAL_ATTRIBUTION_TRAILER",
            ] {
                assert!(
                    !cmd.get_envs()
                        .any(|(name, _)| name.to_string_lossy() == key),
                    "{key} was set"
                );
            }
        }
        // The trailer alone, no committer pair: still carried.
        {
            let mut trailer_only = context(None, &[]);
            trailer_only.attribution = Some(spiral_core::commit_attribution::CommitEnv {
                author_name: "Ada Lovelace".into(),
                author_email: "ada@example.com".into(),
                committer_name: None,
                committer_email: None,
                trailer: Some("Co-authored-by: Ada Lovelace <ada@example.com>".into()),
            });
            let mut cmd = Command::new("opencode");
            builder_env(
                &mut cmd,
                "m",
                "opencode",
                &trailer_only,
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
            assert_eq!(envs.get("GIT_COMMITTER_NAME"), None);
            assert_eq!(
                envs.get("SPIRAL_ATTRIBUTION_TRAILER").map(String::as_str),
                Some("Co-authored-by: Ada Lovelace <ada@example.com>")
            );
        }
    }

    // ------------------------------------------------ the empty-run
    // -------------------------------------------- gate's git read (#177)

    /// A throwaway git repo under the test's temp dir, its identity
    /// set and one base commit on `master` - the checkout the runner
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

    /// A worktree named `<name>` on branch `opencode/<name>` at the
    /// checkout's HEAD, the layout older opencode builds made.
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

    /// An attempted but empty worktree branch counts zero - the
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

    /// opencode 2.6.7 creates the worktree on a detached HEAD, and the
    /// builder branches as it likes: the run's work is found by the
    /// worktree's name, and a numbered rerun is the latest attempt
    /// (issue #4951).
    #[test]
    fn worktree_reads_find_a_detached_worktree_and_its_rerun() {
        let repo = git_repo("detached");
        let name = "issue-41-251213120004";
        let runner = OpenCodeRunner::with_binary("opencode");
        let git = |dir: &std::path::Path, args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .expect("git runs");
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let add = |name: &str| {
            let dir = repo.join("wt").join(name);
            git(
                &repo,
                &["worktree", "add", "--detach", &dir.to_string_lossy()],
            );
            dir
        };

        let first = add(name);
        assert_eq!(runner.worktree_commit_count(&repo, name), Some(0));
        commit_in_worktree(&repo, name);
        assert_eq!(runner.worktree_commit_count(&repo, name), Some(1));
        assert_eq!(
            runner.worktree_head_sha(&repo, name),
            Some(git(&first, &["rev-parse", "HEAD"]))
        );
        git(&first, &["checkout", "-q", "-b", "agent/issue-41"]);
        assert_eq!(runner.worktree_commit_count(&repo, name), Some(1));

        let rerun = add(&format!("{name}-2"));
        assert_eq!(
            runner
                .worktree_path(&repo, name)
                .and_then(|path| path.canonicalize().ok()),
            rerun.canonicalize().ok()
        );
        assert_eq!(runner.worktree_commit_count(&repo, name), Some(1));
    }

    /// Upstream commits a run rebased onto are not its work, and a run
    /// whose commits are all upstream is unmeasured, not empty.
    #[test]
    fn worktree_reads_leave_out_the_remote_default_branch() {
        let repo = git_repo("upstream");
        let name = "issue-41-251213120005";
        let runner = OpenCodeRunner::with_binary("opencode");
        let git = |args: &[&str]| assert!(git_line(&repo, args).is_some(), "git {args:?}");
        git(&["checkout", "-q", "-b", "upstream"]);
        std::fs::write(repo.join("theirs.txt"), "theirs\n").expect("the file");
        git(&["add", "theirs.txt"]);
        git(&["commit", "-q", "-m", "theirs"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        git(&["checkout", "-q", "master"]);
        add_worktree(&repo, name);
        let dir = repo.join("wt").join(name);
        let inside = |args: &[&str]| assert!(git_line(&dir, args).is_some(), "git {args:?}");
        inside(&["reset", "-q", "--hard", "origin/main"]);
        assert_eq!(runner.worktree_commit_count(&repo, name), None);

        commit_in_worktree(&repo, name);
        assert_eq!(runner.worktree_commit_count(&repo, name), Some(1));
        let summary = runner.worktree_diff_summary(&repo, name).expect("a diff");
        assert_eq!(summary.files_changed, 1);
        let rows = runner.worktree_numstat(&repo, name).expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "ship.txt");
    }

    /// A builder whose binary does nothing: an attempt that only takes
    /// its checkpoint.
    #[cfg(unix)]
    fn attempt(repo: &std::path::Path, name: &str) {
        let builder = OpenCodeRunner {
            home: Some(repo.join(".git/spiral-home")),
            ..OpenCodeRunner::with_binary("true")
        };
        builder.set_builder_context(BuilderContext {
            log: "attempt.log".into(),
            ..BuilderContext::default()
        });
        let tuning = StepTuning {
            effort: None,
            advisor: None,
        };
        builder
            .run_build(repo, name, "", "prompt", 30, tuning)
            .expect("the build");
    }

    /// The run's worktree, filled, with one commit of its own.
    fn work_in_worktree(repo: &std::path::Path, name: &str) {
        add_worktree(repo, name);
        // `add_worktree` checks nothing out: fill the tree first.
        let inside = repo.join("wt").join(name);
        assert!(git_line(&inside, &["reset", "-q", "--hard"]).is_some());
        commit_in_worktree(repo, name);
    }

    /// A branch switch in the checkout mid-run does not move where the
    /// run is measured from (issue #5293).
    #[cfg(unix)]
    #[test]
    fn worktree_reads_keep_the_start_checkpoint_across_a_branch_switch() {
        let repo = git_repo("switch");
        let name = "issue-41-251213120006";
        let git = |args: &[&str]| assert!(git_line(&repo, args).is_some(), "git {args:?}");
        git(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.join("before.txt"), "before\n").expect("the file");
        git(&["add", "before.txt"]);
        git(&["commit", "-q", "-m", "before the run"]);

        attempt(&repo, name);
        work_in_worktree(&repo, name);
        git(&["checkout", "-q", "master"]);

        // A new runner: the checkpoint outlives the one that took it.
        let runner = OpenCodeRunner::with_binary("opencode");
        assert_eq!(runner.worktree_commit_count(&repo, name), Some(1));
        let authors = runner.worktree_commit_authors(&repo, name);
        assert_eq!(authors.expect("authors").len(), 1);
        let rows = runner.worktree_numstat(&repo, name).expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "ship.txt");
    }

    /// A retry with the run's own branch checked out does not take that
    /// HEAD as a checkpoint: the work still counts afterwards.
    #[cfg(unix)]
    #[test]
    fn worktree_reads_keep_the_work_after_a_retry_on_the_run_branch() {
        let repo = git_repo("retry");
        let name = "issue-41-251213120007";
        let git = |args: &[&str]| assert!(git_line(&repo, args).is_some(), "git {args:?}");
        attempt(&repo, name);
        work_in_worktree(&repo, name);
        git(&["checkout", "-q", "--detach", &format!("opencode/{name}")]);
        attempt(&repo, name);
        git(&["checkout", "-q", "master"]);

        let runner = OpenCodeRunner::with_binary("opencode");
        assert_eq!(runner.worktree_commit_count(&repo, name), Some(1));
    }

    /// A checkpoint with no history in common with the run does not turn
    /// the diff reads off.
    #[cfg(unix)]
    #[test]
    fn worktree_reads_measure_past_an_unrelated_checkpoint() {
        let repo = git_repo("orphan");
        let name = "issue-41-251213120008";
        let git = |args: &[&str]| assert!(git_line(&repo, args).is_some(), "git {args:?}");
        git(&["checkout", "-q", "--orphan", "pages"]);
        git(&["commit", "-q", "-m", "unrelated"]);
        attempt(&repo, name);
        git(&["checkout", "-q", "master"]);
        work_in_worktree(&repo, name);

        let runner = OpenCodeRunner::with_binary("opencode");
        let summary = runner.worktree_diff_summary(&repo, name).expect("a diff");
        assert_eq!(summary.files_changed, 1);
        let rows = runner.worktree_numstat(&repo, name).expect("rows");
        assert_eq!(rows.len(), 1);
    }

    /// No worktree at all - the builder never created one - is
    /// a measured zero, not an unreadable run (issue #177).
    #[test]
    fn worktree_commit_count_answers_zero_without_any_branch() {
        let repo = git_repo("no-branch");
        let count = OpenCodeRunner::with_binary("opencode")
            .worktree_commit_count(&repo, "issue-41-251213120003");
        assert_eq!(count, Some(0));
    }

    // --------------------------------------------------- attribution
    // ----------------------------------------- the git read (#203)

    /// One commit on the worktree branch, with git identity env vars -
    /// the env the attribution step applies (issue #203). The env vars
    /// override the repo's configured identity: the author reads the
    /// env, the committer falls back to the configured `user.*` when
    /// only the author pair is set.
    fn commit_in_worktree_with_env(repo: &std::path::Path, name: &str, envs: &[(&str, &str)]) {
        let dir = repo.join("wt").join(name);
        std::fs::create_dir_all(&dir).expect("the worktree checkout");
        std::fs::write(dir.join("ship.txt"), format!("attributed {name}")).expect("the file");
        let mut cmd = Command::new("git");
        cmd.args(["add", "."]).current_dir(&dir);
        for (key, value) in envs {
            cmd.env(key, value);
        }
        let output = cmd.output().expect("git add runs");
        assert!(
            output.status.success(),
            "git add: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut cmd = Command::new("git");
        cmd.args(["commit", "-q", "-m", "the attributed work"])
            .current_dir(&dir);
        for (key, value) in envs {
            cmd.env(key, value);
        }
        let output = cmd.output().expect("git commit runs");
        assert!(
            output.status.success(),
            "git commit: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The raw git metadata reads exactly what the env applied (issue
    /// #203): the author pair set to the owner - the author rides the
    /// env, the committer stays the machine's own git config. The
    /// mechanic the owner-author mode rests on, proven against real
    /// git.
    #[test]
    fn worktree_commit_authors_read_the_env_applied_metadata() {
        let repo = git_repo("attribution-env");
        add_worktree(&repo, "issue-203-251216000000");
        commit_in_worktree_with_env(
            &repo,
            "issue-203-251216000000",
            &[
                ("GIT_AUTHOR_NAME", "Ada Lovelace"),
                ("GIT_AUTHOR_EMAIL", "ada@example.com"),
            ],
        );
        let authors = OpenCodeRunner::with_binary("opencode")
            .worktree_commit_authors(&repo, "issue-203-251216000000")
            .expect("the read");
        assert_eq!(authors.len(), 1);
        assert_eq!(authors[0].author_name, "Ada Lovelace");
        assert_eq!(authors[0].author_email, "ada@example.com");
        // The committer: no committer env set, the machine's own.
        assert_eq!(authors[0].committer_email, "test@spiral.local");
    }

    /// A full identity pair (the policy's agent as committer) reads
    /// through the same raw metadata (issue #203), and the branch walk
    /// reads no worktree as the empty list - the shape verify's
    /// trivial pass takes.
    #[test]
    fn worktree_commit_authors_read_both_identities_and_the_empty_worktree() {
        let repo = git_repo("attribution-both");
        add_worktree(&repo, "issue-203-251216000001");
        commit_in_worktree_with_env(
            &repo,
            "issue-203-251216000001",
            &[
                ("GIT_AUTHOR_NAME", "Ada Lovelace"),
                ("GIT_AUTHOR_EMAIL", "ada@example.com"),
                ("GIT_COMMITTER_NAME", "OpenCode Builder"),
                ("GIT_COMMITTER_EMAIL", "builder@spiral.local"),
            ],
        );
        let authors = OpenCodeRunner::with_binary("opencode")
            .worktree_commit_authors(&repo, "issue-203-251216000001")
            .expect("the read");
        assert_eq!(authors.len(), 1);
        assert_eq!(authors[0].author_email, "ada@example.com");
        assert_eq!(authors[0].committer_email, "builder@spiral.local");

        // The untouched worktree: no commits, an empty read.
        add_worktree(&repo, "issue-203-251216000002");
        let none = OpenCodeRunner::with_binary("opencode")
            .worktree_commit_authors(&repo, "issue-203-251216000002")
            .expect("the read");
        assert!(none.is_empty());
    }

    /// The committed trailer (issue #203): a commit whose message
    /// carries the policy's `Co-authored-by:` line is the trailer
    /// mode's record - the read proves the line lands in the raw
    /// metadata beside the author.
    #[test]
    fn worktree_commit_authors_see_the_trailer_in_the_message() {
        let repo = git_repo("attribution-trailer");
        add_worktree(&repo, "issue-203-251216000003");
        let dir = repo.join("wt").join("issue-203-251216000003");
        std::fs::create_dir_all(&dir).expect("the worktree checkout");
        std::fs::write(dir.join("ship.txt"), "trailer").expect("the file");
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
        run(&[
            "commit",
            "-q",
            "-m",
            "the work\n\nCo-authored-by: Ada Lovelace <ada@example.com>",
        ]);
        let message = {
            let output = Command::new("git")
                .args([
                    "-C",
                    &repo
                        .join("wt")
                        .join("issue-203-251216000003")
                        .to_string_lossy(),
                    "log",
                    "-1",
                    "--format=%B",
                ])
                .output()
                .expect("git log runs");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        assert!(message.contains("Co-authored-by: Ada Lovelace <ada@example.com>"));
    }

    // ------------------------------------------------ the anti-churn
    // -------------------------------------------- gate's git read (#180)

    /// Overwrite one file in the worktree checkout and commit it - the
    /// content is the change under test (issue #180). The fixture's
    /// worktrees are created `--no-checkout` (the commit-count tests
    /// read branches, not trees), so the index is seeded from HEAD
    /// first: the commit keeps the branch's existing files - only the
    /// written file is the change.
    fn commit_content(repo: &std::path::Path, name: &str, rel: &str, content: &str) {
        let dir = repo.join("wt").join(name);
        commit_in(dir, rel, content);
    }

    /// Commit one file on `master` before the worktree branches - the
    /// base content a worktree change modifies or deletes (issue #180).
    /// The worktree diff reads `master..branch`, so a deleted line has
    /// to sit in the base tree to be a deletion.
    fn commit_on_master(repo: &std::path::Path, rel: &str, content: &str) {
        let dir = repo.to_path_buf();
        commit_in(dir, rel, content);
    }

    /// The commit worker behind the two fixtures: a `.git`-clean
    /// staging of one file's content in one checkout, committed as
    /// "the change".
    fn commit_in(dir: std::path::PathBuf, rel: &str, content: &str) {
        let file = dir.join(rel);
        std::fs::create_dir_all(
            file.parent()
                .expect("the file's parent inside the checkout"),
        )
        .expect("the file's directory");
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
        if dir.join(".git").is_dir() || dir.join(".git").is_file() {
            run(&["reset", "--hard", "HEAD"]);
        }
        std::fs::write(&file, content).expect("the file's content");
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "the change"]);
    }

    /// A feature's diff measures its counts and its declarations: one
    /// file, the added lines, two new types, no assertions touched
    /// (issue #180).
    #[test]
    fn worktree_diff_summary_reads_the_numstat_and_the_declarations() {
        const FEATURE: &str = "pub struct Ship;\npub enum Kind {\n    Alpha,\n}\nfn main() {}\n";
        let repo = git_repo("diff-feature");
        add_worktree(&repo, "issue-180-251214090000");
        commit_content(&repo, "issue-180-251214090000", "src/ship.rs", FEATURE);
        let summary = OpenCodeRunner::with_binary("opencode")
            .worktree_diff_summary(&repo, "issue-180-251214090000");
        assert_eq!(
            summary,
            Some(DiffSummary {
                files_changed: 1,
                lines_added: 5,
                lines_removed: 0,
                new_types: 2,
                removed_asserts: 0,
                padding_tests: 0,
            })
        );
    }

    /// A diff that deletes a test's assertion lines carries them in
    /// `removed_asserts` - the coverage the gate holds the line on
    /// (issue #180). The test file sits in the base tree; the worktree
    /// commit deletes the test block.
    #[test]
    fn worktree_diff_summary_counts_deleted_assertions() {
        const WITH_TESTS: &str =
            "pub struct Ship;\nfn main() {}\n#[test]\nfn t() {\n    assert_eq!(1 + 1, 2);\n}\n";
        const WITHOUT_TESTS: &str = "pub struct Ship;\nfn main() {}\nfn helper() {}\n";
        let repo = git_repo("diff-asserts");
        commit_on_master(&repo, "src/t.rs", WITH_TESTS);
        add_worktree(&repo, "issue-180-251214090001");
        commit_content(&repo, "issue-180-251214090001", "src/t.rs", WITHOUT_TESTS);
        let summary = OpenCodeRunner::with_binary("opencode")
            .worktree_diff_summary(&repo, "issue-180-251214090001");
        assert_eq!(
            summary,
            Some(DiffSummary {
                files_changed: 1,
                lines_added: 1,
                lines_removed: 4,
                new_types: 0,
                removed_asserts: 2,
                padding_tests: 0,
            })
        );
    }

    /// A test the diff moved - the same assertion deleted here, added
    /// there - nets zero: only real deletions are the coverage the
    /// gate holds the line on (issue #180). The assertion sits in the
    /// base tree; the worktree commit moves it to the bottom.
    #[test]
    fn worktree_diff_summary_nets_a_moved_assertion_to_zero() {
        const BEFORE: &str = "pub struct Ship;\nassert_eq!(1 + 1, 2);\nfn main() {}\n";
        const AFTER: &str = "pub struct Ship;\nfn main() {}\nassert_eq!(1 + 1, 2);\n";
        let repo = git_repo("diff-moved");
        commit_on_master(&repo, "src/t.rs", BEFORE);
        add_worktree(&repo, "issue-180-251214090002");
        commit_content(&repo, "issue-180-251214090002", "src/t.rs", AFTER);
        let summary = OpenCodeRunner::with_binary("opencode")
            .worktree_diff_summary(&repo, "issue-180-251214090002");
        assert_eq!(
            summary,
            Some(DiffSummary {
                files_changed: 1,
                lines_added: 1,
                lines_removed: 1,
                new_types: 0,
                removed_asserts: 0,
                padding_tests: 0,
            })
        );
    }

    /// A branch whose summed totals already stand above the megadiff
    /// ceiling is decided by its counts alone - the huge patch is never
    /// read, so its declarations stay zero (issue #180).
    #[test]
    fn worktree_diff_summary_skips_the_patch_scan_above_the_ceiling() {
        let mut big = String::new();
        for line in 0..1_600 {
            big.push_str(&format!("pub const L{line}: usize = {line};\n"));
        }
        let repo = git_repo("diff-mega");
        add_worktree(&repo, "issue-180-251214090003");
        commit_content(&repo, "issue-180-251214090003", "src/big.rs", &big);
        let summary = OpenCodeRunner::with_binary("opencode")
            .worktree_diff_summary(&repo, "issue-180-251214090003");
        assert_eq!(
            summary,
            Some(DiffSummary {
                files_changed: 1,
                lines_added: 1_600,
                lines_removed: 0,
                new_types: 0,
                removed_asserts: 0,
                padding_tests: 0,
            }),
            "1 600 declarations in, but the patch scan never ran"
        );
    }

    /// A test whose body asserts on nothing is padding (issue #180,
    /// handoff 4): a new `fn test_` whose first window gains no
    /// behavior check counts in `padding_tests`; a test whose assert
    /// lands inside the same window does not. The fixture commits the
    /// padded body first, then the verifying one.
    #[test]
    fn worktree_diff_summary_counts_padded_tests_and_skips_verified_ones() {
        const PADDED: &str = concat!(
            "#[test]\n",
            "fn padding_padded() {\n",
            "    let x = padding_add(1, 2);\n",
            "    let y = padding_add(x, 3);\n",
            "    let z = padding_add(y, 4);\n",
            "    let w = padding_add(z, 5);\n",
            "    let v = padding_add(w, 6);\n",
            "    let u = padding_add(v, 7);\n",
            "    let t = padding_add(u, 8);\n",
            "}\n",
        );
        const REWRITE: &str = concat!(
            "#[test]\n",
            "fn padding_verified() {\n",
            "    assert!(padding_add(1, 2) == 3);\n",
            "}\n",
        );
        let repo = git_repo("diff-padding");
        add_worktree(&repo, "issue-180-251214090003");
        commit_content(
            &repo,
            "issue-180-251214090003",
            "src/padding.rs",
            &format!("fn padding_add(a: u64, b: u64) -> u64 {{ a + b }}\n{PADDED}"),
        );
        let summary = OpenCodeRunner::with_binary("opencode")
            .worktree_diff_summary(&repo, "issue-180-251214090003");
        assert_eq!(
            summary,
            Some(DiffSummary {
                files_changed: 1,
                lines_added: 11,
                lines_removed: 0,
                new_types: 0,
                removed_asserts: 0,
                padding_tests: 1,
            }),
            "the window opened, carried eight check-free lines and closed padding"
        );
        // The rewrite: the padded body out, the verifying one in. The
        // numstat reads the branch against master, so the second
        // commit's tree measures whole - and the assert inside the
        // window keeps the verified test out of the padding count.
        commit_content(
            &repo,
            "issue-180-251214090003",
            "src/padding.rs",
            &format!("fn padding_add(a: u64, b: u64) -> u64 {{ a + b }}\n{REWRITE}"),
        );
        let summary = OpenCodeRunner::with_binary("opencode")
            .worktree_diff_summary(&repo, "issue-180-251214090003");
        assert_eq!(
            summary,
            Some(DiffSummary {
                files_changed: 1,
                lines_added: 5,
                lines_removed: 0,
                new_types: 0,
                removed_asserts: 0,
                padding_tests: 0,
            }),
            "the verified test is not padding"
        );
    }

    /// No worktree branch is a measured empty diff; an unreadable
    /// repository (no git) is `None` - the gate fails open (issue
    /// #180).
    #[test]
    fn worktree_diff_summary_fails_open_without_a_repo() {
        let repo = git_repo("diff-empty");
        let summary = OpenCodeRunner::with_binary("opencode")
            .worktree_diff_summary(&repo, "issue-180-251214090004");
        assert_eq!(summary, Some(DiffSummary::default()));

        let nowhere =
            std::env::temp_dir().join(format!("spiral-agent-nowhere-{}", std::process::id()));
        std::fs::create_dir_all(&nowhere).expect("the empty directory");
        let summary = OpenCodeRunner::with_binary("opencode")
            .worktree_diff_summary(&nowhere, "issue-180-251214090005");
        assert_eq!(summary, None);
    }

    // ------------------------------------------------- the capped capture

    /// Under the cap the capture is the stream, byte for byte (#255).
    #[test]
    fn read_capped_passes_a_small_stream_through() {
        let out = read_capped(std::io::Cursor::new(b"hello world".to_vec()), 32);
        assert_eq!(out, b"hello world");
    }

    /// Over the cap the capture keeps the trailing bytes - the answer
    /// and the error tail live at the end - and never more than `cap`
    /// (#255).
    #[test]
    fn read_capped_keeps_the_tail_and_stays_bounded() {
        // A full period-256 ramp: the tail's last byte is 255.
        let mut source = Vec::new();
        for i in 0..(64 * 1024) {
            source.push((i % 256) as u8);
        }
        let cap = 4096;
        let out = read_capped(std::io::Cursor::new(source.clone()), cap);
        assert_eq!(out.len(), cap, "exactly the cap survives");
        assert_eq!(&out[..], &source[source.len() - cap..], "the tail matches");
    }

    /// A runaway child writing many caps' worth: the capture stays
    /// bounded and still answers the *current* tail - the slide must
    /// keep up with the stream, not freeze at one window (#255).
    #[test]
    fn read_capped_survives_a_runaway_stream() {
        // 48 MiB of one repeating byte through the 1 MiB cap: bounded
        // memory, amortised cost, the last bytes present.
        struct Deluge;
        impl std::io::Read for Deluge {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                buf.fill(7);
                Ok(buf.len())
            }
        }
        let out = read_capped(Deluge.take(48 * 1024 * 1024), CHILD_OUTPUT_CAP);
        assert_eq!(out.len(), CHILD_OUTPUT_CAP);
        assert!(out.iter().all(|byte| *byte == 7));
    }

    /// A mid-stream error ends the capture with what arrived - the
    /// reader never spins (the old `read_to_end` had the same shape).
    #[test]
    fn read_capped_stops_on_the_stream_error() {
        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("pipe gone"))
            }
        }
        let out = read_capped(Broken, 128);
        assert!(out.is_empty());
    }
}

#[cfg(all(test, unix))]
mod cli_tests {
    #[test]
    fn a_linked_binary_is_attributed_to_its_real_target() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let real = dir.path().join("Cellar");
        std::fs::create_dir(&real)?;
        std::fs::write(real.join("opencode"), "")?;
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin)?;
        std::os::unix::fs::symlink(real.join("opencode"), bin.join("opencode"))?;
        assert_eq!(
            super::real_binary("opencode", bin.as_os_str()),
            Some(std::fs::canonicalize(real.join("opencode"))?)
        );
        Ok(())
    }
}
