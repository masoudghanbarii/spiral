//! The run's own worktree, and git as a run needs it: without a prompt,
//! without the project's hooks, and with a key only for the one call that
//! needs it.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use spiral_core::factory_line::work;
use spiral_core::redact::redact;
use spiral_store::connections;

use super::Trouble;
use crate::harness::Group;

/// How long one git command may take, and how long one that asks a server.
const LIMIT: Duration = Duration::from_secs(600);
const FAR: Duration = Duration::from_secs(300);
/// How long what git started may hold its pipes after git's own end.
pub const LEFT: Duration = Duration::from_secs(1);

/// The git setting that names the remote a project's lines work with.
const CHOSEN: &str = "spiral.remote";

/// The remote a run fetches from and whose address it pushes to (issue
/// #4989): the one `spiral.remote` names, else `origin`, else the only one
/// there is. `None` where the project has no remote. It never chooses between
/// two.
pub fn remote(project: &Path) -> Result<Option<String>, String> {
    let listed = git(project, &["remote"]).unwrap_or_default();
    // `.` means this repository itself, not a server.
    let usable: Vec<&str> = listed
        .lines()
        .filter(|name| *name != "." && !name.starts_with('-'))
        .filter(|name| git(project, &["remote", "get-url", name]).is_ok_and(|url| url != "."))
        .collect();
    let chosen = git(project, &["config", "--get", CHOSEN]).unwrap_or_default();
    let wanted = match chosen.as_str() {
        "" => "origin",
        chosen => chosen,
    };
    if usable.contains(&wanted) {
        return Ok(Some(wanted.to_string()));
    }
    if chosen.is_empty() {
        if let [only] = usable[..] {
            return Ok(Some(only.to_string()));
        }
        if listed.lines().all(|name| name == ".") {
            return Ok(None);
        }
    }
    Err(format!(
        "The project has no usable remote `{wanted}`. Name one with `git config {CHOSEN} <name>`."
    ))
}

/// The word for a project's code home and its name there. Both are empty
/// where the project has none.
pub fn home(project: &Path, spiral: &Path) -> (String, String) {
    let Ok(Some(name)) = remote(project) else {
        return Default::default();
    };
    // As it is written; else as the person's own short names for hosts read.
    let written = git(project, &["config", "--get", &format!("remote.{name}.url")]);
    let read = |url: Result<String, String>| url.ok().and_then(|url| work::remote(&url));
    let full = || read(git(project, &["remote", "get-url", &name]));
    let known = |found: &(String, String)| found.0.contains('.');
    let Some((host, repo)) = read(written).filter(known).or_else(full) else {
        return Default::default();
    };
    let all = connections::read(spiral).unwrap_or_default();
    let own = all.get("gitlab").and_then(|one| one.host.as_deref());
    let code = match host.as_str() {
        "github.com" | "ssh.github.com" => "github",
        "gitlab.com" => "gitlab",
        host if own == Some(host) => "gitlab",
        _ => return Default::default(),
    };
    (code.into(), repo)
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    git_within(dir, args, &[], LIMIT, &|| false)
}

/// Git that asks a server, which may never answer. `config` goes by the
/// environment: an argument shows in the list of processes.
pub fn git_far(
    dir: &Path,
    args: &[&str],
    config: &[(String, String)],
    stop: &dyn Fn() -> bool,
) -> Result<String, String> {
    git_within(dir, args, config, FAR, stop)
}

fn git_within(
    dir: &Path,
    args: &[&str],
    config: &[(String, String)],
    limit: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<String, String> {
    git_heard(dir, args, config, limit, stop).map_err(|(short, _)| short)
}

/// As `git_within`. A failure also brings all that git and its helpers said:
/// the last line alone often does not tell why.
fn git_heard(
    dir: &Path,
    args: &[&str],
    config: &[(String, String)],
    limit: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<String, (String, String)> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        // The project's hooks are for the person's own commits.
        .args(["-c", "core.hooksPath=/dev/null"])
        // A folder that says it is a repository of its own may name programs
        // in its settings: git must not look into one, nor ask a watcher.
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "diff.ignoreSubmodules=dirty"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        // What a failure says is read, so it is not translated.
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_COUNT", config.len().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // So its helpers, such as ssh, end with it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_TRACE",
        "GIT_CURL_VERBOSE",
    ] {
        command.env_remove(name);
    }
    for (at, (key, value)) in config.iter().enumerate() {
        command.env(format!("GIT_CONFIG_KEY_{at}"), key);
        command.env(format!("GIT_CONFIG_VALUE_{at}"), value);
    }
    let mut child = command
        .spawn()
        .map_err(|error| (format!("git did not start: {error}"), String::new()))?;
    let (output, errors) = (read(child.stdout.take()), read(child.stderr.take()));
    let name = args.first().unwrap_or(&"");
    let end = Instant::now() + limit;
    let mut nap = Duration::from_millis(1);
    let status = loop {
        let ended = child.try_wait();
        if let Some(status) = ended.map_err(|error| (error.to_string(), String::new()))? {
            break status;
        }
        let late = Instant::now() >= end;
        if late || stop() {
            drop(Group(child));
            let why = match late {
                true => format!("git {name}: no end after {} minutes", limit.as_secs() / 60),
                false => format!("git {name}: it was stopped"),
            };
            return Err((why, String::new()));
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(50));
    };
    let end = Instant::now() + LEFT;
    let (output, errors) = (output.text(end), errors.text(end));
    if Instant::now() >= end {
        // A helper that outlives git, such as ssh.
        drop(Group(child));
    }
    if status.success() {
        return Ok(output.trim_end().to_string());
    }
    let last = errors.lines().rev().find(|line| !line.trim().is_empty());
    let clean = |text: &str| redact(&without_userinfo(text));
    let short = format!("git {name}: {}", clean(last.unwrap_or("it failed")));
    Err((short, clean(errors.trim())))
}

/// An address may carry a name and a password. Neither is kept.
fn without_userinfo(text: &str) -> String {
    let mut parts = text.split("://");
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let ends = |c: char| c.is_whitespace() || "/?#'\"".contains(c);
        let host = &part[..part.find(ends).unwrap_or(part.len())];
        let from = host.rfind('@').map_or(0, |at| at + 1);
        out.push_str("://");
        out.push_str(&part[from..]);
    }
    out
}

/// What a pipe has brought so far, read beside the waiting: a full one would
/// hold git up.
pub struct Pipe {
    text: Arc<Mutex<Vec<u8>>>,
    reader: std::thread::JoinHandle<()>,
}

pub fn read(pipe: Option<impl Read + Send + 'static>) -> Pipe {
    let text = Arc::new(Mutex::new(Vec::new()));
    let into = text.clone();
    let reader = std::thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut part = [0; 8192];
        while let Ok(size @ 1..) = pipe.read(&mut part) {
            let mut text = into.lock().unwrap_or_else(PoisonError::into_inner);
            text.extend_from_slice(&part[..size]);
        }
    });
    Pipe { text, reader }
}

impl Pipe {
    /// All it brought. Something git started may keep it open after git's own
    /// end, so there is a limit.
    pub fn text(&self, end: Instant) -> String {
        while !self.reader.is_finished() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        let text = self.text.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&text).into_owned()
    }
}

/// A run's worktree, and what it stands on.
#[derive(Debug, Clone)]
pub struct Tree {
    pub dir: PathBuf,
    /// The branch the work goes to, such as `main`.
    pub onto: String,
    /// The commit the work began at.
    pub base: String,
    pub branch: String,
}

/// How many worktrees one program makes at once. Each is a fetch and a
/// checkout, and lines run lines side by side.
pub(super) const MOST_MAKING: usize = 4;

/// The worktrees being made now.
#[derive(Debug, Default)]
pub struct Making(Mutex<BTreeSet<PathBuf>>);

/// A worktree's turn to be made. It ends when this is dropped.
struct Turn<'a>(&'a Making, PathBuf);

impl Making {
    fn held(&self) -> MutexGuard<'_, BTreeSet<PathBuf>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` when `made` says there is nothing left to make. One worktree
    /// is made once at a time, and at most `MOST_MAKING` are made at once.
    fn turn(&self, dir: &Path, made: impl Fn() -> bool) -> Result<Option<Turn<'_>>, Trouble> {
        let mut held = self.held();
        let wait = |why: String| Err(Trouble::Blocked(vec![why]));
        // Asked first: a worktree half made looks like a whole one.
        if held.contains(dir) {
            return wait("Another step makes this worktree.".into());
        }
        if made() {
            return Ok(None);
        }
        if held.len() >= MOST_MAKING {
            return wait(format!(
                "{MOST_MAKING} worktrees are being made. This one waits for its turn."
            ));
        }
        held.insert(dir.to_path_buf());
        Ok(Some(Turn(self, dir.to_path_buf())))
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.held().remove(&self.1);
    }
}

/// A longer template would crowd the agent's words out of the host's limit.
const TEMPLATE_MOST: usize = 20_000;

impl Tree {
    /// The project's pull request template where the work began, so a run
    /// cannot write its own. `hub` is GitHub; else GitLab.
    pub fn template(&self, hub: bool) -> Option<String> {
        let places: &[(&str, &str)] = match hub {
            true => &[
                (".github/", "pull_request_template.md"),
                ("", "pull_request_template.md"),
                ("docs/", "pull_request_template.md"),
            ],
            false => &[(".gitlab/merge_request_templates/", "default.md")],
        };
        let all = git(&self.dir, &["ls-tree", "-r", "--name-only", &self.base]).ok()?;
        let path = places.iter().find_map(|(folder, name)| {
            all.lines().find(|path| {
                path.strip_prefix(folder)
                    .is_some_and(|rest| rest.eq_ignore_ascii_case(name))
            })
        })?;
        let text = git(&self.dir, &["show", &format!("{}:{path}", self.base)]).ok()?;
        (!text.trim().is_empty() && text.len() <= TEMPLATE_MOST).then_some(text)
    }

    /// The run's worktree, made when it is not there yet.
    pub fn of(
        making: &Making,
        folder: &Path,
        project: &Path,
        (line, id): (&str, &str),
        remote: &str,
        stop: &dyn Fn() -> bool,
        lost: &dyn Fn(&str),
    ) -> Result<Tree, Trouble> {
        let short: String = id.chars().take(8).collect();
        let branch = format!("spiral/{line}-{short}");
        Tree::named(making, folder, project, "tree", branch, &|| {
            start(project, remote, stop, lost)
        })
    }

    /// A second worktree for what comes after the merge, from `base`.
    pub fn after(
        making: &Making,
        folder: &Path,
        project: &Path,
        first: &Tree,
        base: &str,
    ) -> Result<Tree, Trouble> {
        let branch = format!("{}-docs", first.branch);
        let from = || Ok((first.onto.clone(), base.to_string()));
        Tree::named(making, folder, project, "docs", branch, &from)
    }

    fn named(
        making: &Making,
        folder: &Path,
        project: &Path,
        name: &str,
        branch: String,
        from: &dyn Fn() -> Result<(String, String), String>,
    ) -> Result<Tree, Trouble> {
        let dir = folder.join(name);
        let note = folder.join(format!("{name}.base"));
        let _turn = making.turn(&dir, || dir.join(".git").exists() && note.exists())?;
        let known = std::fs::read_to_string(&note).unwrap_or_default();
        let (onto, base) = match known.split_once('\n') {
            Some((onto, base)) => (onto.to_string(), base.trim().to_string()),
            None => {
                let (onto, base) = from().map_err(Trouble::failed)?;
                let text = format!("{onto}\n{base}\n");
                std::fs::write(&note, text).map_err(|error| Trouble::failed(error.to_string()))?;
                (onto, base)
            }
        };
        if !dir.join(".git").exists() {
            let path = dir.display().to_string();
            // What a stop halfway left behind.
            let _ = git(project, &["worktree", "prune"]);
            let had = git(
                project,
                &[
                    "rev-parse",
                    "--verify",
                    "-q",
                    &format!("refs/heads/{branch}"),
                ],
            );
            match had {
                Ok(_) => git(project, &["worktree", "add", &path, &branch]),
                Err(_) => git(
                    project,
                    &["worktree", "add", "--no-track", "-b", &branch, &path, &base],
                ),
            }
            .map_err(Trouble::failed)?;
        }
        Ok(Tree {
            dir,
            onto,
            base,
            branch,
        })
    }

    pub fn head(&self) -> Result<String, String> {
        git(&self.dir, &["rev-parse", "HEAD"])
    }

    /// The run's folder must still be on the run's branch (issue #6256).
    pub fn on_branch(&self) -> Result<(), String> {
        let now = git(&self.dir, &["rev-parse", "--symbolic-full-name", "HEAD"])?;
        let branch = &self.branch;
        if now.strip_prefix("refs/heads/") == Some(branch) {
            return Ok(());
        }
        let now = now.strip_prefix("refs/heads/").unwrap_or("no branch");
        Err(format!(
            "The run's folder left its branch `{branch}` and stands on `{now}`. Nothing was pushed."
        ))
    }

    /// The folder must be on the run's branch, at the commit the run recorded.
    pub fn stands_at(&self, commit: &str) -> Result<(), String> {
        self.on_branch()?;
        let head = self.head()?;
        if head == commit {
            return Ok(());
        }
        Err(format!(
            "The run's branch `{}` moved from {commit} to {head}. Nothing was pushed.",
            self.branch
        ))
    }

    /// Commit what an agent left lying, as the person git is set to.
    pub fn keep(&self, message: &str) -> Result<(), String> {
        git(&self.dir, &["add", "-A"])?;
        // `160000` is a repository of its own: only its name would be kept.
        let staged = git(&self.dir, &["diff", "--cached", "--raw", "--no-renames"])?;
        let new = |line: &&str| line.contains(" 160000 ") && !line.starts_with(":160000");
        if let Some(line) = staged.lines().find(new) {
            let name = line.split('\t').next_back().unwrap_or_default();
            git(&self.dir, &["reset", "-q"])?;
            return Err(format!(
                "`{name}` is a repository of its own, so its files cannot be kept."
            ));
        }
        if git(&self.dir, &["diff", "--cached", "--quiet"]).is_ok() {
            return Ok(());
        }
        git(&self.dir, &["commit", "-q", "-m", message]).map(|_| ())
    }

    /// Take back what is not committed. What git ignores stays, such as a
    /// build's own store.
    pub fn drop_changes(&self) -> Result<(), String> {
        git(&self.dir, &["reset", "-q", "--hard"])?;
        git(&self.dir, &["clean", "-ffdq"]).map(|_| ())
    }

    fn sent_note(&self) -> PathBuf {
        self.dir.with_extension("sent")
    }

    /// Remember what the server has of the branch.
    pub fn sent(&self, commit: &str) -> Result<(), String> {
        std::fs::write(self.sent_note(), commit).map_err(|error| error.to_string())
    }

    /// A push reported as failed, such as one cut off at its time limit, may
    /// still have arrived. The server is asked what the branch is at: where it
    /// is this work's commit, the push did not fail (issue #5147).
    pub fn landed(
        &self,
        pushed: Result<(), String>,
        commit: &str,
        url: &str,
        config: &[(String, String)],
        stop: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        let Err(why) = pushed else { return Ok(()) };
        let name = format!("refs/heads/{}", self.branch);
        let there = git_far(&self.dir, &["ls-remote", url, &name], config, stop);
        match there {
            Ok(there)
                if there
                    .lines()
                    .any(|line| line.split_once('\t') == Some((commit, &name))) =>
            {
                Ok(())
            }
            _ => Err(why),
        }
    }

    /// An agent may have amended or dropped commits that are out already. The
    /// branch is not rewritten: what it made comes on top of them.
    pub fn onward(&self, message: &str) -> Result<(), String> {
        let sent = std::fs::read_to_string(self.sent_note()).unwrap_or_default();
        let sent = if sent.is_empty() { &self.base } else { &sent };
        if git(&self.dir, &["merge-base", "--is-ancestor", sent, "HEAD"]).is_ok() {
            return Ok(());
        }
        git(&self.dir, &["reset", "-q", "--soft", sent])?;
        self.keep(message)
    }

    fn newest_note(&self) -> PathBuf {
        self.dir.with_extension("newest")
    }

    /// Remember a newer commit of the branch the work goes to, which an agent
    /// is asked to merge.
    pub fn found_newest(&self, commit: &str) -> Result<(), String> {
        std::fs::write(self.newest_note(), commit).map_err(|error| error.to_string())
    }

    /// Where the run's own work begins: what came in by merging the newest
    /// base is not the run's change.
    fn own_start(&self) -> String {
        let newest = std::fs::read_to_string(self.newest_note()).unwrap_or_default();
        git(&self.dir, &["merge-base", "HEAD", newest.trim()]).unwrap_or_else(|_| self.base.clone())
    }

    pub fn diff(&self) -> Result<String, String> {
        let range = format!("{}...HEAD", self.own_start());
        git(&self.dir, &["diff", &range])
    }

    pub fn files(&self) -> Result<Vec<String>, String> {
        let range = format!("{}...HEAD", self.own_start());
        let names = git(&self.dir, &["diff", "--name-only", &range])?;
        Ok(names.lines().map(str::to_string).collect())
    }

    pub fn subjects(&self) -> Result<Vec<String>, String> {
        let range = format!("{}..HEAD", self.own_start());
        let log = git(&self.dir, &["log", "--reverse", "--format=%s", &range])?;
        Ok(log.lines().map(str::to_string).collect())
    }
}

/// Whether some disk takes this name for `.git`: they may not tell capital
/// letters apart, or leave out signs that nobody sees.
pub(super) fn is_git(name: &std::ffi::OsStr) -> bool {
    let hidden = |c: &char| matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}');
    let name: String = name
        .to_string_lossy()
        .chars()
        .filter(|c| !hidden(c))
        .collect();
    name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case("git~1")
}

/// Every repository below `top`, also where git ignores it: its `.git`, or the
/// `HEAD` of one that has none.
pub fn inner(top: &Path) -> Result<Vec<PathBuf>, String> {
    let (found, trouble) = search(top, false);
    trouble.map_or(Ok(found), Err)
}

/// Make them plain folders. Says whether there were any. What was found goes
/// also when a part of the folder cannot be read.
pub fn strip(top: &Path) -> Result<bool, String> {
    let (found, mut trouble) = search(top, true);
    for path in &found {
        if let Err(error) = remove(path) {
            trouble.get_or_insert(format!("{}: {error}", path.display()));
        }
    }
    trouble.map_or(Ok(!found.is_empty()), Err)
}

/// With `open`, folders that their owner closed are opened to look inside.
fn search(top: &Path, open: bool) -> (Vec<PathBuf>, Option<String>) {
    let (mut found, mut trouble) = (Vec::new(), None);
    let mut left = vec![top.to_path_buf()];
    while let Some(dir) = left.pop() {
        #[cfg(unix)]
        if open && dir != top {
            use std::os::unix::fs::PermissionsExt;
            let mode = dir.symlink_metadata().map(|one| one.permissions().mode());
            if let Some(mode) = mode.ok().filter(|mode| mode & 0o700 != 0o700) {
                let more = PermissionsExt::from_mode(mode | 0o700);
                let _ = std::fs::set_permissions(&dir, more);
            }
        }
        let entries: std::io::Result<Vec<_>> =
            std::fs::read_dir(&dir).and_then(|entries| entries.collect());
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => {
                trouble.get_or_insert(format!("{}: {error}", dir.display()));
                continue;
            }
        };
        let named = |name: &str| {
            let mut all = entries.iter();
            let one = all.find(|one| one.file_name().eq_ignore_ascii_case(name));
            one.map(|one| one.path())
        };
        if let Some(head) = named("HEAD") {
            let whole = named("objects").is_some() && named("refs").is_some();
            if whole || named("commondir").is_some() {
                found.push(head);
            }
        }
        for entry in entries {
            let own = dir == top && entry.file_name() == ".git";
            if own {
                continue;
            }
            if is_git(&entry.file_name()) {
                found.push(entry.path());
            } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                left.push(entry.path());
            }
        }
    }
    (found, trouble)
}

/// Remove a file, a link or a folder.
pub fn remove(path: &Path) -> std::io::Result<()> {
    match path.symlink_metadata()?.is_dir() {
        true => std::fs::remove_dir_all(path),
        false => std::fs::remove_file(path),
    }
}

/// What a fetch over HTTPS or SSH says when a connection that stood was lost.
const DROPPED: [&str; 14] = [
    "connection reset by",
    "connection closed by",
    "closed by remote host",
    "broken pipe",
    "empty reply from server",
    "the remote end hung up unexpectedly",
    "early eof",
    "unexpected disconnect",
    "transfer closed with",
    "unexpected eof while reading",
    "tls connection was non-properly terminated",
    "ssl_error_syscall",
    "recv failure",
    "was not closed cleanly",
];

/// What no second try mends, whatever else is said beside it.
const REFUSED: [&str; 8] = [
    "connection refused",
    "permission denied",
    "host key verification failed",
    "authentication failed",
    // Offline behind a jump host, ssh says these and then "connection closed".
    "could not resolve",
    "network is unreachable",
    "no route to host",
    "closed by unknown port",
];

/// Whether all that a fetch said tells of a dropped connection. What is not
/// known is not tried again. A connection that hangs and never closes says
/// nothing of the kind: it ends at `FAR`, and this does not cover it.
fn dropped(said: &str) -> bool {
    // The server's own words and quoted addresses may hold any of these.
    let own = said.lines().filter(|line| !line.starts_with("remote:"));
    let own: Vec<String> = own
        .map(|line| {
            let unquoted: Vec<&str> = line.split('\'').step_by(2).collect();
            unquoted.join(" ").to_lowercase()
        })
        .collect();
    let says = |all: &[&str]| {
        own.iter()
            .any(|line| all.iter().any(|one| line.contains(one)))
    };
    says(&DROPPED) && !says(&REFUSED)
}

/// Fetch, and once more when the connection was dropped. `lost` hears what
/// the failures said, but not a second drop: that one is the `Err`. After
/// any other failure, first or second, the last known state must do.
fn fetch(
    project: &Path,
    remote: &str,
    stop: &dyn Fn() -> bool,
    lost: &dyn Fn(&str),
) -> Result<(), String> {
    let once = || git_heard(project, &["fetch", "-q", remote], &[], FAR, stop);
    let Err((_, said)) = once() else {
        return Ok(());
    };
    if stop() {
        return Ok(());
    }
    let tell = |what: &str, said: &str| {
        let said: String = said.chars().take(500).collect();
        lost(&format!("{what}: {said}"));
    };
    let kept = "the base fetch failed, so the last known state is used";
    if !dropped(&said) {
        tell(kept, &said);
        return Ok(());
    }
    tell("the base fetch was dropped and is tried once more", &said);
    match once() {
        Ok(_) => Ok(()),
        Err((short, said)) if dropped(&said) => Err(short),
        Err((_, said)) => {
            tell(kept, &said);
            Ok(())
        }
    }
}

/// The branch new work goes to and its newest commit, as the person's own
/// git finds them. Without a remote it is where the project stands.
fn start(
    project: &Path,
    pinned: &str,
    stop: &dyn Fn() -> bool,
    lost: &dyn Fn(&str),
) -> Result<(String, String), String> {
    let here = |name: &str| git(project, &["rev-parse", "--verify", "-q", name]);
    // The run keeps the remote it was begun with.
    let name = match pinned {
        "" => remote(project)?,
        pinned => Some(pinned.to_string()),
    };
    let Some(name) = name else {
        let branch = git(project, &["symbolic-ref", "--short", "HEAD"])
            .map_err(|_| "The project stands on no branch.".to_string())?;
        let commit = here("HEAD").map_err(|_| "The project has no commit yet.".to_string())?;
        return Ok((branch, commit));
    };
    // Offline, the last known state must do. After two drops it must not.
    let fetched = fetch(project, &name, stop, lost);
    if stop() {
        return Err("It was stopped.".into());
    }
    fetched?;
    let head = format!("refs/remotes/{name}/HEAD");
    let named = git(project, &["symbolic-ref", "--short", &head]);
    let named = named
        .ok()
        .and_then(|head| Some(head.strip_prefix(&format!("{name}/"))?.to_string()));
    let mut names = named
        .into_iter()
        .chain(["main".to_string(), "master".to_string()]);
    let found = names.find_map(|branch| {
        let commit = here(&format!("refs/remotes/{name}/{branch}")).ok()?;
        Some((branch, commit))
    });
    found.ok_or_else(|| "The project's main branch was not found.".into())
}

/// Put the run's worktrees away. The branches stay.
///
/// Every removal goes through the shared destructive-cleanup guard
/// (issue #3546): verifiably clean worktrees (including ones with
/// checked-out submodules, which plain `git worktree remove` refuses)
/// delete, while worktrees holding uncommitted, staged, untracked or
/// ignored-submodule edits are left untouched for the operator instead
/// of being silently destroyed. Worktree admin stubs of removed
/// directories are pruned afterwards.
pub fn put_away(folder: &Path, project: &Path) {
    for name in ["tree", "docs"] {
        let dir = folder.join(name);
        if dir.exists() {
            let _ = crate::worktree_guard::remove_worktree_guarded(&dir, None);
        }
    }
    let _ = git(project, &["worktree", "prune"]);
}

#[cfg(test)]
mod put_away_guard_tests {
    use super::put_away;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn git(cwd: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git available");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_repo(path: &Path) {
        fs::create_dir_all(path).unwrap();
        git(path, &["init", "-q", "--initial-branch=main"]);
        git(path, &["config", "user.name", "Spiral Test"]);
        git(
            path,
            &["config", "user.email", "spiral-test@example.invalid"],
        );
        fs::write(path.join("README.md"), "base\n").unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", "base"]);
    }

    #[test]
    fn put_away_deletes_clean_keeps_dirty_through_guard() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        init_repo(&project);
        let folder = tmp.path().join("run-folder");
        fs::create_dir_all(&folder).unwrap();
        let tree = folder.join("tree");
        let docs = folder.join("docs");
        git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "put-away-tree",
                &tree.to_string_lossy(),
            ],
        );
        git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "put-away-docs",
                &docs.to_string_lossy(),
            ],
        );

        // Dirty `tree` worktree holds agent output; clean `docs` deletes.
        fs::write(tree.join("README.md"), "uncommitted agent edit\n").unwrap();

        put_away(&folder, &project);

        assert!(tree.exists(), "dirty worktree is kept by guarded put_away");
        assert_eq!(
            fs::read_to_string(tree.join("README.md")).unwrap(),
            "uncommitted agent edit\n"
        );
        assert!(
            !docs.exists(),
            "clean worktree is removed by guarded put_away"
        );
        let list = Command::new("git")
            .args(["worktree", "list"])
            .current_dir(&project)
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&list.stdout).into_owned();
        assert!(
            !listed.contains(&docs.to_string_lossy().to_string()),
            "admin stub pruned"
        );
    }
}
