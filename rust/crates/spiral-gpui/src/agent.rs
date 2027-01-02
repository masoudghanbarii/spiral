//! Runs the Spiral Agent for one prompt and hands its output over as it
//! comes.
//!
//! The agent is the issue agent's own `opencode`, with the model the
//! person set there. It runs without `--auto`: what opencode would ask a
//! person about is refused, not approved. The Terminal's commands run the
//! same way, in the person's own shell. Another agent the person chose
//! (issue #3999) runs as [`spiral_exec::harness`] says.

use crate::prefs::{self, Choice};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use spiral_core::agent_conversation::Ask;
use spiral_core::harness::{with_variant, May, Program};
use spiral_core::redact::redact;
use spiral_core::serde_json::{self, Value};
use spiral_core::terminal_blocks;
use spiral_exec::connect::project_of;
use spiral_exec::connect::vault::Vault;
use spiral_exec::harness;

use crate::desk::signal;

/// How long a stopped agent gets to end its own commands.
const GRACE: Duration = Duration::from_secs(5);
/// How long what an agent left behind may hold its pipes after its own end.
const LEFT: Duration = Duration::from_secs(1);
/// How much of the agent's error output is kept.
const ERROR_BYTES: usize = 64 * 1024;
const ERROR_LINES: usize = 8;

/// What a running reply sends.
#[derive(Debug, PartialEq, Eq)]
pub enum Heard {
    Line(String),
    Ended(Result<(), String>),
}

/// A reply under way. Dropping it stops the agent.
pub struct Reply {
    /// The agent's group; its number is the agent's own.
    group: u32,
    /// The reply ended, so there is nothing left to stop.
    over: Arc<AtomicBool>,
    pub heard: Receiver<Heard>,
}

/// The issue agent's `opencode`, else the one in its usual place, else the
/// one on `PATH`.
pub fn program(daemon: Option<&Path>) -> PathBuf {
    let configured = daemon
        .and_then(|dir| std::fs::read(dir.join("config.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|config| Some(PathBuf::from(config.get("opencode_path")?.as_str()?)));
    let usual =
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".opencode/bin/opencode"));
    [configured, usual]
        .into_iter()
        .flatten()
        .find(|path| path.is_file())
        .unwrap_or_else(|| "opencode".into())
}

/// The model the person set for OpenCode, in the folder or for the machine.
/// A file with comments does not read here, and counts as none.
fn model_set(dir: &Path) -> Option<String> {
    let user = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
    let folders = [
        Some(dir.join(".opencode")),
        Some(dir.to_path_buf()),
        user.map(|config| config.join("opencode")),
    ];
    folders
        .into_iter()
        .flatten()
        .find_map(|folder| model_in(&folder))
}

/// The `model` that `folder`'s OpenCode config names.
fn model_in(folder: &Path) -> Option<String> {
    ["opencode.json", "opencode.jsonc"].iter().find_map(|file| {
        let text = std::fs::read(folder.join(file)).ok()?;
        let config = serde_json::from_slice::<Value>(&text).ok()?;
        let model = config.get("model")?.as_str()?;
        (!model.is_empty()).then(|| model.to_string())
    })
}

/// Whether the agent called `name` in `dir`, or the Spiral Agent with none,
/// can be asked for a thinking level: OpenCode needs a model to hang it on.
pub fn can_think(home: &Path, name: Option<&str>, dir: &Path) -> bool {
    let Some(name) = name else {
        return model_set(dir).is_some();
    };
    let found = harness::roster(home)
        .ok()
        .zip(project_of(dir).ok())
        .and_then(|(roster, project)| roster.agent(Some(name), &project, &[]).ok());
    found.is_some_and(|(_, agent)| {
        agent.program != Program::OpenCode || agent.model.is_some() || model_set(dir).is_some()
    })
}

/// Start the agent on `ask` in `dir`.
pub fn start(program: &Path, dir: &Path, ask: &Ask) -> Result<Reply, String> {
    let mut command = Command::new(program);
    // Its own server, so that stopping the process stops the work.
    command.args(["run", "--standalone", "--format", "json"]);
    // OpenCode spells a thinking level as a variant of a named model.
    if let (Some(level), Some(model)) = (ask.effort, model_set(dir)) {
        command.args(["--model", &with_variant(&model, level)]);
    }
    if let Some(session) = &ask.session {
        command.args(["--session", session]);
    }
    command.args(["--", &ask.prompt]);
    spawn(command, dir, None, None, true)
        .map_err(|e| format!("The agent could not start ({}): {e}", program.display()))
}

/// The agents a person can choose for a talk in `dir`.
pub fn choices(home: &Path, dir: &Path) -> Result<Vec<(String, Program)>, String> {
    let roster = harness::roster(home)?;
    let (project, here) = (project_of(dir)?, harness::installed());
    let names = roster.names(&project, &here).into_iter();
    names
        .map(|name| {
            let (name, agent) = roster.agent(Some(&name), &project, &here)?;
            Ok((name, agent.program))
        })
        .collect()
}

/// Start the agent called `name` on `ask` in `dir`. It may take a moment: the
/// person may have to open the keychain.
pub fn start_chosen(
    home: &Path,
    vault: &dyn Vault,
    name: &str,
    dir: &Path,
    ask: &Ask,
) -> Result<Reply, String> {
    let roster = harness::roster(home)?;
    let known = roster.names(&project_of(dir)?, &harness::installed());
    if !known.iter().any(|one| one == name) {
        return Err(format!("There is no agent `{name}` on this Mac any more."));
    }
    let (name, mut agent) = roster.agent(Some(name), &project_of(dir)?, &[])?;
    agent.effort = ask.effort;
    if agent.program == Program::OpenCode && agent.effort.is_some() && agent.model.is_none() {
        agent.model = model_set(dir);
    }
    let key = harness::key_of(vault, &name)?;
    let session = ask.session.as_deref();
    let command = harness::command(&agent, May::Talk, session, dir, key.as_deref(), None)?;
    spawn(command, dir, Some(ask.prompt.clone()), key, true)
        .map_err(|e| format!("{name} could not start: {e}"))
}

/// The shell chosen in Settings, else the person's own.
pub fn shell() -> std::ffi::OsString {
    let chosen = prefs::picked(Choice::Shell);
    if chosen != "default" {
        return format!("/bin/{chosen}").into();
    }
    // The script is for the shells that share sh's words; fish does not.
    std::env::var_os("SHELL")
        .filter(|shell| {
            let name = Path::new(shell).file_name().and_then(|name| name.to_str());
            matches!(name, Some("zsh" | "bash" | "sh" | "dash" | "ksh"))
        })
        .unwrap_or_else(|| "/bin/sh".into())
}

/// The folders `shell` looks in for a command. The caller names it with
/// [`shell`] on the UI thread, where the choice is known.
pub fn path_of(shell: &std::ffi::OsStr) -> Option<Vec<PathBuf>> {
    // A login shell's profile may talk first; the last line is the answer.
    let said = Command::new(shell)
        .args(["-l", "-c", "printf '\\n%s' \"$PATH\""])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let said = String::from_utf8_lossy(&said.stdout).into_owned();
    let last = said.lines().last().filter(|line| !line.is_empty())?;
    Some(std::env::split_paths(last).collect())
}

/// Run one command line in the person's own shell, in `dir`. It ends its
/// output with the line [`terminal_blocks`] reads.
pub fn run(line: &str, dir: &Path) -> Result<Reply, String> {
    let shell = shell();
    let mut command = Command::new(&shell);
    command
        .args(["-l", "-c", terminal_blocks::SCRIPT, "spiral", line])
        // The blocks show text, not a screen.
        .env("TERM", "dumb");
    spawn(command, dir, None, None, false).map_err(|e| format!("The shell could not start: {e}"))
}

/// `prompt` goes in on stdin, and `key` is struck out of all that comes back.
/// With `alone` the reply is over when the program itself has ended, and what
/// it left running ends with it; a person's own command may leave some.
fn spawn(
    mut command: Command,
    dir: &Path,
    prompt: Option<String>,
    key: Option<String>,
    alone: bool,
) -> std::io::Result<Reply> {
    let mut child = command
        .current_dir(dir)
        .stdin(match prompt {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    if let (Some(mut stdin), Some(prompt)) = (child.stdin.take(), prompt) {
        // Beside the reading: a long prompt fills the pipe.
        thread::spawn(move || stdin.write_all(prompt.as_bytes()));
    }
    let (output, errors) = (child.stdout.take(), child.stderr.take());
    let struck = move |text: String| match &key {
        Some(key) if !key.is_empty() => text.replace(key, "[key]"),
        _ => text,
    };
    let (group, over) = (child.id(), Arc::new(AtomicBool::new(false)));
    let (tell, heard) = channel();
    let ended = over.clone();
    thread::spawn(move || {
        // Read beside each other, so that neither pipe fills up.
        let errors = thread::spawn(move || errors.map(newest).unwrap_or_default());
        let lines = tell.clone();
        let output = thread::spawn(move || {
            if let Some(output) = output {
                pass_on(output, &lines, &struck);
            }
            struck
        });
        let read = || output.is_finished() && errors.is_finished();
        let status = child.wait();
        if alone && !within(LEFT, read) {
            end(group);
            within(LEFT, read);
        }
        let (mut words, mut strike) = (String::new(), None);
        // What left the group and holds the pipes still is not waited for.
        if !alone || read() {
            strike = output.join().ok();
            words = errors.join().unwrap_or_default();
        }
        if let Some(strike) = strike {
            words = strike(words);
        }
        ended.store(true, Ordering::Relaxed);
        // The window may have let go of the reply.
        let _ = tell.send(Heard::Ended(outcome(status, &words)));
    });
    Ok(Reply { group, over, heard })
}

/// Wait until `done`, but no longer than `limit`. Says whether it is.
fn within(limit: Duration, done: impl Fn() -> bool) -> bool {
    let begun = Instant::now();
    while !done() {
        if begun.elapsed() >= limit {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    true
}

/// End a group. It is asked first: an agent ends its own commands, which run
/// in groups of their own.
fn end(group: u32) {
    let _ = signal("-TERM", group);
    kill(group);
}

/// End what a group that was asked has not ended by itself.
fn kill(group: u32) {
    if !within(GRACE, || !runs(group)) {
        let _ = signal("-KILL", group);
    }
}

/// Whether any command of the group is still there.
fn runs(group: u32) -> bool {
    let mut kill = Command::new("/bin/kill");
    kill.args(["-0", "--", &format!("-{group}")]);
    let sent = kill.stderr(Stdio::null()).status();
    sent.is_ok_and(|status| status.success())
}

fn pass_on(output: impl Read, tell: &Sender<Heard>, struck: &dyn Fn(String) -> String) {
    for line in BufReader::new(output).split(b'\n').map_while(Result::ok) {
        let line = struck(String::from_utf8_lossy(&line).into_owned());
        // Read on when nobody listens: a full pipe would hold the agent up.
        let _ = tell.send(Heard::Line(line));
    }
}

/// The last of what `source` says.
fn newest(source: impl Read) -> String {
    let mut kept = Vec::new();
    for line in BufReader::new(source).split(b'\n').map_while(Result::ok) {
        kept.extend(line);
        kept.push(b'\n');
        let extra = kept.len().saturating_sub(ERROR_BYTES);
        kept.drain(..extra);
    }
    String::from_utf8_lossy(&kept).into_owned()
}

fn outcome(status: std::io::Result<ExitStatus>, errors: &str) -> Result<(), String> {
    let status = status.map_err(|e| format!("The agent was lost: {e}"))?;
    if status.success() {
        return Ok(());
    }
    let lines: Vec<&str> = errors.lines().filter(|l| !l.trim().is_empty()).collect();
    let shown = lines[lines.len().saturating_sub(ERROR_LINES)..].join("\n");
    Err(if shown.is_empty() {
        format!("The agent ended without an answer ({status})")
    } else {
        redact(&shown)
    })
}

impl Reply {
    /// End the agent and all it runs.
    pub fn stop(&self) {
        if !self.over.load(Ordering::Relaxed) {
            let group = self.group;
            // Before this returns, as the app may be about to quit.
            let _ = signal("-TERM", group);
            thread::spawn(move || kill(group));
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    type Tested = Result<(), Box<dyn std::error::Error>>;

    /// A stand-in agent: a shell script.
    fn agent(name: &str, script: &str) -> Result<(PathBuf, PathBuf), std::io::Error> {
        let dir = std::env::temp_dir().join(format!("spiral-agent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let program = dir.join("agent");
        std::fs::write(&program, format!("#!/bin/sh\n{script}\n"))?;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
        Ok((dir, program))
    }

    fn ask(session: Option<&str>) -> Ask {
        Ask {
            turn: 1,
            prompt: "--auto is not a flag here".into(),
            session: session.map(str::to_string),
            effort: None,
        }
    }

    fn all(reply: &Reply) -> Vec<Heard> {
        let mut heard = Vec::new();
        while let Ok(next) = reply.heard.recv_timeout(Duration::from_secs(20)) {
            let ended = matches!(next, Heard::Ended(_));
            heard.push(next);
            if ended {
                break;
            }
        }
        heard
    }

    #[test]
    fn a_thinking_level_rides_the_model_the_folder_names() -> Tested {
        let (dir, program) = agent("effort", r#"for a in "$@"; do echo "$a"; done"#)?;
        std::fs::write(dir.join("opencode.json"), r#"{"model":"local/qwen#low"}"#)?;
        let mut asked = ask(None);
        asked.effort = Some(spiral_core::capabilities::EffortLevel::High);
        let heard = all(&start(&program, &dir, &asked)?);
        assert!(
            heard.contains(&Heard::Line("local/qwen#high".into())),
            "{heard:?}"
        );
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn the_prompt_is_never_read_as_a_flag() -> Tested {
        let (dir, program) = agent("args", r#"for a in "$@"; do echo "$a"; done; pwd -P"#)?;
        let reply = start(&program, &dir, &ask(Some("ses_1")))?;
        let folder = dir.canonicalize()?.to_string_lossy().into_owned();
        let lines = [
            "run",
            "--standalone",
            "--format",
            "json",
            "--session",
            "ses_1",
            "--",
            "--auto is not a flag here",
            &folder,
        ];
        let mut wanted: Vec<Heard> = lines.iter().map(|l| Heard::Line(l.to_string())).collect();
        wanted.push(Heard::Ended(Ok(())));
        assert_eq!(all(&reply), wanted);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_chosen_agent_reads_the_prompt_and_its_key_stays_out() -> Tested {
        let (dir, program) = agent("chosen", "cat; echo; echo \"$MY_KEY\"; pwd -P")?;
        let toml = format!(
            "[agents.mine]\nprogram = \"custom\"\ncommand = [{:?}]\nkey-env = \"MY_KEY\"\n",
            program.display().to_string()
        );
        std::fs::write(dir.join("agents.toml"), toml)?;
        let vault = spiral_exec::connect::vault::Memory::default();
        harness::keep_key(&vault, "mine", Some("plainword"))?;
        let names = choices(&dir, &dir)?;
        assert!(names.contains(&("mine".to_string(), Program::Custom)));
        let reply = start_chosen(&dir, &vault, "mine", &dir, &ask(None))?;
        let folder = dir.canonicalize()?.to_string_lossy().into_owned();
        let lines = ["--auto is not a flag here", "[key]", &folder];
        let mut wanted: Vec<Heard> = lines.iter().map(|l| Heard::Line(l.to_string())).collect();
        wanted.push(Heard::Ended(Ok(())));
        assert_eq!(all(&reply), wanted);
        assert!(start_chosen(&dir, &vault, "gone", &dir, &ask(None)).is_err());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_failure_says_why() -> Tested {
        let (dir, program) = agent("fails", "echo no route >&2; exit 3")?;
        let reply = start(&program, &dir, &ask(None))?;
        assert_eq!(all(&reply), [Heard::Ended(Err("no route".into()))]);
        assert!(start(&dir.join("missing"), &dir, &ask(None)).is_err());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_stop_ends_the_agent_and_its_commands() -> Tested {
        let (dir, program) = agent("stops", "echo up; sleep 60 & wait")?;
        let reply = start(&program, &dir, &ask(None))?;
        assert_eq!(
            reply.heard.recv_timeout(Duration::from_secs(20))?,
            Heard::Line("up".into())
        );
        let asked = Instant::now();
        reply.stop();
        assert!(matches!(all(&reply)[..], [Heard::Ended(Err(_))]));
        assert!(
            asked.elapsed() < Duration::from_secs(20),
            "it was waited out"
        );
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn what_an_agent_leaves_behind_does_not_hold_the_reply() -> Tested {
        let (dir, program) = agent("leaves", "sleep 30 & echo $!")?;
        let begun = Instant::now();
        let heard = all(&start(&program, &dir, &ask(None))?);
        assert!(begun.elapsed() < Duration::from_secs(20));
        let [Heard::Line(left), Heard::Ended(Ok(()))] = &heard[..] else {
            return Err(format!("{heard:?}").into());
        };
        let there = || {
            let mut kill = Command::new("kill");
            let sent = kill.args(["-0", left]).stderr(Stdio::null()).status();
            sent.is_ok_and(|status| status.success())
        };
        assert!(within(GRACE, || !there()), "it still runs");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_stop_also_ends_a_command_that_will_not_listen() -> Tested {
        let deaf = "(trap '' TERM; echo up; while :; do sleep 1; done) & wait";
        let (dir, program) = agent("deaf", deaf)?;
        let reply = start(&program, &dir, &ask(None))?;
        reply.heard.recv_timeout(Duration::from_secs(20))?;
        let group = reply.group;
        reply.stop();
        assert!(within(GRACE * 3, || !runs(group)));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_command_tells_its_code_and_folder() -> Tested {
        let (dir, _) = agent("shell", "")?;
        std::fs::create_dir_all(dir.join("in"))?;
        let mut blocks = terminal_blocks::TerminalBlocks::default();
        for (line, meta) in [
            ("cd in; echo \"it's $((1 + 1))\"; exit 3", "exit 3"),
            ("pwd", "exit 0"),
        ] {
            let turn = blocks.start(line, None, 0).ok_or("one still runs")?;
            let folder = blocks.folder().map_or(dir.clone(), PathBuf::from);
            for heard in all(&run(line, &folder)?) {
                match heard {
                    Heard::Line(line) => blocks.hear(turn, &[line], 0),
                    Heard::Ended(result) => blocks.end(turn, result, 0),
                }
            }
            let cards = blocks.cards(0);
            let card = cards.last().ok_or("no card")?;
            assert!(card.meta.ends_with(meta), "{card:?}");
        }
        let said: Vec<_> = blocks
            .cards(0)
            .into_iter()
            .map(|card| {
                card.lines
                    .into_iter()
                    .map(|(_, line)| line)
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(said[0], ["it's 2"]);
        assert!(said[1][0].ends_with("/in"), "{said:?}");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
