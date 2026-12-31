//! A person's answer to a proposed line, and the apply that follows it
//! (#4959 W91, W93). Apply checks the change again, refuses a file that is
//! no longer the one the proposal was made from, writes it and commits that
//! one file: the commit is the new version.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

use spiral_core::factory_line::proposal::{gate, shown_diff, Applied, Mark, Proposal, Status};
use spiral_core::factory_line::FILE_NAME;
use spiral_store::line_proposals::{self, write_line};

use crate::connect::project_of;

/// What git printed, as it printed it. A refusal it explains on standard
/// output only is said too.
fn git_raw(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| format!("git did not start: {error}"))?;
    let said = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    if out.status.success() {
        return Ok(said(&out.stdout));
    }
    let why = said(&out.stderr).trim().to_string();
    Err(match why.is_empty() {
        true => said(&out.stdout).trim().to_string(),
        false => why,
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_raw(dir, args).map(|out| out.trim().to_string())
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

/// The factory file as the last commit holds it; `None` when it holds none.
fn committed(dir: &Path) -> Option<String> {
    git_raw(dir, &["show", &format!("HEAD:./{FILE_NAME}")]).ok()
}

/// Why `one` may not be applied to the project in `dir`, whose file now reads
/// `disk`. The view shows this and apply obeys it.
fn blocked(dir: &Path, one: &Proposal, disk: Option<&str>) -> Vec<String> {
    let mut why = gate(&one.base, &one.text);
    let head = committed(dir);
    // The new text already there is an apply that was cut off.
    let cut = one.status() == Status::Approved && disk == Some(one.text.as_str());
    if !cut && disk != Some(one.base.as_str()) {
        why.push("The file changed since this was proposed.".into());
    }
    // Committing the new text would take the person's own edits with it.
    if head.as_deref() != Some(one.base.as_str()) && head.as_deref() != Some(one.text.as_str()) {
        why.push(format!(
            "`{FILE_NAME}` had changes that are not committed when this was proposed. \
             Commit them first."
        ));
    }
    why
}

/// One proposal that waits, what it would change and why it may not be applied.
#[derive(Debug, Clone)]
pub struct Proposed {
    pub one: Proposal,
    pub blocked: Vec<String>,
    /// The rows of the diff; `None` stands for lines left out. Empty when the
    /// change is too large to show, which also blocks it.
    pub rows: Vec<Option<(Mark, String)>>,
}

/// The proposals of one project, as a view lists them.
#[derive(Debug, Clone, Default)]
pub struct Proposals {
    pub open: Vec<Proposed>,
    pub past: Vec<Proposal>,
    pub unreadable: usize,
}

impl Proposals {
    /// The one that is shown in full: the chosen one, else the newest.
    pub fn shown(&self, chosen: Option<&str>) -> Option<&Proposed> {
        self.open
            .iter()
            .find(|open| Some(open.one.id.as_str()) == chosen)
            .or_else(|| self.open.first())
    }
}

/// The proposals of the project in `dir`, split into those that wait and
/// those decided. This reads files and runs git: not for a frame's drawing.
pub fn listing(home: &Path, dir: &Path) -> Result<Proposals, String> {
    let (all, unreadable) = of(home, dir)?;
    let disk = match fs::read_to_string(dir.join(FILE_NAME)) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    let mut out = Proposals {
        unreadable,
        ..Proposals::default()
    };
    for one in all {
        if !one.open() {
            out.past.push(one);
            continue;
        }
        let mut why = blocked(dir, &one, disk.as_deref());
        let rows = shown_diff(&one.base, &one.text);
        if rows.is_none() {
            why.push("The change is too large to show, so it cannot be approved.".into());
        }
        out.open.push(Proposed {
            one,
            blocked: why,
            rows: rows.unwrap_or_default(),
        });
    }
    Ok(out)
}

/// Commit the factory file alone and say which commit holds it. A commit that
/// fails leaves nothing staged.
fn commit(dir: &Path, title: &str) -> Result<String, String> {
    let title = title.lines().next().unwrap_or_default();
    let message = format!("Factory line: {title}");
    git(dir, &["add", "--", FILE_NAME])?;
    // Nothing staged against the last commit: it holds this text already.
    if git(
        dir,
        &["diff", "--cached", "--quiet", "HEAD", "--", FILE_NAME],
    )
    .is_err()
    {
        if let Err(why) = git(dir, &["commit", "-m", &message, "--", FILE_NAME]) {
            let _ = git(dir, &["reset", "-q", "--", FILE_NAME]);
            return Err(why);
        }
    }
    git(dir, &["rev-parse", "HEAD"])
}

/// Apply an approved proposal to the project in `dir`. It stays approved, to
/// be applied again, when the commit fails.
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
        let disk = fs::read_to_string(dir.join(FILE_NAME))
            .map_err(|error| format!("The file cannot be read: {error}"))?;
        if let Some(why) = blocked(dir, one, Some(&disk)).first() {
            return Err(format!("Nothing was written. {why}"));
        }
        if disk != one.text {
            write_line(dir, &one.text)
                .map_err(|error| format!("The file cannot be written: {error}"))?;
        }
        let commit = commit(dir, &one.title)
            .map_err(|why| format!("The file is written but not committed, apply again: {why}"))?;
        let applied = Applied {
            by,
            at: now,
            commit,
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
        assert_eq!(applied.commit, head);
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

    #[test]
    fn a_commit_that_fails_leaves_nothing_staged_and_can_be_tried_again() -> Checked {
        let base = TEMPLATES.first().map_or("", |(_, text)| text);
        let text = base.replace("# Canvas and file", "# The canvas and the file");
        let (home, dir) = (tempfile::tempdir()?, repo(base)?);
        let (home, dir) = (home.path(), dir.path());
        line_proposals::add(home, &proposal(dir, "one", base, &text)?)?;
        decide(home, "one", dir, true, 6)?;
        // A lock on the branch lets `add` through and stops the commit.
        let branch = git(dir, &["symbolic-ref", "HEAD"])?;
        let lock = dir.join(".git").join(format!("{branch}.lock"));
        fs::write(&lock, "")?;
        assert!(apply(home, "one", dir, 7).is_err_and(|why| why.contains("apply again")));
        assert_eq!(git(dir, &["diff", "--cached", "--name-only"])?, "");
        let (kept, _) = of(home, dir)?;
        assert_eq!(kept.first().map(Proposal::status), Some(Status::Approved));
        fs::remove_file(&lock)?;
        apply(home, "one", dir, 8)?;
        assert_eq!(git(dir, &["rev-list", "--count", "HEAD"])?, "2");
        Ok(())
    }

    #[test]
    fn edits_not_committed_when_proposed_are_never_committed_with_it() -> Checked {
        let first = TEMPLATES.first().map_or("", |(_, text)| text);
        let mine = format!("{first}# mine, not committed\n");
        let text = mine.replace("# Canvas and file", "# The canvas and the file");
        let (home, dir) = (tempfile::tempdir()?, repo(first)?);
        let (home, dir) = (home.path(), dir.path());
        fs::write(dir.join(FILE_NAME), &mine)?;
        line_proposals::add(home, &proposal(dir, "one", &mine, &text)?)?;
        decide(home, "one", dir, true, 6)?;
        let listed = listing(home, dir)?;
        let why = listed.open.first().map(|open| open.blocked.join(" "));
        assert!(why.is_some_and(|why| why.contains("not committed")));
        assert!(apply(home, "one", dir, 7).is_err_and(|why| why.contains("not committed")));
        assert_eq!(fs::read_to_string(dir.join(FILE_NAME))?, mine);
        assert_eq!(git(dir, &["rev-list", "--count", "HEAD"])?, "1");
        Ok(())
    }
}
