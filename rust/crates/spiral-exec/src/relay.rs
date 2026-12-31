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
    load(agent, store, item, repo_dir, from_run, slice).map(Some)
}

/// Where the interrupted run `run` stood (issue #5230): its slice, and the
/// handoff it had picked up. A resume carries on that slice, so it must not
/// count from 1 again.
pub fn resumed(
    agent: &dyn AgentRunner,
    store: &TraceStore,
    item: &ItemRef,
    repo_dir: &Path,
    run: u64,
) -> Result<(u64, Option<Pickup>), String> {
    let spans = store.read_item(item).spans;
    let started = spans
        .iter()
        .rev()
        .find(|span| span.kind == "run_started" && span.run == Some(run));
    let number = |key: &str| started.and_then(|span| span.attrs.get(key)?.as_u64());
    let slice = number(relay::ATTR_SLICE).unwrap_or(1);
    let Some(from_run) = number(relay::ATTR_FROM_RUN) else {
        return Ok((slice, None));
    };
    let pickup = load(
        agent,
        store,
        item,
        repo_dir,
        from_run,
        slice.saturating_sub(1),
    )?;
    Ok((slice, Some(pickup)))
}

/// The artifact run `from_run` wrote at the end of slice `slice`.
fn load(
    agent: &dyn AgentRunner,
    store: &TraceStore,
    item: &ItemRef,
    repo_dir: &Path,
    from_run: u64,
    slice: u64,
) -> Result<Pickup, String> {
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
    Ok(Pickup {
        from_run,
        artifact,
        path,
    })
}

/// The most bytes of a note that are read.
pub const MAX_NOTE_BYTES: u64 = 64 * 1024;

/// The note in the run's worktree, `None` when there is none. The agent owns
/// that path: only a small regular file is read, so a link cannot lead the
/// read elsewhere, and no error quotes the content.
pub fn note(
    agent: &dyn AgentRunner,
    repo_dir: &Path,
    worktree: &str,
) -> Option<Result<Note, String>> {
    let path = agent
        .worktree_path(repo_dir, worktree)?
        .join(relay::NOTE_FILE);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if !meta.is_file() => Some(Err("relay note: not a regular file".to_string())),
        Ok(meta) if meta.len() > MAX_NOTE_BYTES => Some(Err("relay note: over 64 KiB".to_string())),
        Ok(_) => Some(read_note(&path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(Err("relay note: cannot be read".to_string())),
    }
}

fn read_note(path: &Path) -> Result<Note, String> {
    use std::io::Read as _;
    let mut text = String::new();
    // Bounded again: the file may have grown since it was measured.
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_NOTE_BYTES).read_to_string(&mut text))
        .map_err(|_| "relay note: cannot be read".to_string())?;
    relay::parse_note(&text)
}

/// Before a relay run: keep git from picking the note up, and drop one an
/// earlier run left. A tracked note is left for [`save`] to refuse.
pub fn prepare(agent: &dyn AgentRunner, repo_dir: &Path, worktree: &str) -> Result<(), String> {
    exclude(repo_dir)?;
    let Some(dir) = agent.worktree_path(repo_dir, worktree) else {
        return Ok(());
    };
    if tracked(&dir)? {
        return Ok(());
    }
    match std::fs::remove_file(dir.join(relay::NOTE_FILE)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("relay: an old note cannot be removed: {e}")),
    }
}

/// Name the note in the checkout's `info/exclude`, which its worktrees share.
fn exclude(repo_dir: &Path) -> Result<(), String> {
    let found = git(repo_dir, &["rev-parse", "--git-path", "info/exclude"])?;
    if !found.status.success() {
        return Err("relay: the checkout has no info/exclude".to_string());
    }
    let path = repo_dir.join(String::from_utf8_lossy(&found.stdout).trim_end());
    let old = match std::fs::read_to_string(&path) {
        Ok(old) => old,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("relay: info/exclude: {e}")),
    };
    let line = format!("/{}", relay::NOTE_FILE);
    if old.lines().any(|have| have == line) {
        return Ok(());
    }
    let gap = if old.is_empty() || old.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    path.parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, format!("{old}{gap}{line}\n")))
        .map_err(|e| format!("relay: info/exclude: {e}"))
}

/// Whether the branch or index holds the note.
fn tracked(dir: &Path) -> Result<bool, String> {
    Ok(!git(dir, &["ls-files", "-z", "--", relay::NOTE_FILE])?
        .stdout
        .is_empty())
}

fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    crate::branch_status::output_within(
        Command::new("git").arg("-C").arg(dir).args(args),
        Duration::from_secs(60),
    )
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
    /// Removes the run's own credential from a text.
    pub scrub: &'a dyn Fn(&str) -> String,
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
    if tracked(&dir)? {
        return Err(format!(
            "relay: `{}` is tracked by git; remove it from the branch",
            relay::NOTE_FILE
        ));
    }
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
        patch: redact(&(slice.scrub)(&patch)),
        commands,
        open_questions: slice
            .note
            .open_questions
            .iter()
            .map(|q| redact(&(slice.scrub)(q)))
            .collect(),
        remaining: redact(&(slice.scrub)(&slice.note.remaining)),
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
