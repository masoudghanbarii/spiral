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
use std::io::Read;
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

/// One agent model behind a trait (issue #29): the prompt in, the
/// assistant's answer text out. `timeout_s` is the enforced limit; the
/// runner kills the run when it closes in.
pub trait AgentRunner {
    /// Run one model on one prompt and return the assistant's text.
    fn complete(&self, prompt: &str, model: &str, timeout_s: u64) -> Result<String, AgentError>;
}

/// Where the agent's binary path lives: `local.toml` under the spiral
/// home (`$SPIRAL_HOME`, default `~/.spiral`), key `opencode_path`
/// (issue #29). A missing home, file or key is not an error — the
/// default `opencode` on `PATH` takes over.
const LOCAL_TOML: &str = "local.toml";
const DEFAULT_BINARY: &str = "opencode";

/// The `opencode` CLI implementation of [`AgentRunner`] (issue #29).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeRunner {
    /// The binary to run: a full path or a `PATH` name.
    binary: String,
}

impl Default for OpenCodeRunner {
    fn default() -> Self {
        OpenCodeRunner {
            binary: DEFAULT_BINARY.into(),
        }
    }
}

impl OpenCodeRunner {
    /// A runner for the binary of `$SPIRAL_HOME`/`local.toml` under
    /// `home`, defaulting to `opencode` when the file or its
    /// `opencode_path` key is missing.
    pub fn from_home(home: &std::path::Path) -> Self {
        match opencode_path_from_local_toml(&home.join(LOCAL_TOML)) {
            Some(path) if !path.is_empty() => OpenCodeRunner { binary: path },
            _ => Self::default(),
        }
    }

    /// A runner for an explicit binary — tests use the fake, the CLI
    /// tests an alternate path with this.
    pub fn with_binary(binary: impl Into<String>) -> Self {
        OpenCodeRunner {
            binary: binary.into(),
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
        let spawn = cmd.spawn().map_err(|e| AgentError::Spawn(e.to_string()));
        let result = spawn.and_then(|child| run_child(child, timeout_s));
        // The scratch directory goes away either way; a left-over on a
        // kill is not worth failing over.
        let _ = std::fs::remove_dir_all(&dir);
        result
    }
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
    let value: toml::Value = text.parse().ok()?;
    value
        .get("opencode_path")
        .and_then(|entry| entry.as_str())
        .map(str::to_string)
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
}
