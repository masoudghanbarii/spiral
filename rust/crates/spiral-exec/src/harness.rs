//! Runs one agent on one prompt (issue #3999): Claude Code, Codex, OpenCode
//! or the person's own command, as [`spiral_core::harness`] describes them.
//! An agent runs in the folder it is given, without any key of a connector:
//! what a service must be asked, Spiral asks itself.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

use spiral_core::credential_scopes::is_credential_env_name;
use spiral_core::harness::{Agent, May, Program, Roster, Said};
use spiral_core::redact::redact;

use crate::connect::vault::Vault;

/// How long a stopped agent gets to end its own commands.
const GRACE: Duration = Duration::from_secs(5);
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
    pub limit: Duration,
    /// Each line it says, with secrets struck out.
    pub log: &'a mut dyn Write,
    pub stop: &'a dyn Fn() -> bool,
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

/// Run the agent to its end.
pub fn run(job: Job) -> Result<Said, String> {
    let argv = job.agent.argv(job.may, job.session);
    let Some((name, args)) = argv.split_first() else {
        return Err("The agent has no command.".into());
    };
    let title = job.agent.program.title();
    let program = find(name).ok_or_else(|| format!("{title} is not installed (`{name}`)."))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(job.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    clean(&mut command, job.agent.key_env());
    if let (Some(key), Some(name)) = (job.key, job.agent.key_env()) {
        command.env(name, key);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let child = command
        .spawn()
        .map_err(|error| format!("{title} did not start: {error}"))?;
    let mut child = Group(child);
    let mut stdin = child.0.stdin.take();
    let prompt = job.prompt.to_string();
    // Beside the reading: a long prompt fills the pipe.
    std::thread::spawn(move || {
        if let Some(stdin) = &mut stdin {
            let _ = stdin.write_all(prompt.as_bytes());
        }
    });
    let errors = child.0.stderr.take();
    let errors = std::thread::spawn(move || {
        let mut text = Vec::new();
        if let Some(errors) = errors {
            let mut errors = errors.take(ERRORS);
            let _ = errors.read_to_end(&mut text);
            // Read on, so the agent is never held up.
            let _ = std::io::copy(&mut errors.into_inner(), &mut std::io::sink());
        }
        String::from_utf8_lossy(&text).into_owned()
    });
    let (tell, heard) = channel();
    if let Some(output) = child.0.stdout.take() {
        std::thread::spawn(move || {
            let lines = BufReader::new(output).split(b'\n').map_while(Result::ok);
            for line in lines {
                if tell
                    .send(String::from_utf8_lossy(&line).into_owned())
                    .is_err()
                {
                    break;
                }
            }
        });
    }
    let end = Instant::now() + job.limit;
    let mut said = Said::default();
    loop {
        match heard.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => {
                said.hear(job.agent.program, &line);
                let _ = writeln!(job.log, "{}", redact(&line));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if (job.stop)() {
            return Err("It was stopped.".into());
        }
        if Instant::now() >= end {
            let minutes = job.limit.as_secs() / 60;
            return Err(format!("{title} was not done after {minutes} minutes."));
        }
    }
    let status = child.0.wait().map_err(|error| error.to_string())?;
    if let Some(why) = &said.error {
        return Err(format!("{title}: {}", redact(why)));
    }
    if !status.success() {
        let errors = errors.join().unwrap_or_default();
        let last = errors.lines().rev().find(|line| !line.trim().is_empty());
        let last = last.map_or("It said nothing.".to_string(), redact);
        return Err(format!("{title} ended with an error. {last}"));
    }
    Ok(said)
}

/// Take what is not the agent's out of its environment: keys of other
/// services, and the marks of an agent that Spiral itself may run in.
fn clean(command: &mut Command, own: Option<&str>) {
    for (name, _) in std::env::vars_os() {
        let Some(name) = name.to_str() else { continue };
        let nested = name == "CLAUDECODE" || name.starts_with("CLAUDE_CODE_");
        let own = own == Some(name)
            || Program::KNOWN
                .iter()
                .any(|one| Agent::of(*one).key_env() == Some(name));
        if (is_credential_env_name(name) || nested) && !own {
            command.env_remove(name);
        }
    }
}

/// An agent and every command it started. Dropping it ends them all.
struct Group(Child);

impl Drop for Group {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        let group = format!("-{}", self.0.id());
        let signal = |name: &str| {
            let args = ["-s", name, "--", &group];
            let mut kill = Command::new("kill");
            let _ = kill.args(args).stderr(Stdio::null()).status();
        };
        signal("TERM");
        let end = Instant::now() + GRACE;
        while Instant::now() < end {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        signal("KILL");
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
            limit: Duration::from_millis(limit),
            log,
            stop: &|| false,
        })
    }

    #[test]
    fn an_agent_gets_its_prompt_and_its_own_key() -> Result<(), String> {
        let prompt = "-long\n".repeat(50_000);
        let mut log = Vec::new();
        let agent = custom("wc -c | tr -d ' '; echo $OWN_AGENT_KEY; cat >&2 /dev/null");
        let said = on(&agent, &prompt, 20_000, &mut log)?;
        assert_eq!(said.text, format!("{}\nsesame\n", prompt.len()));
        let failed = on(&custom("echo no >&2; exit 3"), "", 20_000, &mut log);
        assert_eq!(
            failed.err().as_deref(),
            Some("Custom ended with an error. no")
        );
        Ok(())
    }

    #[test]
    fn a_late_agent_ends_with_its_commands() -> std::io::Result<()> {
        let mark = std::env::temp_dir().join(format!("spiral-late-{}", std::process::id()));
        let script = format!("(sleep 1; touch '{}') & wait", mark.display());
        let late = on(&custom(&script), "", 100, &mut Vec::new());
        assert!(late.is_err_and(|why| why.contains("not done")));
        std::thread::sleep(Duration::from_millis(1300));
        assert!(!mark.exists(), "its command went on without it");
        Ok(())
    }
}
