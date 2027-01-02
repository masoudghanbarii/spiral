//! What the Factory overview says of a project's line (#4959 K16, W94): its
//! runs, from their folders, and its versions, from the commits of its file.

use std::path::Path;
use std::process::Command;

use spiral_core::factory_line::engine::{How, What};
use spiral_core::factory_line::FILE_NAME;
use spiral_store::line_runs::LineRuns;

use crate::connect::project_of;

/// The most versions listed; the count is of all of them.
pub const LISTED: usize = 9;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overview {
    pub runs: usize,
    /// Runs that ended, and those of them that ended done.
    pub ended: usize,
    pub done: usize,
    /// Runs that have not ended and have a program driving them.
    pub running: usize,
    /// Runs whose record does not read.
    pub unreadable: usize,
    /// When the newest run started.
    pub last: Option<u64>,
    /// How many commits have changed the file.
    pub count: usize,
    /// The newest of them, newest first.
    pub versions: Vec<Version>,
    /// Why there are no versions to read.
    pub no_history: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// 1 is the first commit of the file.
    pub number: usize,
    pub hash: String,
    pub at: u64,
    pub subject: String,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| format!("git did not start: {error}"))?;
    match out.status.success() {
        true => String::from_utf8(out.stdout).map_err(|_| "git answered no text".into()),
        false => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

/// How many commits have changed the line's file; 0 with no history.
pub fn version_count(dir: &Path) -> usize {
    versions(dir).map_or(0, |all| all.len())
}

fn versions(dir: &Path) -> Result<Vec<Version>, String> {
    // A commit that removed the file is no version of it.
    let log = git(
        dir,
        &[
            "log",
            "--no-show-signature",
            "--diff-filter=d",
            "--format=%H%x09%ct%x09%s",
            "--",
            FILE_NAME,
        ],
    )?;
    let count = log.lines().count();
    let read = log.lines().enumerate().filter_map(|(at, line)| {
        let mut parts = line.splitn(3, '\t');
        Some(Version {
            number: count - at,
            hash: parts.next()?.to_string(),
            at: parts.next()?.parse().ok()?,
            subject: parts.next().unwrap_or_default().to_string(),
        })
    });
    Ok(read.collect())
}

/// The file as the commit `hash` has it.
pub fn version_text(dir: &Path, hash: &str) -> Result<String, String> {
    if hash.is_empty() || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("This is no commit.".into());
    }
    git(dir, &["show", &format!("{hash}:./{FILE_NAME}")])
}

/// Read the runs of the line `name` of the project in `dir`, and the versions
/// of its file.
pub fn overview(home: &Path, dir: &Path, name: &str) -> Result<Overview, String> {
    let project = project_of(dir)?;
    let runs = LineRuns::open(home);
    let mut out = Overview::default();
    for about in runs.all() {
        if about.parent.is_some() || about.project != project || about.line != name {
            continue;
        }
        out.runs += 1;
        out.last = out.last.max(Some(about.started));
        let Ok(events) = runs.events(&about.id) else {
            out.unreadable += 1;
            continue;
        };
        let ended = events.iter().rev().find_map(|event| match &event.what {
            What::Ended { how, .. } => Some(*how),
            _ => None,
        });
        match ended {
            Some(how) => {
                out.ended += 1;
                out.done += usize::from(how == How::Done);
            }
            None => out.running += usize::from(runs.driven(&about.id)),
        }
    }
    match versions(dir) {
        Ok(all) => {
            out.count = all.len();
            out.versions = all.into_iter().take(LISTED).collect();
        }
        Err(why) => out.no_history = Some(why),
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::factory_line::engine::Event;
    use spiral_store::line_runs::About;

    type Checked = Result<(), Box<dyn std::error::Error>>;

    fn commit(dir: &Path, text: &str, subject: &str) -> Checked {
        std::fs::write(dir.join(FILE_NAME), text)?;
        git(dir, &["add", FILE_NAME])?;
        git(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                subject,
            ],
        )?;
        Ok(())
    }

    #[test]
    fn runs_and_versions_are_what_was_recorded() -> Checked {
        let home = tempfile::tempdir()?;
        let dir = tempfile::tempdir()?;
        let empty = overview(home.path(), dir.path(), "ship")?;
        assert_eq!((empty.runs, empty.count), (0, 0));
        assert!(empty.no_history.is_some(), "no repository, no history");

        git(dir.path(), &["init", "-q"])?;
        commit(dir.path(), "one", "first line")?;
        commit(dir.path(), "two", "add a gate")?;
        let runs = LineRuns::open(home.path());
        let project = project_of(dir.path())?;
        for (id, started, how) in [
            ("a1", 10, Some(How::Done)),
            ("a2", 20, Some(How::Failed)),
            ("a3", 30, None),
        ] {
            let about = About {
                id: id.into(),
                line: "ship".into(),
                project: project.clone(),
                started,
                ..About::default()
            };
            runs.begin(&about, "a")?;
            if let Some(how) = how {
                let why = String::new();
                runs.add(id, |_| {
                    let what = What::Ended { how, why };
                    Ok((vec![Event { at: started, what }], ()))
                })??;
            }
        }
        let read = overview(home.path(), dir.path(), "ship")?;
        assert_eq!((read.runs, read.ended, read.done), (3, 2, 1));
        assert_eq!((read.running, read.last, read.count), (0, Some(30), 2));
        let newest = read.versions.first().ok_or("no version")?;
        assert_eq!((newest.number, newest.subject.as_str()), (2, "add a gate"));
        let oldest = read.versions.last().ok_or("no version")?;
        assert_eq!(version_text(dir.path(), &oldest.hash)?, "one");
        assert!(version_text(dir.path(), "HEAD; rm").is_err());
        // Nothing was written over the file.
        assert_eq!(std::fs::read_to_string(dir.path().join(FILE_NAME))?, "two");
        Ok(())
    }
}
