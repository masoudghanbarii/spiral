//! Reads what a work item changed: its run's worktree, or its pull request.
//! Nothing here writes: git runs without its optional locks, so a run at
//! work in the same folder is never in its way.

use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use spiral_core::branch_status::BranchStatus;
use spiral_core::ci_poll::{ending, Ending};
use spiral_core::run_diff::{frozen_paths, Change, CheckState, PullFacts};
use spiral_core::serde_json::{self, Value};
use spiral_core::span::ItemRef;

/// New files shown beside the tracked changes.
pub const MAX_NEW_FILES: usize = 50;

/// Where a repository declares its frozen paths.
const DEFINITION: &str = "factory/factory.toml";

/// How long one `git` or `gh` call may take before the read gives up.
const LIMIT: Duration = Duration::from_secs(30);

/// One read of an item's change.
pub struct Reading {
    /// The live branch of the run's worktree (issue #4687); `None` when no
    /// run's worktree was asked about.
    pub branch: Option<Result<BranchStatus, String>>,
    /// `None` when the item has neither a worktree nor a pull request.
    pub change: Result<Option<Change>, String>,
}

/// `frozen` is what an earlier read of this item learned, so GitHub is asked
/// for a pull request's definition once.
pub fn read(
    item: &ItemRef,
    worktree: Option<&str>,
    pull: Option<u64>,
    frozen: Option<Vec<String>>,
) -> Reading {
    let dir = worktree.map(Path::new);
    let branch = dir.map(spiral_exec::branch_status::read);
    let change = match (dir, &branch) {
        (Some(_), Some(Err(e))) => Err(e.clone()),
        // A folder that is no worktree would show the checkout around it.
        (Some(dir), Some(Ok(status)))
            if !matches!(
                status,
                BranchStatus::MissingPath | BranchStatus::NotRepository
            ) =>
        {
            worktree_change(dir).map(Some)
        }
        _ => pulled_change(item, pull, frozen),
    };
    Reading { branch, change }
}

fn pulled_change(
    item: &ItemRef,
    pull: Option<u64>,
    frozen: Option<Vec<String>>,
) -> Result<Option<Change>, String> {
    let repo = format!("{}/{}", item.owner, item.repo);
    let number = match pull {
        Some(number) => Some(number),
        None => find_pull(&repo, item.issue)?,
    };
    number
        .map(|number| pull_change(&repo, number, frozen))
        .transpose()
}

pub(crate) fn text(mut command: Command) -> Result<String, String> {
    let output = run(&mut command)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let error = String::from_utf8_lossy(&output.stderr);
    Err(error
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("the command failed")
        .to_string())
}

fn run(command: &mut Command) -> Result<Output, String> {
    spiral_exec::branch_status::output_within(command, LIMIT)
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.quotePath=false"])
        .args(args);
    command
}

const PLAIN: [&str; 4] = ["diff", "--no-ext-diff", "--no-textconv", "--no-color"];

/// Everything in the worktree since it left the default branch, committed
/// or not.
fn worktree_change(dir: &Path) -> Result<Change, String> {
    let default = text(git(
        dir,
        &["rev-parse", "--abbrev-ref", "refs/remotes/origin/HEAD"],
    ))
    .map(|name| name.trim().to_string())
    .or_else(|_| {
        text(git(dir, &["rev-parse", "--verify", "-q", "origin/master"]))
            .map(|_| "origin/master".to_string())
    })
    .unwrap_or_else(|_| "origin/main".to_string());
    let base = text(git(dir, &["merge-base", "HEAD", &default]))?;
    let mut change = since(dir, base.trim())?.0;
    change.latest = latest_written(dir, &change);
    Ok(change)
}

/// What `dir`'s checkout holds that is not committed, staged or not, and new
/// files too; and how many new files are past the ones shown.
pub fn local_change(dir: &Path) -> Result<(Change, usize), String> {
    let root = root(dir)?;
    // Before the first commit, everything is compared with the empty tree.
    let base = match text(git(&root, &["rev-parse", "--verify", "-q", "HEAD"])) {
        Ok(_) => "HEAD".to_string(),
        Err(_) => text(git(&root, &["hash-object", "-t", "tree", "/dev/null"]))?,
    };
    since(&root, base.trim())
}

/// The top of the checkout `dir` is in.
pub fn root(dir: &Path) -> Result<std::path::PathBuf, String> {
    let top = text(git(dir, &["rev-parse", "--show-toplevel"]))?;
    Ok(top.trim_end_matches('\n').into())
}

/// The new files git does not ignore, from the top of the checkout.
pub fn new_files(root: &Path) -> Result<Vec<String>, String> {
    let new = text(git(root, &["ls-files", "--others", "--exclude-standard"]))?;
    Ok(new.lines().map(str::to_string).collect())
}

fn since(dir: &Path, base: &str) -> Result<(Change, usize), String> {
    // The base's definition: a run cannot unfreeze a path it edits.
    let definition = format!("{base}:{DEFINITION}");
    let frozen = text(git(dir, &["show", &definition]))
        .map(|definition| frozen_paths(&definition))
        .unwrap_or_default();
    let mut args = PLAIN.to_vec();
    args.push(base);
    let mut diff = text(git(dir, &args))?;
    let new = new_files(dir)?;
    for path in new.iter().take(MAX_NEW_FILES) {
        let mut args = PLAIN.to_vec();
        args.extend(["--no-index", "--", "/dev/null", path]);
        // Exit code 1 only says that the two differ.
        diff.push_str(&String::from_utf8_lossy(&run(&mut git(dir, &args))?.stdout));
    }
    // The branch is the live read's to tell (`Reading::branch`).
    let change = Change::guarded(None, None, &diff, Some(frozen));
    Ok((change, new.len().saturating_sub(MAX_NEW_FILES)))
}

/// The card of the file written last; a deleted file has no time.
fn latest_written(dir: &Path, change: &Change) -> Option<usize> {
    let cards = change.cards.iter().enumerate();
    cards
        .filter_map(|(at, card)| {
            let written = std::fs::symlink_metadata(dir.join(&card.title)).ok()?;
            Some((written.modified().ok()?, at))
        })
        .max()
        .map(|(_, at)| at)
}

/// The frozen paths on the pull request's base branch; `None` when GitHub
/// did not say, none when the repository has no definition.
fn pull_frozen(repo: &str, base: &str) -> Option<Vec<String>> {
    let path = format!("repos/{repo}/contents/{DEFINITION}?ref={base}");
    let raw = "Accept: application/vnd.github.raw+json";
    match text(gh(&["api", &path, "-H", raw])) {
        Ok(definition) => Some(frozen_paths(&definition)),
        Err(error) => error.contains("HTTP 404").then(Vec::new),
    }
}

fn gh(args: &[&str]) -> Command {
    let mut command = Command::new("gh");
    command.args(args);
    command
}

/// The newest pull request with `#<issue>` in its title: the issue agent
/// ends every title with its issue.
fn find_pull(repo: &str, issue: u64) -> Result<Option<u64>, String> {
    let search = format!("{issue} in:title");
    let list = text(gh(&[
        "pr",
        "list",
        "--repo",
        repo,
        "--state",
        "all",
        "--search",
        &search,
        "--json",
        "number,title",
    ]))?;
    Ok(newest_pull_for(&list, issue))
}

fn newest_pull_for(list: &str, issue: u64) -> Option<u64> {
    let list: Vec<Value> = serde_json::from_str(list).ok()?;
    let named = format!("#{issue}");
    list.iter()
        .filter(|pull| {
            let title = pull.get("title").and_then(Value::as_str).unwrap_or("");
            // `#12` is not `#123`.
            title
                .match_indices(&named)
                .any(|(at, _)| !title[at + named.len()..].starts_with(|c: char| c.is_ascii_digit()))
        })
        .filter_map(|pull| pull.get("number")?.as_u64())
        .max()
}

fn pull_change(repo: &str, number: u64, frozen: Option<Vec<String>>) -> Result<Change, String> {
    let id = number.to_string();
    let facts = text(gh(&[
        "pr",
        "view",
        &id,
        "--repo",
        repo,
        "--json",
        "number,title,state,isDraft,headRefName,baseRefName,statusCheckRollup",
    ]))?;
    let (branch, pull) = parse_pull(&facts).ok_or("gh answered in an unknown shape")?;
    let diff = text(gh(&["pr", "diff", &id, "--repo", repo, "--color", "never"]))?;
    let frozen = frozen.or_else(|| {
        let facts: Value = serde_json::from_str(&facts).ok()?;
        pull_frozen(repo, facts.get("baseRefName")?.as_str()?)
    });
    Ok(Change::guarded(branch, Some(pull), &diff, frozen))
}

fn parse_pull(json: &str) -> Option<(Option<String>, PullFacts)> {
    let pull: Value = serde_json::from_str(json).ok()?;
    let word = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|word| !word.is_empty())
            .map(str::to_string)
    };
    let draft = pull.get("isDraft").and_then(Value::as_bool) == Some(true);
    let state = word(&pull, "state")?.to_lowercase();
    let rollup = pull.get("statusCheckRollup").and_then(Value::as_array);
    let checks = spiral_core::ci_poll::newest_checks(rollup.map_or(&[], Vec::as_slice))
        .into_iter()
        .filter_map(|check| {
            let name = word(check, "name").or_else(|| word(check, "context"))?;
            // A check run has a conclusion once it ended; a status a state.
            let ended = word(check, "conclusion").or_else(|| word(check, "state"));
            let state = match ending(ended.as_deref().unwrap_or("")) {
                Ending::Passed | Ending::Neutral => CheckState::Passed,
                Ending::Running => CheckState::Running,
                Ending::Failed => CheckState::Failed,
            };
            Some((name, state))
        })
        .collect();
    Some((
        word(&pull, "headRefName"),
        PullFacts {
            number: pull.get("number")?.as_u64()?,
            title: word(&pull, "title").unwrap_or_default(),
            state: if draft && state == "open" {
                "draft".into()
            } else {
                state
            },
            checks,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Tested = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn a_worktree_shows_committed_edited_and_new_files() -> Tested {
        let dir = std::env::temp_dir().join(format!("spiral-change-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let run = |args: &[&str]| {
            let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
            let args: Vec<&str> = identity.iter().chain(args).copied().collect();
            text(git(&dir, &args))
        };
        run(&["init", "-q", "-b", "work"])?;
        std::fs::write(dir.join("a.txt"), "one\n")?;
        std::fs::create_dir_all(dir.join("factory"))?;
        std::fs::write(dir.join(DEFINITION), "[frozen]\npaths = [\"b.txt\"]\n")?;
        run(&["add", "."])?;
        run(&["commit", "-qm", "base"])?;
        run(&["update-ref", "refs/remotes/origin/master", "HEAD"])?;
        std::fs::write(dir.join("b.txt"), "two\n")?;
        run(&["add", "."])?;
        run(&["commit", "-qm", "more"])?;
        std::fs::write(dir.join("a.txt"), "uno\n")?;
        std::fs::write(dir.join("c.txt"), "three\n")?;
        let change = worktree_change(&dir)?;
        assert_eq!(change.summary(), "+3 -1 · 3 files");
        let titles: Vec<&str> = change
            .cards
            .iter()
            .map(|card| card.title.as_str())
            .collect();
        assert_eq!(titles, ["a.txt", "b.txt", "c.txt"]);
        assert_eq!(change.cards[1].meta, "frozen · new · +1 -0");
        // The file written last is the one to follow.
        let later = std::time::SystemTime::now() + Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(dir.join("a.txt"))?
            .set_modified(later)?;
        assert_eq!(worktree_change(&dir)?.latest, Some(0));
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn a_title_names_its_issue_whole() {
        let list = r#"[{"number":7,"title":"Fix (#12)"},{"number":9,"title":"Other (#123)"},
            {"number":8,"title":"Again (#12)"}]"#;
        assert_eq!(newest_pull_for(list, 12), Some(8));
        assert_eq!(newest_pull_for(list, 1), None);
    }

    #[test]
    fn checks_that_have_not_ended_are_running() -> Tested {
        let json = r#"{"number":7,"title":"Fix","state":"OPEN","isDraft":true,"headRefName":"fix",
            "statusCheckRollup":[{"name":"a","conclusion":"SUCCESS"},{"name":"b","conclusion":""},
            {"context":"c","state":"FAILURE"}]}"#;
        let (branch, pull) = parse_pull(json).ok_or("no pull")?;
        assert_eq!(branch.as_deref(), Some("fix"));
        assert_eq!(pull.state, "draft");
        let rerun = r#"{"number":7,"state":"OPEN","statusCheckRollup":[
            {"name":"a","conclusion":"CANCELLED","startedAt":"2026-12-01T10:00:00Z"},
            {"name":"a","conclusion":"SUCCESS","startedAt":"2026-12-01T11:00:00Z"}]}"#;
        let (_, rerun) = parse_pull(rerun).ok_or("no pull")?;
        assert_eq!(rerun.checks, [("a".to_string(), CheckState::Passed)]);
        let states: Vec<CheckState> = pull.checks.iter().map(|(_, state)| *state).collect();
        assert_eq!(
            states,
            [CheckState::Passed, CheckState::Running, CheckState::Failed]
        );
        Ok(())
    }
}
