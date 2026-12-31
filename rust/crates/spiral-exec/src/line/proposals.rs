//! A person's answer to a proposed line, and the apply that follows it
//! (#4959 W91, W93). Apply checks the change again, refuses a file that is
//! no longer the one the proposal was made from, writes it and commits that
//! one file: the commit is the new version.

use std::fs;
use std::path::Path;
use std::process::Command;

use spiral_core::factory_line::proposal::{gate, Applied, Proposal, Status};
use spiral_core::factory_line::FILE_NAME;
use spiral_store::line_proposals::{self, write_line};

use crate::connect::project_of;

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| format!("git did not start: {error}"))?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        false => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

/// Who decides: the name git commits under, else the account's.
pub fn who(dir: &Path) -> String {
    git(dir, &["config", "user.name"])
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "unknown".into())
}

/// The proposals of the project in `dir`, newest first, and how many of the
/// files do not read.
pub fn of(home: &Path, dir: &Path) -> Result<(Vec<Proposal>, usize), String> {
    let project = project_of(dir)?;
    let all = line_proposals::all(home).map_err(|error| error.to_string())?;
    let mine = all.proposals.into_iter().filter(|p| p.project == project);
    Ok((mine.collect(), all.unreadable))
}

/// Approve or reject.
pub fn decide(home: &Path, id: &str, dir: &Path, approved: bool, now: u64) -> Result<(), String> {
    let by = who(dir);
    line_proposals::change(home, id, |one| one.decide(approved, &by, now))
}

/// Commit the factory file alone and say which commit holds it.
fn commit(dir: &Path, title: &str) -> Result<String, String> {
    git(dir, &["add", "--", FILE_NAME])?;
    let title = title.lines().next().unwrap_or_default();
    let message = format!("Factory line: {title}");
    git(dir, &["commit", "-m", &message, "--", FILE_NAME])?;
    git(dir, &["rev-parse", "HEAD"])
}

/// Apply an approved proposal to the project in `dir`.
pub fn apply(home: &Path, id: &str, dir: &Path, now: u64) -> Result<Applied, String> {
    let project = project_of(dir)?;
    let by = who(dir);
    line_proposals::change(home, id, |one| {
        if one.project != project {
            return Err("It was made for another project.".into());
        }
        if one.status() != Status::Approved {
            return Err("Only an approved proposal can be applied.".into());
        }
        if let Some(why) = gate(&one.base, &one.text).first() {
            return Err(format!("The checks before apply fail: {why}"));
        }
        let disk = fs::read_to_string(dir.join(FILE_NAME))
            .map_err(|error| format!("The file cannot be read: {error}"))?;
        // The new text already there is an apply that was cut off.
        if disk != one.text {
            if disk != one.base {
                return Err(
                    "The file changed since this proposal was made. Nothing was written; \
                     reject it and let the analysis propose again."
                        .into(),
                );
            }
            write_line(dir, &one.text)
                .map_err(|error| format!("The file cannot be written: {error}"))?;
        }
        let (commit, note) = match commit(dir, &one.title) {
            Ok(hash) => (Some(hash), None),
            Err(why) => (None, Some(why)),
        };
        let applied = Applied {
            by,
            at: now,
            commit,
            note,
        };
        one.applied = Some(applied.clone());
        Ok(applied)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::factory_line::draft::TEMPLATES;

    type Checked = Result<(), Box<dyn std::error::Error>>;

    fn repo(text: &str) -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "Tess"],
            &["config", "user.email", "t@example.com"],
            &["config", "commit.gpgsign", "false"],
        ] {
            git(dir.path(), args)?;
        }
        fs::write(dir.path().join(FILE_NAME), text)?;
        commit(dir.path(), "first")?;
        Ok(dir)
    }

    fn proposal(dir: &Path, id: &str, base: &str, text: &str) -> Result<Proposal, String> {
        Ok(Proposal {
            id: id.into(),
            project: project_of(dir)?,
            signature: "s".into(),
            title: "Say more".into(),
            reasoning: "because".into(),
            base: base.into(),
            text: text.into(),
            created: 1,
            decision: None,
            applied: None,
        })
    }

    #[test]
    fn only_an_approved_change_of_the_same_file_is_applied_and_versioned() -> Checked {
        let base = TEMPLATES.first().map_or("", |(_, text)| text);
        let text = base.replace("# Canvas and file", "# The canvas and the file");
        let (home, dir) = (tempfile::tempdir()?, repo(base)?);
        let (home, dir) = (home.path(), dir.path());
        line_proposals::add(home, &proposal(dir, "one", base, &text)?)?;
        assert!(apply(home, "one", dir, 5).is_err(), "not approved yet");
        decide(home, "one", dir, true, 6)?;
        // Someone changed the file: nothing is written.
        fs::write(dir.join(FILE_NAME), "mine")?;
        assert!(apply(home, "one", dir, 7).is_err_and(|why| why.contains("changed")));
        assert_eq!(fs::read_to_string(dir.join(FILE_NAME))?, "mine");
        fs::write(dir.join(FILE_NAME), base)?;
        let applied = apply(home, "one", dir, 8)?;
        assert_eq!(fs::read_to_string(dir.join(FILE_NAME))?, text);
        assert_eq!(applied.by, "Tess");
        let head = git(dir, &["rev-parse", "HEAD"])?;
        assert_eq!(applied.commit.as_deref(), Some(head.as_str()));
        assert_eq!(git(dir, &["rev-list", "--count", "HEAD"])?, "2");
        assert!(apply(home, "one", dir, 9).is_err(), "once");
        // What is kept survives a restart.
        let (kept, _) = of(home, dir)?;
        assert_eq!(kept.first().map(Proposal::status), Some(Status::Applied));
        Ok(())
    }

    #[test]
    fn a_change_that_weakens_the_line_is_not_applied() -> Checked {
        let base = TEMPLATES.first().map_or("", |(_, text)| text);
        let text = base.replace("rounds: 3", "rounds: 30");
        let (home, dir) = (tempfile::tempdir()?, repo(base)?);
        let (home, dir) = (home.path(), dir.path());
        line_proposals::add(home, &proposal(dir, "one", base, &text)?)?;
        decide(home, "one", dir, true, 6)?;
        assert!(apply(home, "one", dir, 7).is_err_and(|why| why.contains("rounds")));
        assert_eq!(fs::read_to_string(dir.join(FILE_NAME))?, base);
        Ok(())
    }
}
