//! spiral-exec::workspace — the workspace setup runtime (issue #128):
//! the edge where a registered template becomes a workspace.
//!
//! The orchestration [`initialize_workspace`] runs one setup end to
//! end, with every pitfall the issue names answered in place:
//!
//!   - **Name allocation under an advisory lock** ([`allocate_name`]):
//!     a `create_new`-taken lease file in `setups/locks/`, released on
//!     drop, reclaimed only after its mtime says the lease expired —
//!     colliding allocations serialise, and the loser is refused, never
//!     merged.
//!   - **Idempotency** (the store's recorded step state): a re-run with
//!     the same idempotency key resumes — completed steps are skipped
//!     (their side effects are not repeated), an interrupted one
//!     continues at the first incomplete step, and a completed setup
//!     answers nothing but its record.
//!   - **PR creation with retry** ([`create_pull_request_with_retry`]):
//!     conflict responses (the race two concurrent creations collide
//!     on) retry with capped exponential backoff; everything else
//!     fails on the first attempt.
//!   - **Admission before execution**: every step is admitted; a
//!     script-only setup carries no model or billing precondition and
//!     proceeds straight to execution, while a model-dependent step is
//!     refused until a model admission path backs it
//!     ([`WorkspaceFail::ModelRequired`]).
//!   - **Script bytes are sacred** ([`ScriptRunner::run`]): the setup
//!     hands each script to the runner exactly as stored — no trim, no
//!     normalisation, on storage or execution.
//!
//! Process spawning here follows the crate's contract: production runs
//! scripts with [`ShScriptRunner`] (a real `sh -c`) and tests bring
//! their own recording fake — no test in this crate spawns a process
//! (ADR-0001 D2). GitHub always works through the [`GitHub`] trait.

use crate::github::{GhError, GitHub, PullRequest};
use spiral_core::workspace::{
    admit, backoff_secs, is_pr_conflict, resume_plan, valid_workspace_name, SetupAdmission,
    SetupStep, TemplateManifest, PR_RETRY_MAX_ATTEMPTS,
};
use spiral_store::setup_store::{PullRequestRecord, SetupRecord, SetupStore, DIR};
use std::fs;
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// The lease a name allocation holds, in seconds — long enough for the
/// slowest legal init to finish inside it, short enough that a crashed
/// holder never blocks the name for long. The lock is advisory: every
/// allocator takes it, so every allocator serialises.
pub const NAME_LEASE_SECS: f64 = 10.0 * 60.0;

/// The holder stamp a lease the runtime takes carries (a test's stamp
/// is its own word).
pub const HOLDER: &str = "spiral workspace init";

/// Why a workspace setup did not complete. Every failure keeps the
/// record: an interrupted setup resumes, a refused one is refused.
#[derive(Debug)]
pub enum WorkspaceFail {
    /// The name claim lost the race: another allocator holds the lease
    /// (or the setup record) for this workspace name.
    NameTaken {
        /// The refused workspace name.
        workspace: String,
        /// The holder stamp the lease (or record) carries.
        holder: String,
    },
    /// The setup carries a model-dependent step and no model admission
    /// backs the run — the step is refused, the setup interrupted.
    ModelRequired {
        /// The step that needed a model.
        step: String,
        /// The chain entry it declared.
        model: String,
    },
    /// A script step failed mid-setup: the record keeps the completed
    /// steps, the resume re-runs this one.
    Step {
        /// The step that failed.
        step: String,
        /// The runner's failure message.
        message: String,
    },
    /// The call was misshapen — a bad workspace name, or a template
    /// that changed between attempts.
    Invalid(String),
    /// The store's I/O failed.
    Io(String),
    /// The pull request creation failed after its retries.
    GitHub(GhError),
}

impl std::fmt::Display for WorkspaceFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkspaceFail::NameTaken { workspace, holder } => {
                write!(f, "workspace {workspace} is already held by {holder}")
            }
            WorkspaceFail::ModelRequired { step, model } => write!(
                f,
                "step {step} needs model {model}: no model admission backs this setup"
            ),
            WorkspaceFail::Step { step, message } => {
                write!(f, "setup step {step} failed: {message}")
            }
            WorkspaceFail::Invalid(reason) => write!(f, "invalid workspace setup: {reason}"),
            WorkspaceFail::Io(detail) => write!(f, "workspace setup I/O: {detail}"),
            WorkspaceFail::GitHub(e) => write!(f, "workspace setup pull request: {e}"),
        }
    }
}

impl std::error::Error for WorkspaceFail {}

/// The script execution boundary: how a setup's steps run. Production
/// uses [`ShScriptRunner`]; tests bring their own recording fake (no
/// test spawns a process, ADR-0001 D2).
pub trait ScriptRunner {
    /// Run one script step inside `cwd`. `contents` is passed exactly
    /// as stored — the runner contract's no-trim clause.
    fn run(&self, step: &SetupStep, cwd: &Path) -> io::Result<()>;
}

/// The production runner: `sh -c <contents>`, cwd `cwd`, exit status
/// as the answer.
pub struct ShScriptRunner;

impl ScriptRunner for ShScriptRunner {
    fn run(&self, step: &SetupStep, cwd: &Path) -> io::Result<()> {
        let SetupStep::Script { contents, .. } = step else {
            return Ok(()); // model steps never reach a script runner
        };
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(contents)
            .current_dir(cwd)
            .status()
            .map_err(|e| io::Error::new(e.kind(), format!("sh -c: {e}")))?;
        match status.success() {
            true => Ok(()),
            false => Err(io::Error::other(format!(
                "script exited {}",
                status.code().unwrap_or(-1)
            ))),
        }
    }
}

/// The name-allocation lease: taken with `create_new`, released on
/// drop (a crash leaves the file behind — its stamp reclaims it after
/// the lease window).
#[derive(Debug)]
pub struct NameLease {
    path: PathBuf,
    holder: String,
}

impl NameLease {
    /// The holder stamp the lease carries.
    pub fn holder(&self) -> &str {
        &self.holder
    }
}

impl Drop for NameLease {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Allocate a workspace name under the advisory lock: `create_new`
/// takes the lease file; an existing fresh lease (or a lost reclaim
/// race) refuses. `now`/`lease_secs` are injected — the reclaim path
/// compares the lease's mtime with this `now`, so the arithmetic is
/// testable without a clock.
pub fn allocate_name(
    store_home: &Path,
    workspace: &str,
    now: f64,
    lease_secs: f64,
    holder: &str,
) -> Result<NameLease, WorkspaceFail> {
    let locks = store_home.join(DIR).join("locks");
    fs::create_dir_all(&locks)
        .map_err(|e| WorkspaceFail::Io(format!("could not create {}: {e}", locks.display())))?;
    enforce_dir_mode(&locks, 0o700).map_err(|e| WorkspaceFail::Io(e.to_string()))?;
    let path = locks.join(format!("{}.lease", lease_name(workspace)));
    match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut file) => {
            use std::io::Write;
            // The stamp rides the content: the holder's word, then
            // the epoch second the lease was taken.
            let _ = file.write_all(format!("{holder}\n{now}").as_bytes());
            Ok(NameLease {
                path,
                holder: holder.to_string(),
            })
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if lease_expired(&path, now, lease_secs) {
                // A crashed holder: reclaim once — a lost reclaim
                // race reports taken, never spins.
                let _ = fs::remove_file(&path);
                match fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&path)
                {
                    Ok(mut file) => {
                        use std::io::Write;
                        let _ = file.write_all(format!("{holder}\n{now}").as_bytes());
                        Ok(NameLease {
                            path,
                            holder: holder.to_string(),
                        })
                    }
                    Err(_) => Err(WorkspaceFail::NameTaken {
                        workspace: workspace.to_string(),
                        holder: held_by(&path),
                    }),
                }
            } else {
                Err(WorkspaceFail::NameTaken {
                    workspace: workspace.to_string(),
                    holder: held_by(&path),
                })
            }
        }
        Err(e) => Err(WorkspaceFail::Io(format!("lease {}: {e}", path.display()))),
    }
}

/// The lease's filesystem spelling: the sanitised name plus a digest
/// tail, so two raw names never fold into one slot.
fn lease_name(workspace: &str) -> String {
    let sanitized: String = workspace
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let digest = spiral_core::automation::sha256_hex(format!("{workspace}\0").as_bytes());
    format!("{sanitized}-{:.8}", digest)
}

/// Whether the lease is past its window. The file's mtime is the authority: the
/// kernel stamps it with the lease's exclusive `create_new`, so it is
/// never a partially-written state. Parsing the stamp's content for
/// the expiry had the double-winner race — a loser that read a file
/// still mid-write saw any prefix of `{holder}\n{now}`, and a
/// truncated number parsed younger than the truth, expired the check
/// and stole the winner's fresh claim. The stamp's content is display
/// only (see [`held_by`]).
fn lease_expired(path: &Path, now: f64, lease_secs: f64) -> bool {
    match fs::metadata(path) {
        Ok(meta) => meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .map(|mtime| now >= mtime + lease_secs)
            // An unreadable clock is fresh: refuse, never steal.
            .unwrap_or(false),
        // The lease vanished between the failed create and here: the
        // released name is free and the next create decides the race
        // (exactly one thread wins it).
        Err(_) => true,
    }
}

/// Who a lease names (its first content line, best effort).
fn held_by(path: &Path) -> String {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| text.lines().next().map(str::to_string))
        .filter(|line| !line.trim().is_empty())
        .unwrap_or_else(|| format!("{}", path.display()))
}

/// The pull request a setup opens: what `create_pull_request` needs.
#[derive(Debug, Clone)]
pub struct PrRequest {
    /// The repository, `owner/name`.
    pub repo: String,
    /// The head branch the PR opens.
    pub branch: String,
    /// The base branch the PR opens onto.
    pub base: String,
    /// The PR title.
    pub title: String,
    /// The PR body.
    pub body: String,
}

/// What one initialization produced, for the caller to print.
#[derive(Debug, Clone)]
pub struct InitOutcome {
    /// The setup record, as it stands after the run.
    pub record: SetupRecord,
    /// Whether this run resumed an interrupted setup (the skipped
    /// steps were its record's).
    pub resumed: bool,
    /// Whether the setup was already complete (a re-run with a spent
    /// idempotency key did nothing).
    pub already_completed: bool,
    /// Files written this run (a resume verifies identical ones).
    pub files_written: usize,
    /// Script steps executed this run.
    pub scripts_run: usize,
    /// PR creation attempts that hit a conflict response (0 = created
    /// on the first try).
    pub retries: usize,
}

/// The workspace pull request's URL, derived from the number — the
/// record carries the URL gh's answer implies.
fn pr_url(repo: &str, number: u64) -> String {
    format!("https://github.com/{repo}/pull/{number}")
}

/// Run one workspace setup end to end: allocate the name under the
/// advisory lock, resume or start the record, materialise the files
/// byte-exact, run the setup steps under the admission gate, and open
/// the pull request with conflict retry. The request carries where
/// (`store_home`, `dest`), what (`manifest`, `workspace`,
/// `idempotency_key`, `pr`) and when (`now_epoch` leases the name —
/// injected, see [`allocate_name`] — `now_at` stamps the record, RFC
/// 3339, informational); `sleep` is the injected backoff wait.
#[derive(Debug, Clone, Copy)]
pub struct InitRequest<'a> {
    /// The store home: the `setups/` artifact's parent — the lease, the
    /// setup records and the workspaces tree all live under it.
    pub store_home: &'a Path,
    /// The template the setup applies; a resume refuses a changed
    /// content hash.
    pub manifest: &'a TemplateManifest,
    /// The workspace's name (validated before anything is written).
    pub workspace: &'a str,
    /// The idempotency key: a completed record with the same key is a
    /// no-op repeat, an interrupted one resumes.
    pub idempotency_key: Option<&'a str>,
    /// The pull request the setup's branch opens.
    pub pr: &'a PrRequest,
    /// The directory the template's files materialise into.
    pub dest: &'a Path,
    /// The epoch second `now` (the lease's display stamp; the file's
    /// mtime decides the expiry).
    pub now_epoch: f64,
    /// The RFC 3339 `now` (the record's informational timestamp).
    pub now_at: &'a str,
}

pub fn initialize_workspace(
    github: &dyn GitHub,
    request: &InitRequest<'_>,
    sleep: &mut dyn FnMut(f64),
    runner: &dyn ScriptRunner,
) -> Result<InitOutcome, WorkspaceFail> {
    let InitRequest {
        store_home,
        manifest,
        workspace,
        idempotency_key,
        pr,
        dest,
        now_epoch,
        now_at,
    } = *request;
    if !valid_workspace_name(workspace) {
        return Err(WorkspaceFail::Invalid(format!(
            "workspace name {workspace:?} does not have the shape a branch and a dir survive"
        )));
    }
    if let Err(problem) = manifest.clone().validate() {
        return Err(WorkspaceFail::Invalid(problem));
    }
    let store = SetupStore::open(store_home).map_err(|e| WorkspaceFail::Io(e.to_string()))?;
    let _lease = allocate_name(store_home, workspace, now_epoch, NAME_LEASE_SECS, HOLDER)?;

    // Idempotency: a spent key answers with its completed record; an
    // interrupted one resumes at its first incomplete step; a fresh
    // call creates — under its lease, so a colliding claim is the
    // lease's refusal, never a silently merged setup.
    let existing = idempotency_key
        .and_then(|key| store.by_idempotency_key(key))
        .or_else(|| store.by_workspace_name(workspace));
    let resumed = existing.is_some();
    let mut record: SetupRecord = match existing {
        Some(previous) if previous.is_completed() => {
            return Ok(InitOutcome {
                record: previous,
                resumed: false,
                already_completed: true,
                files_written: 0,
                scripts_run: 0,
                retries: 0,
            });
        }
        Some(previous) => {
            if previous.template_sha256 != manifest.content_sha256 {
                return Err(WorkspaceFail::Invalid(format!(
                    "template {} changed since setup {} started",
                    manifest.name, previous.id
                )));
            }
            previous
        }
        None => match store.create(workspace, manifest, idempotency_key, now_at) {
            Ok(fresh) => fresh,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(WorkspaceFail::NameTaken {
                    workspace: workspace.to_string(),
                    holder: "another setup".into(),
                })
            }
            Err(e) => return Err(WorkspaceFail::Io(e.to_string())),
        },
    };

    // The files: byte-exact, one atomic write per file; a resumed
    // setup verifies its recorded paths instead of rewriting them.
    let mut applied: Vec<String> = Vec::new();
    for file in &manifest.files {
        let target = dest.join(&file.path);
        if record.paths.contains(&file.path) {
            // Already applied: the side effect stands. A drifted file
            // is rewritten — what remains must match the template.
            let current = fs::read_to_string(&target).ok().unwrap_or_default();
            if current == file.contents {
                continue;
            }
        } else if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| WorkspaceFail::Io(format!("file {}: {e}", file.path)))?;
        }
        write_private(&target, file.contents.as_bytes())
            .map_err(|e| WorkspaceFail::Io(format!("file {}: {e}", file.path)))?;
        applied.push(file.path.clone());
    }
    if !applied.is_empty() {
        record = store
            .link_paths(record, &applied)
            .map_err(|e| WorkspaceFail::Io(e.to_string()))?;
    }

    // The steps: script-only steps run (admitted with no model or
    // billing precondition); a model step is refused cleanly, the
    // setup interrupted, its completed steps kept for the resume.
    let steps: Vec<SetupStep> = manifest
        .scripts
        .iter()
        .map(|script| SetupStep::Script {
            name: script.name.clone(),
            contents: script.contents.clone(),
        })
        .collect();
    let mut scripts_run = 0usize;
    for index in resume_plan(&record.steps_done).pending {
        let Some(step) = steps.get(index) else {
            continue;
        };
        match admit(step) {
            SetupAdmission::ScriptOnly => {
                if let Err(e) = runner.run(step, dest) {
                    mark_interrupted(&store, record, now_at);
                    return Err(WorkspaceFail::Step {
                        step: step.name().to_string(),
                        message: e.to_string(),
                    });
                }
                scripts_run += 1;
                record.steps_done[index] = true;
                record = store
                    .update(record, now_at)
                    .map_err(|e| WorkspaceFail::Io(e.to_string()))?;
            }
            SetupAdmission::ModelDependent { model } => {
                mark_interrupted(&store, record, now_at);
                return Err(WorkspaceFail::ModelRequired {
                    step: step.name().to_string(),
                    model,
                });
            }
        }
    }

    // The pull request: conflict responses retry with capped
    // exponential backoff; anything else fails on the first attempt —
    // and the setup stays interrupted, ready to resume.
    let (pull, retries) =
        match create_pull_request_with_retry(github, pr, PR_RETRY_MAX_ATTEMPTS, sleep) {
            Ok(answer) => answer,
            Err(fail) => {
                mark_interrupted(&store, record, now_at);
                return Err(WorkspaceFail::GitHub(fail));
            }
        };
    record.pull_request = Some(PullRequestRecord {
        number: pull.number,
        url: pr_url(&pr.repo, pull.number),
        branch: pr.branch.clone(),
    });
    record.state = "completed".into();
    record = store
        .update(record, now_at)
        .map_err(|e| WorkspaceFail::Io(e.to_string()))?;

    Ok(InitOutcome {
        record,
        resumed,
        already_completed: false,
        files_written: applied.len(),
        scripts_run,
        retries,
    })
}

/// Mark a setup interrupted in place: the record keeps its completed
/// steps (the resume's business), the failure names itself in the
/// caller's error. A store write failure here stays quiet — the
/// caller's error is the true one.
fn mark_interrupted(store: &SetupStore, record: SetupRecord, now_at: &str) {
    let mut interrupted = record;
    interrupted.state = "interrupted".into();
    let _ = store.update(interrupted, now_at);
}

/// The PR creation with retry (issue #128): conflict responses back
/// off exponentially (capped) and retry up to `max_attempts`; the
/// attempts that hit conflicts return as the retry count; anything
/// else fails on the first attempt. `sleep` is injected.
pub fn create_pull_request_with_retry(
    github: &dyn GitHub,
    request: &PrRequest,
    max_attempts: u32,
    sleep: &mut dyn FnMut(f64),
) -> Result<(PullRequest, usize), GhError> {
    let mut retries = 0usize;
    for attempt in 1..=max_attempts {
        match github.create_pull_request(
            &request.repo,
            &request.title,
            &request.branch,
            &request.base,
            &request.body,
        ) {
            Ok(pull) => return Ok((pull, retries)),
            Err(fail) => {
                if attempt == max_attempts || !is_pr_conflict(&fail.to_string()) {
                    return Err(fail);
                }
                retries += 1;
                sleep(backoff_secs(attempt));
            }
        }
    }
    unreachable!("the loop returns inside")
}

/// Write one file owner-only, atomically (temporary file, rename — a
/// reader sees the old bytes or the new ones, never a torn write).
fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("could not create {}: {e}", parent.display()),
            )
        })?;
    }
    let temp = path.with_extension("tmp");
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|e| {
                io::Error::new(e.kind(), format!("could not write {}: {e}", temp.display()))
            })?;
        file.write_all(contents)?;
    }
    fs::rename(&temp, path).map_err(|e| {
        let _ = fs::remove_file(&temp);
        io::Error::new(
            e.kind(),
            format!("could not replace {}: {e}", path.display()),
        )
    })
}

/// Keep a directory owner-only: created `0700`; an existing lax one is
/// tightened back.
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{FakeGitHub, PrCreateCall};
    use spiral_core::workspace::{SetupScript, TemplateFile};
    use std::cell::RefCell;

    /// A temporary store home, unique per construction, removed on
    /// drop — even when the test body panics.
    struct TempHome(PathBuf);

    impl TempHome {
        fn new(tag: &str) -> TempHome {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "spiral-ws-{tag}-{}-{}-{n}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos())
                    .unwrap_or(0)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("temp home");
            TempHome(dir)
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The scripted runner: each step's queued outcome answers in
    /// order; it records every (step, contents) pair it was asked to
    /// run — the fake that keeps the tests from spawning a process
    /// (ADR-0001 D2).
    struct Scripted {
        runs: RefCell<Vec<(String, String)>>,
        failures: RefCell<std::collections::BTreeMap<String, Vec<i64>>>,
    }

    impl Scripted {
        fn new() -> Scripted {
            Scripted {
                runs: RefCell::new(Vec::new()),
                failures: RefCell::new(std::collections::BTreeMap::new()),
            }
        }

        /// Queue one non-zero exit for a step's first next run.
        fn queue_failure(self, step: &str, code: i64) -> Scripted {
            self.failures
                .borrow_mut()
                .entry(step.into())
                .or_default()
                .push(code);
            self
        }

        /// The recorded contents of one step's runs.
        fn contents(&self, step: &str) -> Vec<String> {
            self.runs
                .borrow()
                .iter()
                .filter(|(name, _)| name == step)
                .map(|(_, contents)| contents.clone())
                .collect()
        }

        /// Every run recorded, pairs in call order.
        fn all(&self) -> Vec<(String, String)> {
            self.runs.borrow().clone()
        }
    }

    impl ScriptRunner for Scripted {
        fn run(&self, step: &SetupStep, _cwd: &Path) -> io::Result<()> {
            let name = step.name().to_string();
            let contents = match step {
                SetupStep::Script { contents, .. } => contents.clone(),
                SetupStep::Model { .. } => String::new(),
            };
            self.runs.borrow_mut().push((name.clone(), contents));
            let next = {
                let mut failures = self.failures.borrow_mut();
                match failures.get_mut(&name) {
                    Some(codes) if !codes.is_empty() => codes.remove(0),
                    _ => 0,
                }
            };
            match next {
                0 => Ok(()),
                code => Err(io::Error::other(format!("script exited {code}"))),
            }
        }
    }

    fn template() -> TemplateManifest {
        let mut manifest = TemplateManifest {
            name: "blueprint".into(),
            description: "the base blueprint".into(),
            ..TemplateManifest::default()
        };
        manifest.files = vec![
            TemplateFile {
                path: "README.md".into(),
                contents: "  padded but verbatim  \n".into(),
            },
            TemplateFile {
                path: "src/lib.rs".into(),
                contents: "fn main() {}\n".into(),
            },
        ];
        manifest.scripts = vec![
            SetupScript {
                name: "step0".into(),
                contents: "\n   step 0  \n".into(),
            },
            SetupScript {
                name: "step1".into(),
                contents: "\t  step 1 \t".into(),
            },
            SetupScript {
                name: "step2".into(),
                contents: "  step 2\n".into(),
            },
        ];
        manifest.content_sha256 = manifest.content_hash();
        manifest
    }

    fn request(repo: &str, branch: &str) -> PrRequest {
        PrRequest {
            repo: repo.into(),
            branch: branch.into(),
            base: "master".into(),
            title: format!("workspace setup: {branch}"),
            body: "Refs the workspace template issue (#128)".into(),
        }
    }

    fn no_sleep(_secs: f64) {}

    #[test]
    fn initialization_materialises_files_runs_scripts_and_opens_the_pr() {
        let home = TempHome::new("init");
        let dest = home.0.join("dest");
        let manifest = template();
        let gh = FakeGitHub::new();
        let runner = Scripted::new();

        let outcome = initialize_workspace(
            &gh,
            &InitRequest {
                store_home: &home.0,
                manifest: &manifest,
                workspace: "ws-alpha",
                idempotency_key: Some("key-one"),
                pr: &request("octo/app", "ws/workspace/ws-alpha"),
                dest: &dest,
                now_epoch: 1_000.0,
                now_at: "2026-12-13T09:00:00Z",
            },
            &mut no_sleep,
            &runner,
        )
        .expect("init");

        // The files landed byte-exact.
        let readme = fs::read_to_string(dest.join("README.md")).expect("readme");
        assert_eq!(readme, "  padded but verbatim  \n");
        assert_eq!(outcome.files_written, 2);
        assert_eq!(outcome.scripts_run, 3);
        assert!(!outcome.resumed);
        // Every script ran with the stored bytes — no trim anywhere.
        for (name, contents) in runner.all() {
            let stored = manifest
                .scripts
                .iter()
                .find(|s| s.name == name)
                .expect("the step exists in the manifest");
            assert_eq!(contents, stored.contents, "{name} kept its whitespace");
        }
        // The PR opened on the first attempt and the record is complete.
        assert_eq!(outcome.retries, 0);
        assert_eq!(outcome.record.state, "completed");
        assert_eq!(
            outcome.record.pull_request.as_ref().expect("the PR").number,
            4000
        );
        assert_eq!(
            outcome.record.pull_request.as_ref().expect("the PR").url,
            "https://github.com/octo/app/pull/4000"
        );
        let calls: Vec<PrCreateCall> = gh.pr_creates();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].repo, "octo/app");
        assert_eq!(calls[0].head, "ws/workspace/ws-alpha");
        assert_eq!(calls[0].base, "master");
    }

    #[test]
    fn script_only_setups_never_touch_a_model_or_billing_check() {
        // The admission regression (issue #128): a script-only setup
        // completes with zero agent runs — no model chain, no catalog,
        // no billing lease consulted anywhere in the path.
        let home = TempHome::new("admit");
        let manifest = template();
        let gh = FakeGitHub::new();
        let runner = Scripted::new();
        let outcome = initialize_workspace(
            &gh,
            &InitRequest {
                store_home: &home.0,
                manifest: &manifest,
                workspace: "ws-admit",
                idempotency_key: None,
                pr: &request("octo/app", "ws/workspace/ws-admit"),
                dest: &home.0.join("dest"),
                now_epoch: 1_000.0,
                now_at: "2026-12-13T09:00:00Z",
            },
            &mut no_sleep,
            &runner,
        )
        .expect("init");
        assert_eq!(outcome.scripts_run, 3);
        // The fake's call count here is the PR create only: no call
        // carries a model or billing precondition.
        assert_eq!(gh.pr_creates().len(), 1);
    }

    #[test]
    fn a_conflicting_pr_creation_retries_with_backoff_and_wins() {
        // The concurrency regression (issue #128): two in-flight
        // creations collide on the same head branch; the conflict
        // responses retry — the recorded sleeps are the capped
        // exponential sequence — and the third attempt opens the PR.
        let home = TempHome::new("conflict");
        let manifest = template();
        let conflict = GhError::Failed {
            stderr: "pull request create failed: HTTP 422: already exists".into(),
        };
        let gh = FakeGitHub::new().with_conflict_creates(
            "octo/app",
            "ws/workspace/ws-beta",
            2,
            conflict.clone(),
        );
        let runner = Scripted::new();
        let sleeps: RefCell<Vec<f64>> = RefCell::new(Vec::new());
        let outcome = {
            let sleeps = &sleeps;
            initialize_workspace(
                &gh,
                &InitRequest {
                    store_home: &home.0,
                    manifest: &manifest,
                    workspace: "ws-beta",
                    idempotency_key: None,
                    pr: &request("octo/app", "ws/workspace/ws-beta"),
                    dest: &home.0.join("dest"),
                    now_epoch: 1_000.0,
                    now_at: "2026-12-13T09:00:00Z",
                },
                &mut |secs| sleeps.borrow_mut().push(secs),
                &runner,
            )
            .expect("init")
        };
        assert_eq!(outcome.retries, 2, "two conflicts before the win");
        assert_eq!(sleeps.borrow().as_slice(), &[1.0, 2.0]);
        // Only the winning attempt lands a PR; the two conflicts are
        // the sleeps and the retry count.
        assert_eq!(gh.pr_creates().len(), 1, "three attempts, one PR");
        assert_eq!(outcome.record.state, "completed");
        let _ = conflict;
    }

    #[test]
    fn a_permanent_pr_failure_never_retries_and_leaves_the_setup_interrupted() {
        let home = TempHome::new("perm");
        let manifest = template();
        let gh = FakeGitHub::new().with_failing_repo("octo/gone");
        let runner = Scripted::new();
        let outcome = initialize_workspace(
            &gh,
            &InitRequest {
                store_home: &home.0,
                manifest: &manifest,
                workspace: "ws-gone",
                idempotency_key: Some("key-gone"),
                pr: &request("octo/gone", "ws/workspace/ws-gone"),
                dest: &home.0.join("dest"),
                now_epoch: 1_000.0,
                now_at: "2026-12-13T09:00:00Z",
            },
            &mut no_sleep,
            &runner,
        );
        match outcome {
            Err(WorkspaceFail::GitHub(_)) => {}
            other => panic!("expected a GitHub failure, got: {other:?}"),
        }
        // The setup's work stands, ready to resume once GitHub works.
        let store = SetupStore::open(&home.0).expect("store");
        let record = store.by_workspace_name("ws-gone").expect("record");
        assert_eq!(record.state, "interrupted");
        assert!(record.pull_request.is_none());
        assert_eq!(record.steps_done, vec![true, true, true]);
        assert_eq!(
            gh.pr_creates().len(),
            0,
            "no PR opened on a permanent failure"
        );
    }

    #[test]
    fn an_interrupted_setup_resumes_without_repeating_a_side_effect() {
        // The idempotency regression (issue #128): the first attempt
        // fails partway (step1 exits 7); the re-run with the same
        // idempotency key skips the completed step — the runner is
        // never asked for it again — and finishes the rest.
        let home = TempHome::new("resume");
        let manifest = template();

        let first = Scripted::new().queue_failure("step1", 7);
        let first_result = initialize_workspace(
            &FakeGitHub::new(),
            &InitRequest {
                store_home: &home.0,
                manifest: &manifest,
                workspace: "ws-resume",
                idempotency_key: Some("key-idem"),
                pr: &request("octo/app", "ws/workspace/ws-resume"),
                dest: &home.0.join("dest"),
                now_epoch: 1_000.0,
                now_at: "2026-12-13T09:00:00Z",
            },
            &mut no_sleep,
            &first,
        );
        match &first_result {
            Err(WorkspaceFail::Step { step, message }) => {
                assert_eq!(step, "step1", "the interrupted step is the failure");
                assert!(message.contains("exited 7"), "{message}");
            }
            other => panic!("expected the interruption, got {other:?}"),
        }
        assert_eq!(first.contents("step0").len(), 1, "step0 ran once");

        let second = Scripted::new();
        let outcome = initialize_workspace(
            &FakeGitHub::new(),
            &InitRequest {
                store_home: &home.0,
                manifest: &manifest,
                workspace: "ws-resume",
                idempotency_key: Some("key-idem"),
                pr: &request("octo/app", "ws/workspace/ws-resume"),
                dest: &home.0.join("dest"),
                now_epoch: 2_000.0,
                now_at: "2026-12-13T09:01:00Z",
            },
            &mut no_sleep,
            &second,
        )
        .expect("resume");
        assert!(outcome.resumed);
        // step0 never re-ran: its side effect is not duplicated.
        assert_eq!(second.contents("step0").len(), 0);
        assert_eq!(second.contents("step1").len(), 1);
        assert_eq!(second.contents("step2").len(), 1);
        assert_eq!(outcome.record.state, "completed");
        assert_eq!(outcome.files_written, 0, "applied files are not rewritten");

        // And a third call with the spent key does nothing at all.
        let spent = Scripted::new();
        let again = initialize_workspace(
            &FakeGitHub::new(),
            &InitRequest {
                store_home: &home.0,
                manifest: &manifest,
                workspace: "ws-resume",
                idempotency_key: Some("key-idem"),
                pr: &request("octo/app", "ws/workspace/ws-resume"),
                dest: &home.0.join("dest"),
                now_epoch: 3_000.0,
                now_at: "2026-12-13T09:02:00Z",
            },
            &mut no_sleep,
            &spent,
        )
        .expect("spent");
        assert!(again.already_completed);
        assert!(spent.all().is_empty());
    }

    #[test]
    fn concurrent_allocations_serialise_and_the_loser_is_refused() {
        // The advisory-lock regression (issue #128): eight threads
        // line up on a start barrier and race for the same name. The
        // winner holds its lease until every racer has attempted, so
        // every loser met a fresh lease and was refused — no
        // allocation double-holds, nothing deadlocks, and a winner
        // that released early could never hand the name to a
        // late-spawning thread outside the race.
        let home = TempHome::new("lock");
        let home_path = home.0.clone();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let winners = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let losers = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let start = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let attempts = attempts.clone();
            let winners = winners.clone();
            let losers = losers.clone();
            let start = start.clone();
            let home_path = home_path.clone();
            handles.push(std::thread::spawn(move || {
                start.wait();
                match allocate_name(&home_path, "ws-race", 1_000.0, 60.0, "racer") {
                    Ok(_lease) => {
                        // Attempted; hold the lease until all eight
                        // have.
                        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        while attempts.load(std::sync::atomic::Ordering::SeqCst) < 8 {
                            std::thread::yield_now();
                        }
                        winners.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    Err(WorkspaceFail::NameTaken { .. }) => {
                        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        losers.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    Err(other) => {
                        // Counted even on the way out: a winner's
                        // hold-spin must not wait on a panicking
                        // racer.
                        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        panic!("unexpected allocation failure: {other:?}")
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().expect("no deadlock: the join returns");
        }
        assert_eq!(winners.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(losers.load(std::sync::atomic::Ordering::SeqCst), 7);
    }

    #[test]
    fn a_stale_lease_is_reclaimed_and_a_fresh_one_is_not() {
        let home = TempHome::new("stale");
        let first = allocate_name(&home.0, "ws-stale", 1_000.0, 60.0, "old holder")
            .expect("the first allocation");
        drop(first); // released
        let again = allocate_name(&home.0, "ws-stale", 1_001.0, 60.0, "new holder")
            .expect("the released lease reallocates");
        assert_eq!(again.holder(), "new holder");
        drop(again);

        // A crashed holder: the lease file stays; inside its window it
        // refuses, after it the reclaim takes it. The stamp the
        // reclaim check reads is the file's mtime, so the injected
        // `now` values fold to it for the arithmetic.
        let orphan = allocate_name(&home.0, "ws-crash", 2_000.0, 60.0, "crashed").expect("alloc");
        let path = orphan.path.clone();
        std::mem::forget(orphan); // simulate the crash: no Drop runs
        let taken = fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64())
            .expect("the lease's stamp is readable");
        let refused = allocate_name(&home.0, "ws-crash", taken + 1.0, 60.0, "now");
        assert!(matches!(refused, Err(WorkspaceFail::NameTaken { .. })));
        let reclaimed = allocate_name(&home.0, "ws-crash", taken + 61.0, 60.0, "the rebuilder")
            .expect("reclaim");
        assert_eq!(reclaimed.holder(), "the rebuilder");
        drop(reclaimed);
        assert!(!path.exists(), "the reclaimed lease ends its file");
    }

    #[test]
    fn a_bad_name_and_a_drifting_template_are_refused() {
        let home = TempHome::new("bad");
        let manifest = template();
        let gh = FakeGitHub::new();
        let runner = Scripted::new();
        let bad_name = initialize_workspace(
            &gh,
            &InitRequest {
                store_home: &home.0,
                manifest: &manifest,
                workspace: "Bad Name!",
                idempotency_key: None,
                pr: &request("octo/app", "x"),
                dest: &home.0.join("dest"),
                now_epoch: 1.0,
                now_at: "2026-12-13T09:00:00Z",
            },
            &mut no_sleep,
            &runner,
        );
        assert!(matches!(bad_name, Err(WorkspaceFail::Invalid(_))));
        assert!(gh.pr_creates().is_empty(), "a refusal never creates a PR");

        // Same name, changed template: the interrupted resume is
        // refused instead of misapplying the new blueprint.
        seed_setup(&home.0, "ws-drift", &manifest);
        let mut changed = manifest.clone();
        changed.scripts[0].contents = "replaced".into();
        changed.content_sha256 = changed.content_hash();
        let drift = initialize_workspace(
            &gh,
            &InitRequest {
                store_home: &home.0,
                manifest: &changed,
                workspace: "ws-drift",
                idempotency_key: None,
                pr: &request("octo/app", "x"),
                dest: &home.0.join("dest"),
                now_epoch: 2.0,
                now_at: "2026-12-13T09:00:00Z",
            },
            &mut no_sleep,
            &runner,
        );
        assert!(matches!(drift, Err(WorkspaceFail::Invalid(_))));
    }

    fn seed_setup(home: &Path, workspace: &str, manifest: &TemplateManifest) {
        let store = SetupStore::open(home).expect("store");
        store
            .create(
                workspace,
                manifest,
                Some("drift-key"),
                "2026-12-13T09:00:00Z",
            )
            .expect("seed");
    }

    #[test]
    fn the_retry_helper_fails_fast_off_conflict_responses_only() {
        let request = request("octo/app", "ws/ci");
        // No conflicts queued: the fake creates on the first attempt.
        let gh = FakeGitHub::new();
        let mut sleeps = 0.0f64;
        let answer =
            create_pull_request_with_retry(&gh, &request, PR_RETRY_MAX_ATTEMPTS, &mut |s| {
                sleeps += s;
            });
        assert!(answer.is_ok(), "the fake creates freely");
        assert_eq!(sleeps, 0.0);
        assert_eq!(answer.expect("a PR").1, 0);

        // A non-conflict failure: one attempt, no sleep, the error back.
        let failing = FakeGitHub::new().with_failing_repo("octo/app");
        let gone = create_pull_request_with_retry(
            &failing,
            &request,
            PR_RETRY_MAX_ATTEMPTS,
            &mut |_secs| unreachable!("a non-conflict retry never sleeps"),
        );
        assert!(gone.is_err(), "a non-conflict failure is never retried");
    }
}
