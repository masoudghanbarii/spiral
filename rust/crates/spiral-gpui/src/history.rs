//! The conversations and Terminals of every project, kept across a restart
//! (matrix W13, W14, W33) in `sessions.json` in Spiral's home.
//!
//! The file is the owner's alone to read. One that does not read is left as
//! it is, and nothing is written over it.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use spiral_core::agent_conversation::AgentConversation;
use spiral_core::redact::redact;
use spiral_core::serde_json;
use spiral_core::terminal_blocks::TerminalBlocks;

const FILE: &str = "sessions.json";
const VERSION: u32 = 1;
/// The newest command lines ↑ goes back through.
const COMMANDS: usize = 500;

/// What one project had open.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Project {
    /// Its folder: the project is found by it when its name has changed.
    pub folder: String,
    /// Oldest first.
    pub conversations: Vec<AgentConversation>,
    /// The one on screen, as a place in `conversations`; none is a blank one.
    pub current: Option<usize>,
    /// The sidebar's order, once the person moved a session: places in
    /// `conversations`, and none for the Terminal.
    pub order: Vec<Option<usize>>,
    /// What was typed and not sent.
    pub prompt: String,
    pub command_line: String,
    pub terminal: TerminalBlocks,
    pub commands: Vec<String>,
}

impl Project {
    /// Nothing worth keeping.
    pub fn is_empty(&self) -> bool {
        self.conversations.is_empty()
            && self.terminal.is_empty()
            && self.commands.is_empty()
            && self.prompt.is_empty()
            && self.command_line.is_empty()
    }
}

/// One write at a time: they share the file they are made in.
static WRITING: Mutex<()> = Mutex::new(());

/// By project key.
pub type Projects = BTreeMap<String, Project>;

#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    projects: Projects,
}

/// No file is no history.
pub fn read(home: &Path) -> Result<Projects, String> {
    let file = home.join(FILE);
    let said = |why: String| format!("{}: {why}", file.display());
    let bytes = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Projects::new());
        }
        Err(error) => return Err(said(error.to_string())),
    };
    let mut kept: File = serde_json::from_slice(&bytes).map_err(|e| said(e.to_string()))?;
    if kept.version != VERSION {
        return Err(said(format!("version {} is not one of ours", kept.version)));
    }
    for project in kept.projects.values_mut() {
        for talk in &mut project.conversations {
            talk.restored();
        }
        project
            .terminal
            .restored(|folder| Path::new(folder).is_dir());
    }
    Ok(kept.projects)
}

/// Whole or not at all. Keys are struck out of everything written.
pub fn write(home: &Path, projects: &Projects) -> Result<(), String> {
    let mut projects = projects.clone();
    for project in projects.values_mut() {
        project.terminal = project.terminal.for_disk();
        // A line with a key in it is not one to run again.
        project.commands.retain(|line| redact(line) == *line);
        let over = project.commands.len().saturating_sub(COMMANDS);
        project.commands.drain(..over);
    }
    projects.retain(|_, project| !project.is_empty());
    let kept = File {
        version: VERSION,
        projects,
    };
    let mut value = serde_json::to_value(&kept).map_err(|e| e.to_string())?;
    // The prompts, the replies and the names too, wherever they stand.
    strike(&mut value);
    let bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
    let said = |error: std::io::Error| format!("{}: {error}", home.join(FILE).display());
    std::fs::create_dir_all(home).map_err(said)?;
    let _one = WRITING.lock().unwrap_or_else(PoisonError::into_inner);
    // Each process makes its own: two of them never write into one.
    let part = home.join(format!("{FILE}.{}.part", std::process::id()));
    let _ = std::fs::remove_file(&part);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&part)
        .map_err(said)?;
    file.write_all(&bytes).map_err(said)?;
    // On the disk before it takes the old file's place.
    file.sync_all().map_err(said)?;
    std::fs::rename(&part, home.join(FILE)).map_err(said)
}

/// Strike the keys out of every string in `value`.
fn strike(value: &mut serde_json::Value) {
    use serde_json::Value;
    match value {
        Value::String(text) => *text = redact(text),
        Value::Array(all) => all.iter_mut().for_each(strike),
        // A long folder name reads like a key, and a struck path is lost.
        Value::Object(all) => all
            .iter_mut()
            .filter(|(name, _)| !matches!(name.as_str(), "folder" | "worktree"))
            .for_each(|(_, value)| strike(value)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Tested = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn talks_and_blocks_come_back_and_what_ran_reads_stopped() -> Tested {
        let home = std::env::temp_dir().join(format!("spiral-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(read(&home)?, Projects::new());

        let mut talk = AgentConversation::default();
        talk.ask("fix the port", false, 1);
        let token = format!("ghp_{}", "a1B2".repeat(9));
        let mut told = AgentConversation::default();
        told.ask(&format!("use {token}"), false, 1);
        let mut terminal = TerminalBlocks::default();
        terminal.start("sleep 9", None, 1);
        terminal.rename(&token);
        let folder = "/tmp/Client-Portal-Migration-Workspace-2026-v2-final";
        let project = Project {
            folder: folder.into(),
            prompt: format!("push with {token}"),
            command_line: format!("export T={token}"),
            conversations: vec![talk, told],
            current: Some(0),
            terminal,
            commands: vec!["ls".into(), format!("export T={token}")],
            ..Project::default()
        };
        write(&home, &Projects::from([("o/a".into(), project)]))?;
        assert!(!std::fs::read_to_string(home.join(FILE))?.contains(&token));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(home.join(FILE))?.permissions().mode();
        assert_eq!(mode & 0o077, 0, "the owner's alone");

        let back = read(&home)?;
        let back = back.get("o/a").ok_or("no project")?;
        let talk = back.conversations.first().ok_or("no talk")?;
        assert_eq!(talk.title(), Some("fix the port"));
        assert!(!talk.replying(), "the reply ended with the app");
        assert!(talk.cards(9).iter().any(|card| card.title == "stopped"));
        assert!(!back.terminal.running());
        assert_eq!(back.commands, ["ls"]);
        assert_eq!(back.folder, folder);

        std::fs::write(home.join(FILE), "{")?;
        assert!(read(&home).is_err());
        std::fs::remove_dir_all(&home)?;
        Ok(())
    }
}
