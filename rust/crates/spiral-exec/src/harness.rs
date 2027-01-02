//! Runs one agent on one prompt (issue #3999): Claude Code, Codex, OpenCode
//! or the person's own command, as [`spiral_core::harness`] describes them.
//! An agent runs in the folder it is given, without any key of a connector:
//! what a service must be asked, Spiral asks itself.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::Value;
use spiral_core::failure_cause::select;
use spiral_core::harness::{Agent, May, Program, Roster, Said};
use spiral_core::redact::redact;

use crate::connect::vault::Vault;
use crate::mcp::Delivery;

pub use crate::prompt_delivery::{run_gated, GateTiming, RunGateContext};

/// How long a stopped agent gets to end its own commands.
const GRACE: Duration = Duration::from_secs(5);
/// How often a running agent is looked at.
const LOOK: Duration = Duration::from_millis(100);
/// How long to wait for the last of what it said.
const LAST: Duration = Duration::from_millis(500);
const ERRORS: u64 = 64 * 1024;

/// What to put an agent on.
pub struct Job<'a> {
    pub agent: &'a Agent,
    pub may: May,
    pub dir: &'a Path,
    pub prompt: &'a str,
    /// Go on with an earlier talk.
    pub session: Option<&'a str>,
    /// A key the person brought.
    pub key: Option<&'a str>,
    /// The MCP servers it is given.
    pub mcp: Option<&'a Delivery>,
    /// The run this agent execution belongs to, if any: injected secrets
    /// meeting the minimum length are held in the in-memory filled-values
    /// registry under this id and purged when `run` returns (issue #1641).
    pub run_id: Option<u64>,
    pub limit: Duration,
    /// Each line it says, with secrets struck out.
    pub log: &'a mut dyn Write,
    pub stop: &'a dyn Fn() -> bool,
}

/// What a handed-off task says of the machine its agent runs on. It is named
/// only where `SPIRAL_HOST_LABEL` says what to call it.
pub fn host_note() -> String {
    let label = std::env::var("SPIRAL_HOST_LABEL").ok();
    spiral_core::harness::host_note(label.as_deref())
}

/// `agents.toml` in the Spiral home; none is the default roster.
pub fn roster(home: &Path) -> Result<Roster, String> {
    match std::fs::read_to_string(home.join("agents.toml")) {
        Ok(text) => Roster::parse(&text).map_err(|why| format!("agents.toml: {why}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Roster::default()),
        Err(error) => Err(format!("agents.toml: {error}")),
    }
}

/// Where a program is: on `PATH`, or where its installer puts it. An app
/// started from the Dock has a short `PATH`.
pub fn find(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        return Some(PathBuf::from(program)).filter(|path| path.is_file());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let usual = [
        ".local/bin",
        ".opencode/bin",
        ".cargo/bin",
        ".bun/bin",
        ".npm-global/bin",
    ];
    let usual = usual.iter().map(|dir| home.join(dir));
    let system = ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from);
    std::env::split_paths(&path)
        .chain(usual)
        .chain(system)
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
}

pub fn installed() -> Vec<Program> {
    let known = Program::KNOWN.into_iter();
    known.filter(|one| find(one.word()).is_some()).collect()
}

/// The keychain's name for the key a person brought for an agent.
fn key_name(agent: &str) -> String {
    format!("agent-{agent}")
}

pub fn key_of(vault: &dyn Vault, agent: &str) -> Result<Option<String>, String> {
    Ok(vault.get(&key_name(agent))?.map(|key| key.key))
}

/// Keep a key for an agent, or with `None` take it away.
pub fn keep_key(vault: &dyn Vault, agent: &str, key: Option<&str>) -> Result<(), String> {
    match key {
        Some(key) => vault.set(
            &key_name(agent),
            &crate::connect::vault::Key {
                key: key.into(),
                refresh: None,
            },
        ),
        None => vault.remove(&key_name(agent)),
    }
}

/// The command that puts an agent on a prompt, which it reads on stdin, in
/// `dir`. Keys that are none of its business are not in its environment.
pub fn command(
    agent: &Agent,
    may: May,
    session: Option<&str>,
    dir: &Path,
    key: Option<&str>,
    mcp: Option<&Delivery>,
) -> Result<Command, String> {
    agent.fits(may, session)?;
    let argv = agent.argv(may, session);
    let Some((name, args)) = argv.split_first() else {
        return Err("The agent has no command.".into());
    };
    let title = agent.program.title();
    let program = find(name).ok_or_else(|| format!("{title} is not installed (`{name}`)."))?;
    let mut command = Command::new(program);
    command.args(args);
    for (name, value) in std::env::vars_os() {
        let known = name.to_str();
        if known.is_some_and(|name| agent.foreign(name, &value.to_string_lossy())) {
            command.env_remove(name);
        }
    }
    command.envs(agent.env(may).iter().copied());
    // What the person set, unless it stays out of the agent's environment.
    let own = std::env::var(OPENCODE_CONFIG)
        .ok()
        .filter(|value| !agent.foreign(OPENCODE_CONFIG, value));
    give(&mut command, agent, may, dir, key, mcp, own.as_deref());
    Ok(command)
}

const OPENCODE_CONFIG: &str = "OPENCODE_CONFIG_CONTENT";

/// The `AGENTS.md` files from `dir` up to the repository's root, outermost
/// first. A repository chooses where a link of its own points, so one that
/// leads out of it is left out. So is a path OpenCode would not take as it
/// stands: it reads `*`, `?`, `[` as a pattern and `{` as a variable.
fn instructions(dir: &Path) -> Vec<String> {
    let Ok(dir) = dir.canonicalize() else {
        return Vec::new();
    };
    let root = dir.ancestors().find(|at| at.join(".git").exists());
    let root = root.unwrap_or(&dir);
    let below = dir.ancestors().take_while(|at| at.starts_with(root));
    let mut found: Vec<String> = below
        .filter_map(|at| at.join("AGENTS.md").canonicalize().ok())
        .filter(|file| file.starts_with(root) && file.is_file())
        .filter_map(|file| file.to_str().map(String::from))
        .filter(|file| !file.contains(['*', '?', '[', '{']))
        .collect();
    found.reverse();
    found
}

/// The person's OpenCode configuration with `files` among its instructions.
/// `None` where there is nothing to add, or theirs cannot be read as JSON and
/// so stays as it is.
fn instructed(own: Option<&str>, files: Vec<String>) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let mut config: Value = match own.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => serde_json::from_str(text).ok()?,
        None => Value::Object(Default::default()),
    };
    let listed = config
        .as_object_mut()?
        .entry("instructions")
        .or_insert_with(|| Value::Array(Vec::new()));
    listed
        .as_array_mut()?
        .extend(files.into_iter().map(Value::String));
    Some(config.to_string())
}

/// Put in what Spiral gives of its own: the person's key and the servers.
/// Beside either, nothing the folder's repository brought may run, as it
/// would read them. One that only reads is held to that already.
fn give(
    command: &mut Command,
    agent: &Agent,
    may: May,
    dir: &Path,
    key: Option<&str>,
    mcp: Option<&Delivery>,
    own: Option<&str>,
) {
    let key = key.zip(agent.key_env());
    let mcp = mcp.filter(|given| !given.names.is_empty());
    if may != May::Read && (key.is_some() || mcp.is_some()) {
        match agent.program {
            // Without the repository's settings its CLAUDE.md is not read
            // either; a named folder's is.
            Program::Claude => {
                command
                    .args(["--setting-sources", "user", "--add-dir"])
                    .arg(dir)
                    .env("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD", "1");
            }
            // Its plugins and servers. Its AGENTS.md goes with them, so
            // those files are named again.
            Program::OpenCode => {
                command
                    .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
                    .env("OPENCODE_CONFIG_PROJECT_DISABLE", "1");
                if let Some(config) = instructed(own, instructions(dir)) {
                    command.env(OPENCODE_CONFIG, config);
                }
            }
            // Codex reads a repository's settings only if the person trusts
            // it, and a custom command is the person's own.
            Program::Codex | Program::Custom => {}
        }
    }
    if let Some((key, name)) = key {
        command.env(name, key);
    }
    if let Some(given) = mcp {
        command
            .args(&given.args)
            .envs(given.env.iter().map(|(name, key)| (name, key)));
    }
}

/// Tells one job's window record from the next.
static WINDOWS: AtomicU64 = AtomicU64::new(0);

/// Teardown guard for the in-memory filled-values registry (issue #1641):
/// drops on every exit path of [`run`] (success, failure, `?`) so no entry
/// outlives the run that injected it.
struct RunSecretsGuard {
    run_id: Option<u64>,
}

impl Drop for RunSecretsGuard {
    fn drop(&mut self) {
        if let Some(id) = self.run_id {
            spiral_core::filled_values::purge_live_run(id);
        }
    }
}

/// Run the agent to its end, and end every command it left behind.
pub fn run(job: Job) -> Result<Said, String> {
    let title = job.agent.program.title();
    let run_id = job
        .run_id
        .or_else(spiral_core::filled_values::ambient_run_id);
    let _secrets_guard = RunSecretsGuard { run_id };
    if let Some(id) = run_id {
        // Memory-only registration (never on disk). Values below the minimum
        // length are refused registration and simply stay out of the global
        // matcher; `unkeyed` below still strips the agent's own key locally.
        if let Some(key) = job.key {
            let _ = spiral_core::filled_values::inject_live(id, key);
        }
        if let Some(given) = job.mcp {
            for (_, value) in &given.env {
                let _ = spiral_core::filled_values::inject_live(id, value.as_str());
            }
        }
    }
    let mut command = command(job.agent, job.may, job.session, job.dir, job.key, job.mcp)?;
    let none = Delivery::default();
    let mcp = job.mcp.unwrap_or(&none);
    // A line's run is unattended: no window, no prompt (issue #5197).
    let windows = std::env::temp_dir().join(format!(
        "spiral-windows-{}-{}",
        std::process::id(),
        WINDOWS.fetch_add(1, Ordering::Relaxed)
    ));
    let home = spiral_store::trace::spiral_home();
    crate::headless::apply(&mut command, &home, Some(&windows));
    command
        .current_dir(job.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child =
        Group::start(&mut command).map_err(|error| format!("{title} did not start: {error}"))?;
    let mut stdin = child.0.stdin.take();
    let prompt = job.prompt.to_string();
    // Beside the reading: a long prompt fills the pipe.
    std::thread::spawn(move || {
        if let Some(stdin) = &mut stdin {
            let _ = stdin.write_all(prompt.as_bytes());
        }
    });
    let (complain, complaints) = channel();
    if let Some(errors) = child.0.stderr.take() {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            let mut errors = errors.take(ERRORS);
            let _ = errors.read_to_end(&mut text);
            let _ = complain.send(String::from_utf8_lossy(&text).into_owned());
            // Read on, so the agent is never held up.
            let _ = std::io::copy(&mut errors.into_inner(), &mut std::io::sink());
        });
    }
    let (tell, heard) = channel();
    if let Some(output) = child.0.stdout.take() {
        std::thread::spawn(move || {
            let lines = BufReader::new(output).split(b'\n').map_while(Result::ok);
            for line in lines {
                let line = String::from_utf8_lossy(&line).into_owned();
                if tell.send(line).is_err() {
                    break;
                }
            }
        });
    }
    // The person's own keys may look like nothing `redact` knows.
    let keys = mcp.env.iter().map(|(_, key)| key.as_str());
    let keys: Vec<&str> = keys.chain(job.key).filter(|key| !key.is_empty()).collect();
    let unkeyed = |text: &str| {
        keys.iter()
            .fold(text.to_string(), |text, key| text.replace(key, "[key]"))
    };
    // Build the run's live-value matcher once for the whole stream (issue
    // #1641): log lines, refused commands, failure reasons and returned
    // text all pass through this run's matcher plus pattern `redact`.
    let stream_scrubber = run_id.and_then(spiral_core::filled_values::live_run_scrubber_if_live);
    let struck = |text: &str| {
        let base = redact(&unkeyed(text));
        match &stream_scrubber {
            Some(scrubber) => scrubber.scrub(&base),
            None => base,
        }
    };
    let end = Instant::now() + job.limit;
    let mut said = Said {
        mcp: mcp.names.clone(),
        ..Said::default()
    };
    if !said.mcp.is_empty() {
        let _ = writeln!(job.log, "MCP servers given: {}", said.mcp.join(", "));
    }
    let mut hear = |line: String| {
        // Feed the parser the unkeyed line as before; every boundary it
        // leaves by is still scrubbed (`job.log` below, and `struck` on
        // `said.text` / error returns at exit, both including live values).
        let line = unkeyed(&line);
        said.hear(job.agent.program, &line);
        let _ = writeln!(job.log, "{}", struck(&line));
    };
    // The program's own end counts, not that of its output: it may close
    // that early, and a command it left behind may hold it open.
    let status = loop {
        match heard.recv_timeout(LOOK) {
            Ok(line) => hear(line),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => std::thread::sleep(LOOK),
        }
        if let Some(status) = child.0.try_wait().map_err(|error| error.to_string())? {
            break Ok(status);
        }
        if (job.stop)() {
            break Err("It was stopped.".into());
        }
        if Instant::now() >= end {
            let minutes = job.limit.as_secs() / 60;
            break Err(format!("{title} was not done after {minutes} minutes."));
        }
    };
    drop(child);
    let refused = crate::headless::take(&windows);
    // What is still in the pipe. Only a command that left the group can hold
    // it open now, and nobody waits for that one.
    let last = Instant::now() + GRACE;
    while Instant::now() < last {
        match heard.recv_timeout(LAST) {
            Ok(line) => hear(line),
            Err(_) => break,
        }
    }
    for tried in refused {
        let line = struck(&tried.command);
        let _ = writeln!(job.log, "blocked window ({}): {line}", struck(tried.reason));
    }
    let status: std::process::ExitStatus = status?;
    if let Some(why) = &said.error {
        return Err(format!("{title}: {}", struck(why)));
    }
    if !status.success() {
        let errors = complaints.recv_timeout(LAST).unwrap_or_default();
        // A command of one's own often says what broke on stdout.
        let stdout = match job.agent.program {
            Program::Custom => said.text.as_str(),
            _ => "",
        };
        let last = select(&errors)
            .or_else(|| select(stdout))
            .or_else(|| errors.lines().rev().find(|line| !line.trim().is_empty()));
        let last = last.map_or("It said nothing.".to_string(), struck);
        return Err(format!("{title} ended with an error. {last}"));
    }
    // Its words go into pull requests and messages.
    said.text = struck(&said.text);
    Ok(said)
}

/// An agent and every command it started. Dropping it ends them all, also
/// those that outlive the agent itself.
pub(crate) struct Group(pub(crate) Child);

impl Group {
    pub(crate) fn start(command: &mut Command) -> std::io::Result<Group> {
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(command, 0);
        command.spawn().map(Group)
    }

    pub(crate) fn pipes(&mut self) -> (Option<ChildStdin>, Option<ChildStdout>) {
        (self.0.stdin.take(), self.0.stdout.take())
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let group = format!("-{}", self.0.id());
        let signal = |name: &str| {
            let args = ["-s", name, "--", &group];
            let mut kill = Command::new("kill");
            let sent = kill.args(args).stderr(Stdio::null()).status();
            sent.is_ok_and(|status| status.success())
        };
        let mut there = signal("TERM");
        let end = Instant::now() + GRACE;
        while there && Instant::now() < end {
            let _ = self.0.try_wait();
            std::thread::sleep(Duration::from_millis(50));
            there = signal("0");
        }
        if there {
            signal("KILL");
        }
        let _ = self.0.wait();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn custom(script: &str) -> Agent {
        Agent {
            command: ["/bin/sh", "-c", script].map(String::from).into(),
            key_env: Some("OWN_AGENT_KEY".into()),
            ..Agent::of(Program::Custom)
        }
    }

    fn on(agent: &Agent, prompt: &str, limit: u64, log: &mut Vec<u8>) -> Result<Said, String> {
        run(Job {
            agent,
            may: May::Write,
            dir: &std::env::temp_dir(),
            prompt,
            session: None,
            key: Some("sesame"),
            mcp: None,
            run_id: None,
            limit: Duration::from_millis(limit),
            log,
            stop: &|| false,
        })
    }

    #[test]
    fn an_agent_gets_its_prompt_and_its_own_key() -> Result<(), String> {
        let prompt = "-long\n".repeat(50_000);
        let mut log = Vec::new();
        let agent = custom("wc -c | tr -d ' '; echo ${#OWN_AGENT_KEY} $OWN_AGENT_KEY");
        let said = on(&agent, &prompt, 20_000, &mut log)?;
        assert_eq!(said.text, format!("{}\n6 [key]\n", prompt.len()));
        assert!(!String::from_utf8_lossy(&log).contains("sesame"));
        let failed = custom("echo no $OWN_AGENT_KEY >&2; exit 3");
        assert_eq!(
            on(&failed, "", 20_000, &mut log).err().as_deref(),
            Some("Custom ended with an error. no [key]")
        );
        Ok(())
    }

    /// What `give` adds to a command: its words, and the names it sets.
    fn given(program: Program, may: May, key: Option<&str>) -> (Vec<String>, Vec<String>) {
        let mut command = Command::new("agent");
        let mut agent = Agent::of(program);
        if program == Program::OpenCode {
            agent.key_env = Some("OWN_AGENT_KEY".into());
        }
        give(
            &mut command,
            &agent,
            may,
            Path::new("/work"),
            key,
            None,
            None,
        );
        let words = command.get_args().map(|word| word.to_string_lossy().into());
        let names = command
            .get_envs()
            .map(|(name, _)| name.to_string_lossy().into());
        (words.collect(), names.collect())
    }

    #[test]
    fn a_key_keeps_the_repository_out() {
        for may in [May::Write, May::Talk] {
            let (words, names) = given(Program::Claude, may, Some("sesame"));
            assert_eq!(words, ["--setting-sources", "user", "--add-dir", "/work"]);
            assert_eq!(
                names,
                [
                    "ANTHROPIC_API_KEY",
                    "CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD"
                ]
            );
            let (words, names) = given(Program::OpenCode, may, Some("sesame"));
            assert!(words.is_empty());
            assert_eq!(
                names,
                [
                    "OPENCODE_CONFIG_PROJECT_DISABLE",
                    "OPENCODE_DISABLE_PROJECT_CONFIG",
                    "OWN_AGENT_KEY"
                ]
            );
        }
        // Servers alone do the same.
        let mut command = Command::new("agent");
        let servers = Delivery {
            names: vec!["docs".into()],
            args: vec!["--mcp-config".into()],
            env: Vec::new(),
        };
        let claude = Agent::of(Program::Claude);
        give(
            &mut command,
            &claude,
            May::Write,
            Path::new("/work"),
            None,
            Some(&servers),
            None,
        );
        let words: Vec<_> = command.get_args().collect();
        assert_eq!(
            words,
            [
                "--setting-sources",
                "user",
                "--add-dir",
                "/work",
                "--mcp-config"
            ]
        );
        // No key, no change.
        for program in [Program::Claude, Program::Codex, Program::OpenCode] {
            assert_eq!(given(program, May::Write, None), Default::default());
        }
        // A reviewer is restricted already.
        let (words, names) = given(Program::Claude, May::Read, Some("sesame"));
        assert!(words.is_empty());
        assert_eq!(names, ["ANTHROPIC_API_KEY"]);
    }

    #[test]
    fn a_keyed_opencode_is_told_its_agents_files() -> std::io::Result<()> {
        let home = tempfile::tempdir()?;
        let base = home.path().canonicalize()?;
        let repo = base.join("repo");
        let deep = repo.join("a/b");
        std::fs::create_dir_all(&deep)?;
        std::fs::create_dir(repo.join(".git"))?;
        // Above the repository, and so none of its own.
        std::fs::write(base.join("AGENTS.md"), "outside")?;
        std::fs::write(repo.join("AGENTS.md"), "root")?;
        std::os::unix::fs::symlink(base.join("AGENTS.md"), repo.join("a/AGENTS.md"))?;
        std::fs::write(deep.join("AGENTS.md"), "deep")?;
        let found = instructions(&deep);
        let named = |path: &Path| path.join("AGENTS.md").display().to_string();
        assert_eq!(found, [named(&repo), named(&deep)]);

        // A link whose target OpenCode would expand.
        std::fs::remove_file(deep.join("AGENTS.md"))?;
        std::fs::write(deep.join("*"), "star")?;
        std::os::unix::fs::symlink("*", deep.join("AGENTS.md"))?;
        assert_eq!(instructions(&deep), [named(&repo)]);

        let own = r#"{"model":"a/b","instructions":["mine.md"]}"#;
        let config = instructed(Some(own), vec!["/r/AGENTS.md".into()]);
        let config: Value = serde_json::from_str(&config.unwrap_or_default())?;
        assert_eq!(config["model"], "a/b");
        assert_eq!(
            config["instructions"],
            serde_json::json!(["mine.md", "/r/AGENTS.md"])
        );
        assert_eq!(instructed(Some("// mine"), vec!["x".into()]), None);
        assert_eq!(instructed(Some(own), Vec::new()), None);

        let mut command = Command::new("agent");
        let mut agent = Agent::of(Program::OpenCode);
        agent.key_env = Some("OWN_AGENT_KEY".into());
        give(
            &mut command,
            &agent,
            May::Write,
            &repo,
            Some("sesame"),
            None,
            None,
        );
        let set = command
            .get_envs()
            .find(|(name, _)| *name == OPENCODE_CONFIG)
            .and_then(|(_, value)| value?.to_str());
        assert_eq!(set, instructed(None, vec![named(&repo)]).as_deref());
        Ok(())
    }

    #[test]
    fn no_command_outlives_its_agent() -> std::io::Result<()> {
        let home = tempfile::tempdir()?;
        let mark = home.path().join("mark");
        let late = |ending: &str| format!("(sleep 2; touch '{}') & {ending}", mark.display());
        let scripts = [
            // Late, with a command beside it.
            (late("wait"), false),
            // Its output closed, and it goes on.
            ("exec >&-; sleep 6".to_string(), false),
            // Done, with a command left that holds its output.
            (late("echo ok; exit 0"), true),
            // The same, and another way out.
            (late("exit 3"), false),
        ];
        let begun = Instant::now();
        std::thread::scope(|scope| {
            for (script, fine) in &scripts {
                scope.spawn(move || {
                    let done = on(&custom(script), "", 700, &mut Vec::new());
                    assert_eq!(done.is_ok(), *fine, "{script}: {done:?}");
                });
            }
        });
        assert!(begun.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2300));
        assert!(!mark.exists(), "a command went on without its agent");
        Ok(())
    }

    #[test]
    fn a_strange_command_does_not_review() {
        let agent = custom("echo hi");
        let mut log = Vec::new();
        let said = run(Job {
            agent: &agent,
            may: May::Read,
            dir: &std::env::temp_dir(),
            prompt: "",
            session: None,
            key: None,
            mcp: None,
            run_id: None,
            limit: Duration::from_secs(5),
            log: &mut log,
            stop: &|| false,
        });
        assert!(said.is_err() && log.is_empty());
    }
}
