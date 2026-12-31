//! The relay handoff's I/O (issue #5230): the artifact file under the store
//! home, the worktree's note and the branch's patch. The shape and the parser
//! are [`spiral_core::relay`]'s.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use spiral_core::redact::redact;
use spiral_core::relay::{self, Artifact, Note};
use spiral_core::span::ItemRef;
use spiral_store::trace::TraceStore;

use crate::agent::AgentRunner;

/// The handoff a run picks up.
#[derive(Debug, Clone)]
pub struct Pickup {
    pub from_run: u64,
    pub artifact: Artifact,
    pub path: PathBuf,
}

/// Where the slice run `run` wrote its artifact. Built from the item and the
/// run, never from a path read off the trail.
#[must_use]
pub fn artifact_path(store: &TraceStore, item: &ItemRef, run: u64) -> PathBuf {
    store
        .home()
        .join("relay")
        .join(format!("{}__{}", item.owner, item.repo))
        .join(format!("{}-run{run}.json", item.issue))
}

/// The item's waiting handoff. An error means one waits and cannot be used:
/// the run must not start, because starting over would drop its work.
pub fn pickup(
    agent: &dyn AgentRunner,
    store: &TraceStore,
    item: &ItemRef,
    repo_dir: &Path,
) -> Result<Option<Pickup>, String> {
    let Some((from_run, slice)) = relay::pending(&store.read_item(item).spans) else {
        return Ok(None);
    };
    let path = artifact_path(store, item, from_run);
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("relay artifact {}: {e}", path.display()))?;
    let artifact = relay::parse(&text, item)?;
    if artifact.slice != slice {
        return Err("relay artifact: its slice is not the one handed off".to_string());
    }
    if agent
        .worktree_path(repo_dir, &artifact.worktree)
        .is_none_or(|dir| !dir.is_dir())
    {
        return Err(format!(
            "relay artifact: worktree `{}` is gone",
            artifact.worktree
        ));
    }
    Ok(Some(Pickup {
        from_run,
        artifact,
        path,
    }))
}

/// The note in the run's worktree, `None` when there is none.
pub fn note(
    agent: &dyn AgentRunner,
    repo_dir: &Path,
    worktree: &str,
) -> Option<Result<Note, String>> {
    let path = agent
        .worktree_path(repo_dir, worktree)?
        .join(relay::NOTE_FILE);
    match std::fs::read_to_string(path) {
        Ok(text) => Some(relay::parse_note(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(Err(format!("relay note: {e}"))),
    }
}

/// What one finished slice hands over.
pub struct Slice<'a> {
    pub item: &'a ItemRef,
    pub run: u64,
    pub slice: u64,
    pub worktree: &'a str,
    pub base: Option<&'a str>,
    pub factory_version: &'a str,
    /// The attempt's transcript, already free of the run's own credential.
    pub transcript: &'a str,
    pub note: &'a Note,
    pub previous: Option<&'a Artifact>,
}

/// Write the slice's artifact and return its path.
pub fn save(
    agent: &dyn AgentRunner,
    store: &TraceStore,
    repo_dir: &Path,
    slice: &Slice<'_>,
) -> Result<PathBuf, String> {
    let dir = agent
        .worktree_path(repo_dir, slice.worktree)
        .ok_or("relay: the worktree cannot be read")?;
    let base = slice
        .base
        .ok_or("relay: the checkout has no base branch to diff against")?;
    let patch = patch(&dir, base)?;
    let mut commands = slice
        .previous
        .map(|artifact| artifact.commands.clone())
        .unwrap_or_default();
    commands.extend(
        relay::commands(slice.transcript)
            .into_iter()
            .map(|mut run| {
                run.command = redact(&run.command);
                run.outcome = redact(&run.outcome);
                run
            }),
    );
    let extra = commands.len().saturating_sub(relay::MAX_COMMANDS);
    commands.drain(..extra);
    let artifact = Artifact {
        schema: relay::SCHEMA,
        item: slice.item.to_string(),
        factory_version: slice.factory_version.to_string(),
        slice: slice.slice,
        worktree: slice.worktree.to_string(),
        patch: redact(&patch),
        commands,
        open_questions: slice
            .note
            .open_questions
            .iter()
            .map(|q| redact(q))
            .collect(),
        remaining: redact(&slice.note.remaining),
    };
    let text = serde_json::to_string_pretty(&artifact).map_err(|e| format!("relay: {e}"))?;
    let path = artifact_path(store, slice.item, slice.run);
    write_private(&path, &text).map_err(|e| format!("relay artifact {}: {e}", path.display()))?;
    Ok(path)
}

fn patch(dir: &Path, base: &str) -> Result<String, String> {
    let output = crate::branch_status::output_within(
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["diff", "--no-ext-diff", "--no-textconv", "--merge-base"])
            .arg(base)
            .arg("--"),
        Duration::from_secs(60),
    )?;
    if !output.status.success() {
        return Err(format!(
            "relay: git diff against `{base}` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if output.stdout.len() > relay::MAX_PATCH_BYTES {
        return Err(format!(
            "relay: the patch is over {} bytes",
            relay::MAX_PATCH_BYTES
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(text.as_bytes())
}
