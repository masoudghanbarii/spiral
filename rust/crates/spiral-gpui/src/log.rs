//! Reads a work item's newest run log, a piece at a time.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use spiral_core::run_log::LogChunk;
use spiral_core::serde_json::Value;
use spiral_core::span::ItemRef;

use crate::desk::read_registry;

/// A run's log can reach many megabytes; reading starts this far from its
/// end.
const TAIL: u64 = 1024 * 1024;
/// The first line names the run and its repository.
const HEAD: u64 = 4096;

/// The item has a log, or may have one, and it cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreadable;

/// What the item's newest log gained since `next` in `file`. `Ok(None)`
/// when the item has no log; a chunk without lines when nothing is new.
pub fn read(
    dir: &Path,
    item: &ItemRef,
    file: &str,
    next: u64,
) -> Result<Option<LogChunk>, Unreadable> {
    match find(dir, item)? {
        Some(path) => chunk(&path, file, next).map(Some).ok_or(Unreadable),
        None => Ok(None),
    }
}

fn chunk(path: &Path, file: &str, next: u64) -> Option<LogChunk> {
    let name = path.to_string_lossy().into_owned();
    let length = std::fs::metadata(path).ok()?.len();
    // A new run's log, or one that was cut short, starts over.
    if name == file && next > 0 && next <= length {
        let (lines, used) = whole_lines(path, next, TAIL)?;
        return Some(LogChunk {
            file: name,
            from: next,
            next: next + used,
            cut: false,
            lines,
        });
    }
    if length <= TAIL {
        let (lines, used) = whole_lines(path, 0, TAIL)?;
        return Some(LogChunk {
            file: name,
            from: 0,
            next: used,
            cut: false,
            lines,
        });
    }
    let start = length - TAIL;
    let mut lines = plain_lines(path, start)?;
    let (tail, used) = whole_lines(path, start, TAIL)?;
    // The first one began before `start`.
    lines.extend(tail.into_iter().skip(1));
    Some(LogChunk {
        file: name,
        from: 0,
        next: start + used,
        cut: true,
        lines,
    })
}

/// The issue agent's own lines before `end`: they name the run and every
/// worktree it moved to.
fn plain_lines(path: &Path, end: u64) -> Option<Vec<String>> {
    let file = std::fs::File::open(path).ok()?;
    Some(
        BufReader::new(file.take(end))
            .split(b'\n')
            .map_while(Result::ok)
            .filter(|line| matches!(line.first(), Some(b'#' | 0x1b)))
            .map(|line| String::from_utf8_lossy(&line).into_owned())
            .collect(),
    )
}

/// The whole lines in at most `limit` bytes from `start`, and how many
/// bytes they took. A line still being written waits for the next read;
/// one longer than the limit is passed over.
fn whole_lines(path: &Path, start: u64, limit: u64) -> Option<(Vec<String>, u64)> {
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    let Some(end) = bytes.iter().rposition(|b| *b == b'\n') else {
        let passed = if bytes.len() as u64 == limit {
            limit
        } else {
            0
        };
        return Some((Vec::new(), passed));
    };
    let lines = String::from_utf8_lossy(&bytes[..end])
        .split('\n')
        .map(str::to_string)
        .collect();
    Some((lines, end as u64 + 1))
}

/// The log of the run in flight, or the newest finished one.
fn find(dir: &Path, item: &ItemRef) -> Result<Option<PathBuf>, Unreadable> {
    let repo = format!("{}/{}", item.owner, item.repo);
    let running = read_registry(dir).and_then(|registry| {
        registry
            .as_object()?
            .values()
            .filter(|entry| {
                entry.get("repo").and_then(Value::as_str) == Some(repo.as_str())
                    && entry.get("issue").and_then(Value::as_u64) == Some(item.issue)
            })
            .filter_map(|entry| entry.get("log")?.as_str().map(PathBuf::from))
            .find(|log| log.is_file())
    });
    if running.is_some() {
        return Ok(running);
    }
    // Names start with the run's start time, so the last one is newest.
    let suffix = format!("-{}-i{}.log", item.repo, item.issue);
    let runs = match std::fs::read_dir(dir.join("logs/runs")) {
        Ok(runs) => runs,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Unreadable),
    };
    let mut logs: Vec<PathBuf> = runs
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.to_string_lossy().ends_with(&suffix))
        .collect();
    logs.sort();
    // The name has no owner; the first line does.
    let named = format!(" repo {repo} ");
    for log in logs.into_iter().rev() {
        // One that will not open may be this item's newest: say so, rather
        // than show an older run or none.
        let (lines, _) = whole_lines(&log, 0, HEAD).ok_or(Unreadable)?;
        if lines.first().is_some_and(|line| line.contains(&named)) {
            return Ok(Some(log));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    type Tested = Result<(), Box<dyn std::error::Error>>;

    fn scratch(name: &str) -> std::io::Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("spiral-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("logs/runs"))?;
        Ok(dir)
    }

    #[test]
    fn a_growing_log_is_read_once_line_by_line() -> Tested {
        let dir = scratch("grow")?;
        let item = ItemRef::parse("o/r#3")?;
        assert_eq!(read(&dir, &item, "", 0), Ok(None));
        let runs = dir.join("logs/runs");
        // Another owner's repository of the same name, and newer.
        std::fs::write(runs.join("3-run9-r-i3.log"), "# run 9 repo x/r issue #3\n")?;
        std::fs::write(runs.join("1-run1-r-i3.log"), "# run 1 repo o/r issue #3\n")?;
        let log = runs.join("2-run2-r-i3.log");
        std::fs::write(&log, "# run 2 repo o/r issue #3\nhal")?;
        let first = read(&dir, &item, "", 0).ok().flatten().ok_or("no log")?;
        assert_eq!(first.file, log.to_string_lossy());
        assert_eq!(first.lines, ["# run 2 repo o/r issue #3"]);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&log)?
            .write_all(b"f\n")?;
        let second = read(&dir, &item, &first.file, first.next)
            .ok()
            .flatten()
            .ok_or("no log")?;
        assert_eq!(
            (second.from, second.lines),
            (first.next, vec!["half".into()])
        );
        let third = read(&dir, &item, &first.file, second.next)
            .ok()
            .flatten()
            .ok_or("no log")?;
        assert!(third.lines.is_empty());
        assert_eq!(third.next, second.next);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn a_long_log_starts_near_its_end() -> Tested {
        let dir = scratch("long")?;
        let item = ItemRef::parse("o/r#3")?;
        let line = format!("{{\"n\":\"{}\"}}\n", "x".repeat(1000));
        let text = format!(
            "# run 2 repo o/r issue #3\n{line}# handoff\n{}last\n",
            line.repeat(1500)
        );
        std::fs::write(dir.join("logs/runs/2-run2-r-i3.log"), &text)?;
        let chunk = read(&dir, &item, "", 0).ok().flatten().ok_or("no log")?;
        assert!(chunk.cut);
        assert_eq!(chunk.next, text.len() as u64);
        assert_eq!(chunk.lines[0], "# run 2 repo o/r issue #3");
        assert_eq!(chunk.lines[1], "# handoff");
        assert_eq!(chunk.lines[2], line.trim_end());
        assert_eq!(chunk.lines.last().map(String::as_str), Some("last"));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn a_log_that_cannot_be_read_is_not_an_absent_one() -> Tested {
        let dir = scratch("unreadable")?;
        let item = ItemRef::parse("o/r#3")?;
        // A folder where the log should be cannot be read as one.
        std::fs::create_dir(dir.join("logs/runs/1-run1-r-i3.log"))?;
        assert_eq!(read(&dir, &item, "", 0), Err(Unreadable));
        std::fs::remove_dir_all(dir.join("logs"))?;
        assert_eq!(read(&dir, &item, "", 0), Ok(None));
        std::fs::create_dir(dir.join("logs"))?;
        std::fs::write(dir.join("logs/runs"), "not a folder")?;
        assert_eq!(read(&dir, &item, "", 0), Err(Unreadable));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
