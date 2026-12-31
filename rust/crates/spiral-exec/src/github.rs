//! spiral-exec::github - GitHub facts behind a trait (ADR-0001 F6,
//! issue #16). The daemon log shows that a run happened; the pull request,
//! the CI result, the merge and the release are read from here, through the
//! `gh` CLI (ADR-0001 D5: bounded polling; D12: all GitHub access goes
//! through `gh`, no token is read or stored).
//!
//! [`GitHub`] is the trait; since V2 (issue #26) it also carries the one
//! write the loop performs, [`GitHub::set_status`] (ADR-0001 D6.4: the
//! `spiral/verify` commit status). Writes are effects: the executor calls
//! them in mode `On`, never in mode `Off`/`Shadow`, and records the attempt
//! as an action span.
//! [`GhCli`] implements the trait
//! by running `gh <subcommand> … --json …` and parsing the output with
//! `serde_json`; each call is killed 30 seconds in ([`GH_TIMEOUT_SECS`]).
//! [`FakeGitHub`] is the in-memory implementation the tests use (ADR-0001
//! D2: tests use in-memory fakes; no test spawns a process or touches the
//! network) - it records every `set_status` call in
//! [`FakeGitHub::statuses`], so a test can assert the effect did or did
//! not happen. The `state`/`status`/`conclusion` string values are gh's,
//! lowercased, so callers compare a single vocabulary.

use serde_json::Value;
use std::fmt;
use std::io;
use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

use spiral_core::merge_method::{self, MergeDecision, MergeMethod};
use spiral_core::merge_permissions::TokenPermissions;
use spiral_test_timing::{TestClock, WallClock};

/// The per-call limit: a `gh` call still running after this long is killed
/// (issue #16, ADR-0001 F6).
pub const GH_TIMEOUT_SECS: u64 = 30;

/// How many of a repo's newest issues - and of its newest merged pull
/// requests - one bounded `recent` read looks at (issue #35, ADR-0001
/// D5).
pub const RECENT_SCAN_LIMIT: usize = 30;

/// How often the bounded run polls the child for exit.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Why a GitHub read did not produce a fact. Never a panic: every gh
/// failure mode is a typed error the ingest pass counts and carries on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GhError {
    /// `gh` could not start (not on PATH, not executable).
    Spawn(String),
    /// `gh` was still running when the timeout closed in and was killed.
    TimedOut {
        /// The enforced limit, in seconds.
        seconds: u64,
    },
    /// An unclassified failure: `gh` did not succeed and no narrower
    /// variant names the cause (a non-zero exit, a lost exit status, or an
    /// answer this adapter refuses). `stderr` carries the trimmed message.
    Failed { stderr: String },
    /// `gh` produced JSON this parser could not use as the expected shape.
    Json(String),
}

impl fmt::Display for GhError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GhError::Spawn(detail) => write!(f, "could not start gh: {detail}"),
            // A sub-second limit truncates to zero, which is no number to report.
            GhError::TimedOut { seconds: 0 } => write!(f, "gh call killed at its time limit"),
            GhError::TimedOut { seconds } => {
                write!(f, "gh call killed after the {seconds}s limit")
            }
            GhError::Failed { stderr } => {
                // The condensed report (issue #192): a stderr that
                // carries a gateway's or firewall's HTML page reports
                // one structured, capped line - the status gh named and
                // the page's plain-text excerpt - and raw markup never
                // leaves this edge. Plain prose keeps its own words.
                if let Some(line) =
                    spiral_core::refresh::normalize_error_text(stderr, "github api (gh)")
                {
                    // The structured line is the whole report: status,
                    // endpoint and the page's plain-text title only.
                    write!(f, "gh exited non-zero: {line}")
                } else {
                    let detail = if stderr.is_empty() {
                        "(no stderr)"
                    } else {
                        stderr
                    };
                    write!(f, "gh exited non-zero: {detail}")
                }
            }
            GhError::Json(detail) => write!(f, "gh JSON is not the expected shape: {detail}"),
        }
    }
}

impl std::error::Error for GhError {}

impl GhError {
    /// Whether the failure reads as the status API refusing this
    /// caller (issue #237): an HTTP 403 (permission denied) or 404
    /// (the protected resource or the repo unreadable for these
    /// credentials), or gh's own permissions wording ("resource not
    /// accessible", "forbidden") when the status line is cut. A
    /// refused status write is *the* permissions failure a fork's or
    /// app-runner's token hits; the executor parks the item on it
    /// instead of retrying a write that will never succeed. An stderr
    /// carrying an HTML error page is the edge's failure (issue #192),
    /// never this refusal: it retries.
    pub fn is_permissions_error(&self) -> bool {
        match self {
            // The HTML deny page (issue #192): a 403 whose body rides
            // an HTML page is the edge's refusal - its own
            // `spiral_core::refresh::RefreshErrorKind::PermissionDeniedHtml`
            // class, never the API's permissions error, so the
            // park-vs-retry decision differs: the page retries, the
            // refusal parks.
            GhError::Failed { stderr }
                if spiral_core::refresh::normalize_error_text(stderr, "github api (gh)")
                    .is_none() =>
            {
                let lower = stderr.to_lowercase();
                lower.contains("http 403")
                    || lower.contains("http 404")
                    || lower.contains("resource not accessible")
                    || lower.contains("forbidden")
                    || lower.contains("not accessible by")
            }
            _ => false,
        }
    }
}

/// One pull request seen through the trait (ADR-0001 F6). `state` is gh's,
/// lowercased (`open`, `closed`, `merged`); a merged PR carries `merged_at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequest {
    /// The PR number.
    pub number: u64,
    /// The PR title.
    pub title: String,
    /// The PR body, when it has one.
    pub body: Option<String>,
    /// The commit the PR currently points at.
    pub head_sha: String,
    /// gh's state, lowercased.
    pub state: String,
    /// When the PR was created (RFC 3339, as gh reported it).
    pub created_at: String,
    /// When the PR was merged, for merged PRs.
    pub merged_at: Option<String>,
    /// gh's `mergeable`, when the read asked for it and the host knows.
    pub mergeable: Option<bool>,
    /// gh's `mergeStateStatus`, when the read asked for it.
    pub merge_state: Option<String>,
}

/// One open pull request, as the import's candidate listing (issue #196)
/// reads it: the host's open PRs with the head facts the import stamps
/// onto the queued span. Open only - a merged pull request is history,
/// not work to import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenPr {
    /// The PR number.
    pub number: u64,
    /// The PR title, display only.
    pub title: String,
    /// The commit the PR's head currently points at (pinned at import:
    /// the item's own record).
    pub head_sha: String,
    /// The head branch the PR builds from.
    pub branch: String,
    /// The author login.
    pub author: String,
}

/// One CI check of a pull request's status rollup (ADR-0001 F6). Both gh
/// check runs and commit-status entries normalise into this shape; a commit
/// status maps `state` onto `status`/`conclusion` (terminal states are
/// `completed`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The check's display name.
    pub name: String,
    /// Lowercase (`completed`, `in_progress`, `pending`, …).
    pub status: String,
    /// The terminal conclusion, lowercased (`success`, `failure`, …); none
    /// while still running.
    pub conclusion: Option<String>,
    /// When the check completed, if it has.
    pub completed_at: Option<String>,
}

/// One issue seen through the trait (ADR-0001 F6). `state` is gh's,
/// lowercased (`open`, `closed`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// The issue number.
    pub number: u64,
    /// gh's state, lowercased.
    pub state: String,
    /// The issue title.
    pub title: String,
    /// The issue body, when it has one.
    pub body: Option<String>,
    /// When the issue was created (RFC 3339, as gh reported it).
    pub created_at: String,
    /// When the issue was last updated (RFC 3339, as gh reported it) -
    /// for a reopened issue, the close fact behind the reopen (issue
    /// #35).
    pub updated_at: String,
    /// When the issue was closed, for closed issues.
    pub closed_at: Option<String>,
    /// The author's login (the name when there is no login, else empty).
    pub author: String,
}

/// One release seen through the trait (ADR-0001 F6). Draft releases have no
/// `published_at` and are never returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The release tag (`v0.1.1`).
    pub tag: String,
    /// When the release was published (RFC 3339, as gh reported it).
    pub published_at: String,
    /// The commit the release points at, when gh reports one.
    pub target_sha: Option<String>,
}

/// One repository webhook (issue #108), as the hooks API answers it. The
/// secret never comes back - GitHub does not return a hook's config
/// secret after the create, and this type carries no secret field at
/// all, so no secret material can ride a read back into a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoHook {
    /// The hook's id on the repository.
    pub id: u64,
    /// The hook as the API answers it (`active` or not).
    pub active: bool,
    /// The relay URL the hook posts to.
    pub url: String,
}

/// Read and write GitHub facts (ADR-0001 F6; the write arrives with V2,
/// issue #26). Tests implement this with [`FakeGitHub`]; the only process
/// ever spawned is `gh`, from [`GhCli`].
pub trait GitHub {
    /// The pull request of `branch` on `repo` - the newest one when a
    /// branch accumulated several (`--state all`), `None` when there is
    /// none.
    fn pr_for_branch(&self, repo: &str, branch: &str) -> Result<Option<PullRequest>, GhError>;
    /// One pull request by number on `repo` (issue #182): the
    /// reconciliation pass's per-row host read - `None` names a pull
    /// request the host carries no answer for (removed), an `Err` a read
    /// that failed for another reason; neither is ever read as a closure.
    fn pr(&self, repo: &str, number: u64) -> Result<Option<PullRequest>, GhError>;
    /// The status-rollup checks of pull request `pr` on `repo` (the checks
    /// of the PR's head SHA).
    fn checks(&self, repo: &str, pr: u64) -> Result<Vec<Check>, GhError>;
    /// One issue on `repo`.
    fn issue(&self, repo: &str, number: u64) -> Result<Issue, GhError>;
    /// The newest `limit` published releases of `repo`.
    /// Previews included: a preview is what ships to the owner's machine.
    fn releases(&self, repo: &str, limit: usize) -> Result<Vec<Release>, GhError>;
    /// The tag of the newest stable release of `repo`, the one users are
    /// offered; `None` when nothing but previews is published.
    fn latest_stable_tag(&self, repo: &str) -> Result<Option<String>, GhError>;
    /// The issues of `repo` touched after `since_ts` (issue #35), in
    /// gh's order, at most a bounded list - the `issue_seen` facts the
    /// ingest folds on the new issues' own items, and the open-again
    /// reads of the items with an `issue_closed` span. The touch
    /// (`updated_at`), not the creation, is the window: an old issue
    /// reopened today must still be seen.
    fn recent_issues(&self, repo: &str, since_ts: &str) -> Result<Vec<Issue>, GhError>;
    /// The pull requests of `repo` merged after `since_ts` (issue #35),
    /// in gh's order (newest first), at most a bounded list - whose
    /// `Revert`-titled members fold into `revert_merged` facts.
    fn recent_merged_prs(&self, repo: &str, since_ts: &str) -> Result<Vec<PullRequest>, GhError>;
    /// The open pull requests of `repo` (issue #196), as gh answers
    /// (newest first), at most `limit` - the import's candidates. Open
    /// only: a merged pull request is work already landed, never a
    /// candidate, and a failed read is the caller's error to answer.
    fn open_pull_requests(&self, repo: &str, limit: usize) -> Result<Vec<OpenPr>, GhError>;
    /// The unified git diff of pull request `pr` on `repo` (issue #29):
    /// the verifier's `{{diff}}` material. An empty string for a PR with
    /// no diff.
    fn pr_diff(&self, repo: &str, pr: u64) -> Result<String, GhError>;
    /// The CI conclusion of `branch`'s head commit on `repo` (issue #33,
    /// ADR-0001 D7): `(conclusion, sha)` - the conclusion is gh's lowercased
    /// combined state (`success`, `failure`, `pending`), the sha is the
    /// branch head the answer read. Callers map a failed read to `unknown`.
    fn default_branch_ci(&self, repo: &str, branch: &str) -> Result<(String, String), GhError>;
    /// The file paths pull request `pr` on `repo` changed (issue #33,
    /// ADR-0001 D7): the soak-policy `changed_files` material, in gh's
    /// order.
    fn pr_files(&self, repo: &str, pr: u64) -> Result<Vec<String>, GhError>;
    /// The review submissions of pull request `pr` on `repo` (issue
    /// #204), the review history REST returns paginated, in ascending
    /// submission order (the API's own order, never webhook arrival
    /// order). A failed read is the caller's unknown decision - never
    /// approval, never a block.
    fn pr_reviews(
        &self,
        repo: &str,
        pr: u64,
    ) -> Result<Vec<spiral_core::review_history::ReviewSubmission>, GhError>;
    /// Publish one release on `repo` (issue #33, ADR-0001 D7): create the
    /// Git tag `tag` at `target_sha` with `notes` as the release body.
    /// The executor performs this only in mode `On`.
    fn create_release(
        &self,
        repo: &str,
        tag: &str,
        target_sha: &str,
        notes: &str,
    ) -> Result<(), GhError>;
    /// The newest `limit` runs of `workflow` on `repo` (issue #34,
    /// ADR-0001 D7): the deploy runs the ingest folds into
    /// `deploy_completed` facts, in gh's order (newest first).
    fn workflow_runs(&self, repo: &str, workflow: &str, limit: usize) -> Result<Vec<Run>, GhError>;
    /// Run `workflow` on `repo` once (issue #34): the rollback's deploy
    /// re-run, with workflow input `input` set to `value` - the tag to
    /// deploy. The executor performs this only in mode `On`.
    fn run_workflow(
        &self,
        repo: &str,
        workflow: &str,
        input: &str,
        value: &str,
    ) -> Result<(), GhError>;
    /// Open an issue on `repo` (issue #34): the rollback issue, with
    /// `labels`. Returns the number gh assigned it.
    fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[&str],
    ) -> Result<u64, GhError>;
    /// Open a pull request on `repo` (issue #128): the workspace setup's
    /// result - `title`/`body`, head `head` on base `base`. Returns the
    /// PR gh answered with (number, URL, head sha).
    fn create_pull_request(
        &self,
        repo: &str,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<PullRequest, GhError>;
    /// Set one pull request's body (issue #172): the publish path's
    /// linkage enforcement - the pass appends or corrects the closing
    /// reference when the agent's body lacks it. Returns only the
    /// write's outcome; the next read sees the new body.
    fn edit_pull_request(&self, repo: &str, pr: u64, body: &str) -> Result<(), GhError>;
    /// The open issues of `repo` carrying `label` (issue #37): the
    /// engine analysis reads its own improvement issues back, to skip
    /// the signatures one open issue already covers. In gh's order.
    fn open_issues_with_label(&self, repo: &str, label: &str) -> Result<Vec<Issue>, GhError>;
    /// Post one comment on issue `number` of `repo` (issue #29): the
    /// verifier's feedback to the builder, or the park announcement.
    /// The executor performs this only in mode `On`.
    fn comment(&self, repo: &str, number: u64, body: &str) -> Result<(), GhError>;
    /// Add one label to issue `number` of `repo` (issue #31): the app's
    /// hold and retrigger actions. Adding a label the issue already
    /// carries is not an error for gh.
    fn add_label(&self, repo: &str, number: u64, label: &str) -> Result<(), GhError>;
    /// Remove one label from issue `number` of `repo` (issue #31): the
    /// app's release-hold and retrigger actions. Removing a label the
    /// issue does not carry is not an error for gh.
    fn remove_label(&self, repo: &str, number: u64, label: &str) -> Result<(), GhError>;
    /// The labels of issue `number` of `repo` (issue #235): the
    /// merge-gate tripwire's stale-label cleanup reads the labels the
    /// pull request carries now before it drops the gate's stale ones.
    fn issue_labels(&self, repo: &str, number: u64) -> Result<Vec<String>, GhError>;
    /// Assign one login to issue `number` of `repo` (issue #41): the
    /// runner's in-flight visibility, the daemon's `assignment_apply`.
    fn add_assignee(&self, repo: &str, number: u64, login: &str) -> Result<(), GhError>;
    /// Unassign one login from issue `number` of `repo` (issue #41):
    /// the runner's cleanup in every outcome. Removing a login that was
    /// not assigned is not an error for gh.
    fn remove_assignee(&self, repo: &str, number: u64, login: &str) -> Result<(), GhError>;
    /// The bodies of issue `number`'s comments, oldest first (issue #41):
    /// the runner's scan for the agent's landed `· summary` comment
    /// before it writes the done note - the daemon's `gh api …
    /// /comments?per_page=50` read. A missing body survives as no read.
    fn issue_comments(&self, repo: &str, number: u64) -> Result<Vec<String>, GhError>;
    /// The bodies of the comments people with a say in the repo (or an
    /// installed app) wrote on issue `number` since `since`, oldest first
    /// (issue #4686). For text that goes into a prompt: a passer-by's
    /// comment is never in the answer.
    fn trusted_comments_since(
        &self,
        repo: &str,
        number: u64,
        _since: &str,
    ) -> Result<Vec<String>, GhError> {
        self.issue_comments(repo, number)
    }
    /// The id of issue `number`'s first comment carrying `needle`
    /// (issue #235): the merge-gate verdict's dedup needle - the HTML
    /// marker naming the evaluated head and the fired rule ids. `None`
    /// when no comment carries it, the post's green light.
    fn comment_id_for(&self, repo: &str, number: u64, needle: &str)
        -> Result<Option<u64>, GhError>;
    /// Edit one comment's body (issue #235): `gh api -X PATCH
    /// repos/<repo>/issues/comments/<id> -F body=<body>` - the same
    /// comment the gate owns, updated in place instead of a second post
    /// (the dedup contract, pitfall 3).
    fn edit_comment(&self, repo: &str, comment_id: u64, body: &str) -> Result<(), GhError>;
    /// The daemon token's effective permissions (issue #246): the
    /// GitHub App installation endpoint (`gh api /installation`) and
    /// its `permissions` map, parsed - the introspection the merge
    /// step's scope gate compares against the factory's `[merge]`
    /// manifest. Any failure (a non-App token's 404, no network) is
    /// the gate's fail-closed `unverified` verdict, never an allow.
    fn token_permissions(&self) -> Result<TokenPermissions, GhError>;
    /// Set one commit status of `repo` on `sha` (ADR-0001 D6.4, issue #26):
    /// `pending` when a pull request opens, the verdict (V3) later. The
    /// executor performs this only in mode `On`.
    fn set_status(
        &self,
        repo: &str,
        sha: &str,
        context: &str,
        state: &str,
        description: &str,
    ) -> Result<(), GhError>;
    /// The branch-protection required status checks of `repo`'s `branch`
    /// (issue #237): the configured contexts' names, the readiness read
    /// the run pass warns from - the verifier's verdict holds a merge
    /// only while branch protection requires `spiral/verify`. No
    /// protection configured (or an unreadable one) is the caller's
    /// warning case, its error carries gh's.
    fn required_status_checks(&self, repo: &str, branch: &str) -> Result<Vec<String>, GhError>;
    /// The repository webhooks of `repo` (issue #108): the hooks' ids,
    /// activity and URLs as the hooks API answers them - the sync flow's
    /// "what already exists on the repository" read, and the readiness
    /// check for a hook created outside the ledger. No secret material
    /// comes back (`RepoHook` carries none).
    fn list_repo_hooks(&self, repo: &str) -> Result<Vec<RepoHook>, GhError>;
    /// Create one webhook on `repo` (issue #108): post `url` with
    /// signing `secret`, `push` events only. The secret exists only
    /// inside this call; the answer is the created hook's shape (id).
    fn create_repo_hook(&self, repo: &str, url: &str, secret: &str) -> Result<RepoHook, GhError>;
    /// Update hook `hook_id`'s secret on `repo` (issue #108): the
    /// adopted-hook path of the manual sync - the hook exists at the
    /// right url, only its signing secret needs to match the fresh
    /// one. The secret exists only inside this call.
    fn update_repo_hook_secret(
        &self,
        repo: &str,
        hook_id: u64,
        secret: &str,
    ) -> Result<(), GhError>;
    /// Delete hook `hook_id` from `repo` (issue #108): the retirement's
    /// repository call. Deleting an id the repository no longer has
    /// fails with gh's own error (the sync flow reads the list first).
    fn delete_repo_hook(&self, repo: &str, hook_id: u64) -> Result<(), GhError>;
    /// The check runs of `repo` on `sha` (issue #253): `gh api
    /// repos/<repo>/commits/<sha>/check-runs`, every run's id, name,
    /// external id and state - the publisher's recovery read. The list
    /// answers the exact commit, never a branch's current head.
    fn check_runs(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, GhError>;
    /// Create one check run of `repo` on `sha` (issue #253): `name`,
    /// the stable `external_id`, the output as a `(title, summary)`
    /// pair, and - when `conclusion` is set - a completed run with that
    /// terminal conclusion, otherwise an `in_progress` one. The answer
    /// is the created run (with gh's id).
    fn create_check_run(
        &self,
        repo: &str,
        sha: &str,
        name: &str,
        external_id: &str,
        output: (&str, &str),
        conclusion: Option<&str>,
    ) -> Result<CheckRun, GhError>;
    /// Update check run `id` of `repo` (issue #253): the output
    /// (`title`/`summary`) and - when `conclusion` is set - the
    /// transition to `completed` with it, otherwise the run stays
    /// `in_progress`. The answer is the updated run.
    fn update_check_run(
        &self,
        repo: &str,
        id: u64,
        title: &str,
        summary: &str,
        conclusion: Option<&str>,
    ) -> Result<CheckRun, GhError>;
    /// Merge pull request `pr` on `repo` (issue #229): the standing
    /// merge authorization's effect, a squash merge of the reviewed
    /// head. `expected_sha` is the pinned commit the authorization was
    /// granted for - the adapter re-reads the pull request's live head
    /// and refuses the merge when it moved (`GhError::Failed` naming
    /// the divergence), so a push after the review can never ride the
    /// standing policy through. Only ever merged when `state` reads
    /// `open`; a merged or closed pull request is refused.
    ///
    /// `methods` is the configured preference and fallback order (issue
    /// #5027), resolved here against the target branch's rules as they
    /// stand now, so a retarget is never merged on an earlier answer.
    /// Empty is the plain squash with no rules read.
    fn merge_pr(
        &self,
        repo: &str,
        pr: u64,
        expected_sha: &str,
        methods: &[MergeMethod],
    ) -> Result<MergeDecision, GhError>;
}

/// Pull request builders, shared by [`FakeGitHub`] and tests.
impl PullRequest {
    /// An open pull request.
    pub fn open(number: u64, head_sha: impl Into<String>, created_at: impl Into<String>) -> Self {
        PullRequest {
            number,
            title: String::new(),
            body: None,
            head_sha: head_sha.into(),
            state: "open".into(),
            created_at: created_at.into(),
            merged_at: None,
            mergeable: None,
            merge_state: None,
        }
    }

    /// A merged pull request (`merged_at` is when the merge happened).
    pub fn merged(
        number: u64,
        head_sha: impl Into<String>,
        created_at: impl Into<String>,
        merged_at: impl Into<String>,
    ) -> Self {
        PullRequest {
            number,
            title: String::new(),
            body: None,
            head_sha: head_sha.into(),
            state: "merged".into(),
            created_at: created_at.into(),
            merged_at: Some(merged_at.into()),
            mergeable: None,
            merge_state: None,
        }
    }

    /// The PR's `title` and `body` (issue #35: the revert facts read
    /// them).
    pub fn titled(mut self, title: impl Into<String>, body: impl Into<String>) -> Self {
        self.title = title.into();
        self.body = Some(body.into());
        self
    }
}

/// Check builders, shared by [`FakeGitHub`] and tests.
impl Check {
    /// A finished check.
    pub fn completed(name: impl Into<String>, conclusion: &str, completed_at: &str) -> Self {
        Check {
            name: name.into(),
            status: "completed".into(),
            conclusion: Some(conclusion.into()),
            completed_at: Some(completed_at.into()),
        }
    }

    /// A check still running.
    pub fn in_progress(name: impl Into<String>) -> Self {
        Check {
            name: name.into(),
            status: "in_progress".into(),
            conclusion: None,
            completed_at: None,
        }
    }
}

/// One check run of a commit, as the checks API answers it (issue
/// #253). `external_id` is the writer's stable id: the publisher's
/// recovery matches on it, so an interrupted creation is found instead
/// of duplicated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    /// The check run's id on the repository.
    pub id: u64,
    /// The check's display name (`spiral/verify`).
    pub name: String,
    /// The caller's stable external id, exactly as the create carried
    /// it, when the run has one.
    pub external_id: Option<String>,
    /// Lowercase (`queued`, `in_progress`, `completed`).
    pub status: String,
    /// The terminal conclusion, lowercased (`success`, `failure`,
    /// `cancelled`, …); none while still running.
    pub conclusion: Option<String>,
    /// The commit the run attaches to.
    pub head_sha: String,
}

/// Check-run builders, shared by [`FakeGitHub`] and tests.
impl CheckRun {
    /// A check run still going (`in_progress`).
    pub fn pending(
        id: u64,
        name: impl Into<String>,
        external_id: impl Into<String>,
        head_sha: impl Into<String>,
    ) -> Self {
        CheckRun {
            id,
            name: name.into(),
            external_id: Some(external_id.into()),
            status: "in_progress".into(),
            conclusion: None,
            head_sha: head_sha.into(),
        }
    }

    /// A completed check run with a terminal conclusion.
    pub fn completed(
        id: u64,
        name: impl Into<String>,
        external_id: impl Into<String>,
        head_sha: impl Into<String>,
        conclusion: impl Into<String>,
    ) -> Self {
        CheckRun {
            id,
            name: name.into(),
            external_id: Some(external_id.into()),
            status: "completed".into(),
            conclusion: Some(conclusion.into()),
            head_sha: head_sha.into(),
        }
    }

    /// Whether the run reached a terminal state (`completed` with a
    /// conclusion) - the states a later write must respect (issue
    /// #253: a delayed pending never reopens a final run, a recovery
    /// never downgrades a success).
    pub fn is_completed(&self) -> bool {
        self.status == "completed" && self.conclusion.is_some()
    }
}

/// Issue builders, shared by [`FakeGitHub`] and tests.
impl Issue {
    /// An open issue.
    pub fn open(title: impl Into<String>, author: impl Into<String>) -> Self {
        Issue {
            number: 0,
            state: "open".into(),
            title: title.into(),
            body: None,
            created_at: String::new(),
            updated_at: String::new(),
            closed_at: None,
            author: author.into(),
        }
    }

    /// A closed issue closed at `closed_at`.
    pub fn closed(title: impl Into<String>, author: impl Into<String>, closed_at: &str) -> Self {
        Issue {
            number: 0,
            state: "closed".into(),
            title: title.into(),
            body: None,
            created_at: String::new(),
            updated_at: String::new(),
            closed_at: Some(closed_at.into()),
            author: author.into(),
        }
    }

    /// The issue's number and creation time (issue #35: the `issue_seen`
    /// fact reads them).
    pub fn numbered(mut self, number: u64, created_at: &str) -> Self {
        self.number = number;
        self.created_at = created_at.into();
        self
    }

    /// The issue's body.
    pub fn with_body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// The issue's last-update time (issue #35: the reopen fact reads
    /// it).
    pub fn updated_at(mut self, updated_at: &str) -> Self {
        self.updated_at = updated_at.into();
        self
    }
}

/// Release builder, shared by [`FakeGitHub`] and tests.
impl Release {
    /// A published release.
    pub fn new(tag: impl Into<String>, published_at: &str, target_sha: Option<String>) -> Self {
        Release {
            tag: tag.into(),
            published_at: published_at.into(),
            target_sha,
        }
    }
}

/// One workflow run, as the post-release watch reads it back from
/// `gh run list` (issue #34): the commit the run ran, the ref it ran on
/// a deploy tag's name when the deploy workflow was tagged - and,
/// once the run has finished, its conclusion and completion time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// The commit the run ran.
    pub head_sha: String,
    /// The branch or tag the run ran on (`master`, `v0.1.2`).
    pub head_branch: String,
    /// The run's conclusion (`success`, `failure`, `cancelled`), `None`
    /// while the run is still going.
    pub conclusion: Option<String>,
    /// When the run finished, `None` while it is still going.
    pub completed_at: Option<String>,
}

/// Run builders, shared by [`FakeGitHub`] and tests.
impl Run {
    /// A finished run with a conclusion and a completion time.
    pub fn finished(
        head_sha: impl Into<String>,
        head_branch: impl Into<String>,
        conclusion: &str,
        completed_at: &str,
    ) -> Self {
        Run {
            head_sha: head_sha.into(),
            head_branch: head_branch.into(),
            conclusion: Some(conclusion.into()),
            completed_at: Some(completed_at.into()),
        }
    }

    /// A run still going: no conclusion, no completion time.
    pub fn running(head_sha: impl Into<String>, head_branch: impl Into<String>) -> Self {
        Run {
            head_sha: head_sha.into(),
            head_branch: head_branch.into(),
            conclusion: None,
            completed_at: None,
        }
    }
}

/// One `set_status` call, recorded by [`FakeGitHub`] (issue #26): the
/// effect the executor (or anything else) asked for, exactly as the call
/// carried it. An action performed twice is visible here as a duplicate
/// in On mode the executor's key guard makes that a bug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusCall {
    /// The repository the status was set on, `owner/name`.
    pub repo: String,
    /// The commit the status attaches to.
    pub sha: String,
    /// The status context (`spiral/verify`).
    pub context: String,
    /// The requested state, gh's lowercase vocabulary.
    pub state: String,
    /// The requested short description.
    pub description: String,
}

/// One `comment` call, recorded by [`FakeGitHub`] (issue #29): the
/// comment body the executor asked for, so a test can assert the
/// marker-carrying park comment and the marker-free feedback comment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentCall {
    /// The repository commented on, `owner/name`.
    pub repo: String,
    /// The issue the comment went to.
    pub issue: u64,
    /// The comment's Markdown body, exactly as posted.
    pub body: String,
}

/// One label call, recorded by [`FakeGitHub`] (issue #31): the label the
/// app asked for and whether it was added (`added: true`) or removed
/// (`added: false`), in the call order across both kinds - so a test can
/// assert `retrigger`'s add-then-remove sequence in the order it happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelCall {
    /// The repository labelled, `owner/name`.
    pub repo: String,
    /// The issue labelled.
    pub issue: u64,
    /// The label asked for.
    pub label: String,
    /// `true` for an add, `false` for a removal.
    pub added: bool,
}

/// One assignee call, recorded by [`FakeGitHub`] (issue #41): the
/// runner's in-flight assignment and its cleanup, in the same call
/// order as the label calls - a test can assert add-then-remove across
/// both records together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssigneeCall {
    /// The repository, `owner/name`.
    pub repo: String,
    /// The issue assigned.
    pub issue: u64,
    /// The login assigned or unassigned.
    pub login: String,
    /// `true` for an assignment, `false` for a removal.
    pub added: bool,
}

/// One `create_release` call, recorded by [`FakeGitHub`] (issue #33):
/// the release publish the executor asked for, exactly as the call
/// carried it. A tag published twice is visible here as a duplicate -
/// in On mode the executor's key guard makes that a bug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseCall {
    /// The repository released, `owner/name`.
    pub repo: String,
    /// The tag created (`v0.1.1`).
    pub tag: String,
    /// The commit the tag points at.
    pub target_sha: String,
    /// The release body, exactly as posted.
    pub notes: String,
}

/// One `run_workflow` call, recorded by [`FakeGitHub`] (issue #34): the
/// deploy re-run the rollback asked for - the trigger of an undo, so a
/// test asserts exactly which workflow ran with which input value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowCall {
    /// The repository the workflow ran on, `owner/name`.
    pub repo: String,
    /// The workflow file or name that was re-run.
    pub workflow: String,
    /// The workflow input that carries the tag (`deploy_tag`).
    pub input: String,
    /// The input's value: the tag to deploy.
    pub value: String,
}

/// One `create_issue` call, recorded by [`FakeGitHub`] (issue #34): the
/// rollback issue the watch asked for, exactly as it carried it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueCall {
    /// The repository the issue went to, `owner/name`.
    pub repo: String,
    /// The issue title, exactly as posted.
    pub title: String,
    /// The issue body, exactly as posted.
    pub body: String,
    /// The labels the issue was created with.
    pub labels: Vec<String>,
    /// The number the fake answered with (`1000 + n`, issue #34).
    pub number: u64,
    /// The creation timestamp as the fake answers reads with (empty -
    /// a fake takes no clock, the pattern of the default issue).
    pub created_at: String,
}

/// One `create_pull_request` call, recorded by [`FakeGitHub`]
/// (issue #128): the workspace setup's PR, exactly as it asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrCreateCall {
    /// The repository the PR went to, `owner/name`.
    pub repo: String,
    /// The PR title, exactly as asked.
    pub title: String,
    /// The head branch the PR opened.
    pub head: String,
    /// The base branch the PR opened onto.
    pub base: String,
    /// The PR body, exactly as asked.
    pub body: String,
    /// The number the fake answered with (`4000 + n`, issue #128).
    pub number: u64,
}

/// One merge call, recorded by [`FakeGitHub`] (issue #229): the standing
/// merge authorization's effect, in call order - repository, pull
/// request number and the pinned head the call was granted for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeCall {
    /// The repository the merge went to, `owner/name`.
    pub repo: String,
    /// The pull request the call merged.
    pub pr: u64,
    /// The pinned head the call expected and accepted.
    pub sha: String,
    /// The method the merge was sent with.
    pub method: MergeMethod,
}

/// One `edit_pull_request` call, recorded by [`FakeGitHub`]
/// (issue #172): the linkage gate's body write, exactly as the pass
/// asked for it - the appended or corrected reference included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrEditCall {
    /// The repository the PR lives in, `owner/name`.
    pub repo: String,
    /// The pull request whose body was set.
    pub pr: u64,
    /// The new body, exactly as asked.
    pub body: String,
}

/// One repository-hook call, recorded by [`FakeGitHub`] (issue #108):
/// the hook effect the sync asked for, in call order. The secret is
/// *never* recorded - a create call's shape is the url, never the
/// material that went with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookCall {
    /// The repository the call went to, `owner/name`.
    pub repo: String,
    /// `created` for a create, `deleted` for a delete, `updated` for
    /// a secret update on an adopted hook.
    pub action: String,
    /// The hook's id (the created hook's id on a create call).
    pub hook_id: u64,
    /// The relay url on a create call; empty on a delete.
    pub url: String,
}

/// One check-run call, recorded by [`FakeGitHub`] (issue #253): the
/// check-run effect the publisher asked for, in call order across
/// lists, creates and updates - so a test asserts the recovery read
/// happened before the write, and that a guard skipped the write
/// entirely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRunCall {
    /// `list`, `create` or `update`.
    pub call: String,
    /// The repository the call went to, `owner/name`.
    pub repo: String,
    /// The commit the call targeted (list/create); empty on an update.
    pub sha: String,
    /// The check's display name (create); empty otherwise.
    pub name: String,
    /// The stable external id (create); empty otherwise.
    pub external_id: String,
    /// The written state: `in_progress` or the terminal conclusion;
    /// empty on a list.
    pub result: String,
    /// The run's id (the created/updated run); 0 on a list.
    pub id: u64,
}

/// The queued conflict responses per `(repo, head)` (issue #128): each
/// creation attempt on that pair consumes one; an exhausted queue
/// creates the PR. `None` on the attempt means success.
type PrCreateFlaws = std::cell::RefCell<
    std::collections::BTreeMap<(String, String), std::collections::VecDeque<Option<GhError>>>,
>;

/// The queued failure responses of `edit_pull_request`, keyed per
/// `(repo, pr)` (issue #172) - the edit-flaw twin of [`PrCreateFlaws`].
type PrEditFlaws = std::cell::RefCell<
    std::collections::BTreeMap<(String, u64), std::collections::VecDeque<Option<GhError>>>,
>;

/// The id the fake's first comment answers (issue #235): posted and
/// preset comments alike number from 9500, clear of the created issues
/// (1000+), the created hooks (9000+) and the created check runs
/// (8000+).
const FAKE_COMMENT_ID_BASE: u64 = 9500;

/// The in-memory [`GitHub`] (ADR-0001 D2): the tests' fake. Everything
/// unconfigured answers read-only defaults - no PR for a branch, no checks,
/// no releases, an `unknown` branch CI, and a default open issue for any
/// issue never configured. Every `set_status` is recorded in the call order
/// of [`FakeGitHub::statuses`], every `comment` in [`FakeGitHub::comments`],
/// every `create_release` in [`FakeGitHub::releases_created`]. Every call is
/// counted in [`FakeGitHub::calls`], so a test can assert a
/// state caused no GitHub calls at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FakeGitHub {
    /// The pull requests per `(repo, branch)`, newest first. `RefCell`
    /// (issue #172): the edit's body rewrite reads back on the next
    /// read - the dedupe path an appended reference takes.
    prs: std::cell::RefCell<std::collections::BTreeMap<(String, String), Vec<PullRequest>>>,
    checks: std::collections::BTreeMap<(String, u64), Vec<Check>>,
    issues: std::collections::BTreeMap<(String, u64), Issue>,
    releases: std::collections::BTreeMap<String, Vec<Release>>,
    /// The repo's issue list, newest first, as `gh issue list` answers
    /// it (issue #35). Unconfigured repos answer no issues.
    recent: std::collections::BTreeMap<String, Vec<Issue>>,
    /// The repo's pull-request list, newest first, as `gh pr list
    /// --state merged` answers it (issue #35). Unconfigured repos answer
    /// no pull requests.
    recent_prs: std::collections::BTreeMap<String, Vec<PullRequest>>,
    /// The open pull requests per repo (issue #196), as gh `pr list
    /// --state open` answers - the import's candidates.
    open_prs: std::collections::BTreeMap<String, Vec<OpenPr>>,
    diffs: std::collections::BTreeMap<(String, u64), String>,
    /// Branch-head CI per `(repo, branch)` (issue #33). Unconfigured
    /// branches answer `unknown`.
    branch_cis: std::collections::BTreeMap<(String, String), (String, String)>,
    /// Changed files per `(repo, pr)` (issue #33).
    files: std::collections::BTreeMap<(String, u64), Vec<String>>,
    /// Review submissions per `(repo, pr)` (issue #204), in the order
    /// the fake answers (ascending submission order, like the fetched
    /// history). Unconfigured PRs answer none.
    reviews: std::collections::BTreeMap<
        (String, u64),
        Vec<spiral_core::review_history::ReviewSubmission>,
    >,
    /// Deploy runs per `(repo, workflow)` (issue #34), in the configured
    /// order. Unconfigured workflows answer no runs.
    workflows: std::collections::BTreeMap<(String, String), Vec<Run>>,
    statuses: std::cell::RefCell<Vec<StatusCall>>,
    comments: std::cell::RefCell<Vec<CommentCall>>,
    /// Every label call, in call order (issue #31).
    labels: std::cell::RefCell<Vec<LabelCall>>,
    /// The teardown-fixture switch (issue #3916): when set, every
    /// `remove_label` call panics instead of answering - the cleanup
    /// walk's caught-throw fixture, letting a runner test observe that a
    /// step which panicked skips nothing. Off on every default fake.
    remove_label_panic: std::cell::Cell<bool>,
    remove_label_error: std::cell::Cell<bool>,
    /// Every assignee call, in call order (issue #41).
    assignees: std::cell::RefCell<Vec<AssigneeCall>>,
    /// The comment bodies per `(repo, issue)` - what `comment()` posted
    /// plus what [`FakeGitHub::with_comments`] preset - the read side of
    /// [`GitHub::issue_comments`] (issue #41).
    texts: std::cell::RefCell<std::collections::BTreeMap<(String, u64), Vec<String>>>,
    /// The comment bodies by id (issue #235): `(id → (repo, issue,
    /// body))`, the read side of the gate's dedup needle
    /// ([`GitHub::comment_id_for`]) and of [`GitHub::edit_comment`].
    /// Every comment - preset or posted - gets an id from 9500.
    comment_bodies: std::cell::RefCell<std::collections::BTreeMap<u64, (String, u64, String)>>,
    /// The id the next comment answers (issue #235), from 9500 - clear
    /// of both the created issues (1000+) and the created check runs
    /// (8000+).
    next_comment: std::cell::Cell<u64>,
    /// The labels each `(repo, issue)` carries right now (issue #235):
    /// the `add_label`/`remove_label` calls keep their call records AND
    /// this state, so the gate's stale-label cleanup reads the labels
    /// back the way the real `gh api …/labels` answers.
    label_state: std::cell::RefCell<std::collections::BTreeMap<(String, u64), Vec<String>>>,
    releases_created: std::cell::RefCell<Vec<ReleaseCall>>,
    /// Every `run_workflow` call, in call order (issue #34).
    workflow_calls: std::cell::RefCell<Vec<WorkflowCall>>,
    /// Every `create_issue` call, in call order (issue #34).
    issues_created: std::cell::RefCell<Vec<IssueCall>>,
    /// The number the next created issue answers (`create_issue`,
    /// issue #34): created issues number from 1000, clear of any
    /// configured issue.
    next_issue: std::cell::Cell<u64>,
    /// The repository hooks preconfigured per repo, as `gh api
    /// repos/<repo>/hooks` answers (issue #108). Unconfigured repos
    /// answer none.
    repo_hooks: std::collections::BTreeMap<String, Vec<RepoHook>>,
    /// The hooks the fake's `create_repo_hook` made live, per repo
    /// (issue #108) - `list_repo_hooks` answers the configured ones
    /// plus these.
    hooks_live: std::cell::RefCell<std::collections::BTreeMap<String, Vec<RepoHook>>>,
    /// Every hook call, in call order (issue #108).
    hook_calls: std::cell::RefCell<Vec<HookCall>>,
    /// The id the next created hook answers (`create_repo_hook`,
    /// issue #108): created hooks number from 9000.
    next_hook: std::cell::Cell<u64>,
    /// The check runs per `(repo, sha)` (issue #253), as
    /// `gh api repos/<repo>/commits/<sha>/check-runs` answers them -
    /// the configured ones plus every run the fake's check-run calls
    /// made. Unconfigured commits answer none.
    check_runs: std::cell::RefCell<std::collections::BTreeMap<(String, String), Vec<CheckRun>>>,
    /// Every check-run call, in call order (issue #253): lists,
    /// creates and updates, so a test asserts exactly what the
    /// publisher asked GitHub for.
    check_run_calls: std::cell::RefCell<Vec<CheckRunCall>>,
    /// The queued check-run failures (issue #253): each check-run call
    /// list, create or update, in call order - consumes one queued
    /// error and fails with it before doing anything else; an
    /// exhausted queue lets the call through. The publisher's bounded
    /// permission retries are tested against this.
    check_run_flaws: std::cell::RefCell<std::collections::VecDeque<GhError>>,
    /// The id the next created check run answers (`create_check_run`,
    /// issue #253): created runs number from 8000, clear of any
    /// configured run.
    next_check_run: std::cell::Cell<u64>,
    /// Every `create_pull_request` call, in call order (issue #128).
    pr_creates: std::cell::RefCell<Vec<PrCreateCall>>,
    /// Every `merge_pr` call, in call order (issue #229): the standing
    /// merge authorization's effects, so a test asserts exactly what
    /// the daemon asked GitHub to merge and at which pinned commit.
    merges: std::cell::RefCell<Vec<MergeCall>>,
    /// The rules every merge's target branch answers with.
    merge_rules: std::cell::RefCell<Vec<Value>>,
    /// The queued conflict responses per `(repo, head)` (issue #128):
    /// each creation attempt on that pair consumes one; an exhausted
    /// queue creates the PR. `None` on the attempt means success.
    pr_create_flaws: PrCreateFlaws,
    /// Every `edit_pull_request` call, in call order (issue #172): the
    /// linkage gate's body writes, so a test asserts exactly what the
    /// pass wrote and where.
    pr_edits: std::cell::RefCell<Vec<PrEditCall>>,
    /// The queued failure responses per `(repo, pr)` (issue #172): each
    /// edit attempt on that pair consumes one; an exhausted queue edits
    /// the PR. `None` on the attempt means success.
    pr_edit_flaws: PrEditFlaws,
    /// The per-PR by-number reads (issue #182): the reconciliation pass's
    /// `gh pr view <nr>` - the configured truths. An unconfigured
    /// (repo, number) answers `None` (the host carries no answer for one
    /// it has removed). `RefCell` (issue #172) so the edit's body
    /// rewrite reads back on the next read.
    prs_by_number: std::cell::RefCell<std::collections::BTreeMap<(String, u64), PullRequest>>,
    /// The queued per-PR read flaws (issue #182): each `pr()` call
    /// consumes one queued error and fails with it before doing anything
    /// else; an exhausted queue lets the call through - the same shape
    /// the check-run calls' flaw queue has (issue #253).
    pr_read_flaws: std::cell::RefCell<std::collections::VecDeque<GhError>>,
    /// The queued `pr_reviews` read flaws (issue #204): each review-history
    /// read consumes one queued error and fails with it; an exhausted
    /// queue lets the call through. The failed lookup the reconciliation
    /// tests inject (a 404, a rate limit).
    review_flaws: std::cell::RefCell<std::collections::VecDeque<GhError>>,
    /// The queued `set_status` flaws (issue #237): each `set_status`
    /// call on `repo` consumes one queued error and fails with it
    /// before recording anything; `None` = success. The permissions
    /// failure a fork's or install-token's status write hits - the
    /// executor's park path.
    set_status_flaws:
        std::cell::RefCell<std::collections::BTreeMap<String, std::collections::VecDeque<GhError>>>,
    /// The branch-protection required status checks per `(repo, branch)`
    /// (issue #237), as `gh api
    /// repos/<repo>/branches/<branch>/protection/required_status_checks`
    /// lists the contexts. Unconfigured means no protection: the read
    /// fails with gh's 404, the warning case.
    required_checks: std::collections::BTreeMap<(String, String), Vec<String>>,
    failing_repo: Option<String>,
    /// The token's introspection answer (issue #246): the canned `gh
    /// api /installation` JSON (`Some(Ok(..))`), or the canned
    /// failure (`Some(Err(stderr))`). Unconfigured, the call fails
    /// closed - the gate's `unverified` verdict - never an allow.
    token_answer: Option<Result<Value, String>>,
    /// Total calls, `Cell` because the trait reads through `&self`.
    calls: std::cell::Cell<u64>,
}

impl FakeGitHub {
    /// An empty fake that answers nothing but the defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// `remove_label` is refused.
    pub fn with_remove_label_error(self) -> Self {
        self.remove_label_error.set(true);
        self
    }

    /// The teardown fixture (issue #3916): set, the fake's
    /// `remove_label` panics instead of answering. The cleanup walk's
    /// runner-level regressions observe the later steps through it.
    pub fn with_remove_label_panic(self) -> Self {
        self.remove_label_panic.set(true);
        self
    }

    /// Configure the pull request of one branch.
    pub fn with_pr(self, repo: &str, branch: &str, pr: PullRequest) -> Self {
        self.prs
            .borrow_mut()
            .entry((repo.into(), branch.into()))
            .or_default()
            .push(pr.clone());
        // The by-number read sees the same truth (issue #182).
        self.prs_by_number
            .borrow_mut()
            .insert((repo.into(), pr.number), pr);
        self
    }

    /// Queue one per-PR read flaw (issue #182): the next `pr()` read
    /// consumes it and fails with it - the reconciliation tests inject
    /// the rate-limit and the unreachable reads precisely.
    pub fn with_pr_read_flaw(self, flaw: GhError) -> Self {
        self.pr_read_flaws.borrow_mut().push_back(flaw);
        self
    }

    /// Queue the edit answers for one `(repo, pr)` pair (issue #172):
    /// each `edit_pull_request` attempt on that pair consumes one -
    /// the bounded retry's flaky rate-limits (`Some(Err(..))` each) or
    /// a configured success (`None`). An exhausted or absent queue
    /// lets the edit through; only the edits that land are recorded in
    /// [`FakeGitHub::pr_edits`] and rewritten into the stored bodies.
    pub fn with_pr_edit_failures(
        self,
        repo: &str,
        pr: u64,
        failures: Vec<Option<GhError>>,
    ) -> Self {
        self.pr_edit_flaws
            .borrow_mut()
            .insert((repo.into(), pr), failures.into());
        self
    }

    /// Queue one review-history read flaw (issue #204): the next
    /// `pr_reviews` read consumes it and fails with it - the failed
    /// lookup the fold routes to `unknown`, never to approval or a block.
    pub fn with_review_flaw(self, flaw: GhError) -> Self {
        self.review_flaws.borrow_mut().push_back(flaw);
        self
    }

    /// Configure the checks of one pull request.
    pub fn with_checks(mut self, repo: &str, pr: u64, checks: Vec<Check>) -> Self {
        self.checks.insert((repo.into(), pr), checks);
        self
    }

    /// Configure one issue.
    pub fn with_issue(mut self, repo: &str, number: u64, issue: Issue) -> Self {
        self.issues.insert((repo.into(), number), issue);
        self
    }

    /// Configure the released list of one repo (newest first, like gh).
    pub fn with_releases(mut self, repo: &str, releases: Vec<Release>) -> Self {
        self.releases.insert(repo.into(), releases);
        self
    }

    /// Configure the repo's issue list, newest first, as gh `issue list`
    /// answers (issue #35).
    pub fn with_recent_issues(mut self, repo: &str, issues: Vec<Issue>) -> Self {
        self.recent.insert(repo.into(), issues);
        self
    }

    /// Configure the repo's pull-request list, newest first, as gh
    /// `pr list --state merged` answers (issue #35).
    pub fn with_recent_prs(mut self, repo: &str, prs: Vec<PullRequest>) -> Self {
        self.recent_prs.insert(repo.into(), prs);
        self
    }

    /// Configure the repo's open-pull-request list, newest first, as gh
    /// `pr list --state open` answers (issue #196).
    pub fn with_open_prs(mut self, repo: &str, prs: Vec<OpenPr>) -> Self {
        self.open_prs.insert(repo.into(), prs);
        self
    }

    /// Configure the diff of one pull request (issue #29).
    pub fn with_diff(mut self, repo: &str, pr: u64, diff: &str) -> Self {
        self.diffs.insert((repo.into(), pr), diff.into());
        self
    }

    /// Configure the CI conclusion of one branch's head (issue #33):
    /// `(conclusion, sha)` as the trait answers it.
    pub fn with_branch_ci(mut self, repo: &str, branch: &str, conclusion: &str, sha: &str) -> Self {
        self.branch_cis.insert(
            (repo.into(), branch.into()),
            (conclusion.into(), sha.into()),
        );
        self
    }

    /// Configure the changed files of one pull request (issue #33).
    pub fn with_files(mut self, repo: &str, pr: u64, files: Vec<String>) -> Self {
        self.files.insert((repo.into(), pr), files);
        self
    }

    /// Configure the review submissions of one pull request (issue
    /// #204), in the order the fetch answers (ascending submission
    /// order - the history's own shape the fold reads).
    pub fn with_reviews(
        mut self,
        repo: &str,
        pr: u64,
        reviews: Vec<spiral_core::review_history::ReviewSubmission>,
    ) -> Self {
        self.reviews.insert((repo.into(), pr), reviews);
        self
    }

    /// Configure the runs of one workflow (issue #34), in the order gh
    /// lists them (newest first).
    pub fn with_workflows(mut self, repo: &str, workflow: &str, runs: Vec<Run>) -> Self {
        self.workflows.insert((repo.into(), workflow.into()), runs);
        self
    }

    /// Configure the repository hooks of one repo (issue #108), as `gh
    /// api repos/<repo>/hooks` answers them.
    pub fn with_repo_hooks(mut self, repo: &str, hooks: Vec<RepoHook>) -> Self {
        self.repo_hooks.insert(repo.into(), hooks);
        self
    }

    /// Configure the check runs of one commit (issue #253), as `gh api
    /// repos/<repo>/commits/<sha>/check-runs` answers them - the
    /// pre-existing state a publisher's recovery read finds.
    pub fn with_check_runs(self, repo: &str, sha: &str, runs: Vec<CheckRun>) -> Self {
        self.check_runs
            .borrow_mut()
            .insert((repo.into(), sha.into()), runs);
        self
    }

    /// Queue check-run failures (issue #253): each check-run call -
    /// list, create or update, in call order - consumes one and fails
    /// with it, before doing anything else. An exhausted queue lets
    /// every later call through, so the bounded-retry tests script
    /// exactly as many failures as the bound allows.
    pub fn with_check_run_failures(self, flaws: Vec<GhError>) -> Self {
        self.check_run_flaws.borrow_mut().extend(flaws);
        self
    }

    /// Every check-run call recorded so far, lists and writes together
    /// in call order (issue #253).
    pub fn check_run_calls(&self) -> Vec<CheckRunCall> {
        self.check_run_calls.borrow().clone()
    }

    /// The check runs the fake holds for `(repo, sha)` right now -
    /// configured ones plus everything its check-run calls made
    /// (issue #253), newest last.
    pub fn check_runs_of(&self, repo: &str, sha: &str) -> Vec<CheckRun> {
        self.check_runs
            .borrow()
            .get(&(repo.to_string(), sha.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    /// Take one queued check-run failure, if any (issue #253): the
    /// scripted flaw a call fails with before it does anything else.
    fn check_run_flaw(&self) -> Result<(), GhError> {
        match self.check_run_flaws.borrow_mut().pop_front() {
            Some(flaw) => Err(flaw),
            None => Ok(()),
        }
    }

    /// Make every call on `repo` fail - the per-item error isolation of one
    /// repo never stops the ingest pass (issue #16), and a failing
    /// `set_status` is the executor's failure path (issue #26).
    pub fn with_failing_repo(mut self, repo: &str) -> Self {
        self.failing_repo = Some(repo.into());
        self
    }

    /// Queue the failure responses of `set_status` per `repo`
    /// (issue #237): the fake answers each call with the queue's next
    /// error, then records freely once the queue is exhausted - the
    /// refused status write (an HTTP 403/404, the permissions class).
    pub fn with_set_status_failures(self, repo: &str, flaws: Vec<GhError>) -> Self {
        self.set_status_flaws
            .borrow_mut()
            .entry(repo.into())
            .or_default()
            .extend(flaws);
        self
    }

    /// Configure the branch-protection required status checks of one
    /// branch (issue #237), as the protection read answers the
    /// contexts' names.
    pub fn with_required_checks(mut self, repo: &str, branch: &str, contexts: Vec<String>) -> Self {
        self.required_checks
            .insert((repo.into(), branch.into()), contexts);
        self
    }

    /// Configure the token's introspection answer (issue #246): the
    /// canned JSON the fake's `gh api /installation` read answers -
    /// the installation object's `permissions` map (or the bare map).
    /// The gate parses it at the call, so a malformed shape is the
    /// gate's `unverified` verdict at run time, not a build error.
    pub fn with_token_permissions(mut self, answer: Value) -> Self {
        self.token_answer = Some(Ok(answer));
        self
    }

    /// Configure the token's introspection failure (issue #246): the
    /// canned stderr the fake's read fails with - a non-App token, no
    /// network, the endpoint unreachable. The gate's `unverified`
    /// verdict names it.
    pub fn with_token_permissions_error(mut self, stderr: &str) -> Self {
        self.token_answer = Some(Err(stderr.into()));
        self
    }

    /// Queue the failure responses of `create_pull_request` per
    /// `(repo, head)` (issue #128): the fake answers each attempt with
    /// the queue's next response (`None` = success), then creates
    /// freely once the queue is exhausted - the conflict race a PR
    /// creation retries through.
    pub fn with_pr_create_failures(
        self,
        repo: &str,
        head: &str,
        flaws: Vec<Option<GhError>>,
    ) -> Self {
        self.pr_create_flaws
            .borrow_mut()
            .entry((repo.into(), head.into()))
            .or_default()
            .extend(flaws);
        self
    }

    /// Queue `count` conflict responses for `create_pull_request` per
    /// `(repo, head)` (issue #128), each the same conflict error - the
    /// two in-flight creations a setup's PR retry races through.
    pub fn with_conflict_creates(
        self,
        repo: &str,
        head: &str,
        count: usize,
        conflict: GhError,
    ) -> Self {
        self.with_pr_create_failures(repo, head, vec![Some(conflict); count])
    }

    /// Every `create_pull_request` call recorded so far, in call order
    /// (issue #128).
    pub fn pr_creates(&self) -> Vec<PrCreateCall> {
        self.pr_creates.borrow().clone()
    }

    /// The pull-request edit calls so far, in call order (issue #172):
    /// every body write the linkage gate asked for - the appended and
    /// the corrected references alike. Failed attempts never record
    /// (the write the retry never got through is `pr_edit_flaws`' story,
    /// told by the park span it leaves).
    pub fn pr_edits(&self) -> Vec<PrEditCall> {
        self.pr_edits.borrow().clone()
    }

    /// Set the target branch rules later merges resolve against.
    pub fn set_branch_rules(&self, rules: Vec<Value>) {
        *self.merge_rules.borrow_mut() = rules;
    }

    /// The merge calls so far, in call order (issue #229): every
    /// standing-merge authorization effect the runner asked for.
    pub fn merges(&self) -> Vec<MergeCall> {
        self.merges.borrow().clone()
    }

    /// How many GitHub calls were made in total.
    pub fn calls(&self) -> u64 {
        self.calls.get()
    }

    /// Every `set_status` call recorded so far, in call order (issue #26).
    /// The fake is read through `&self` (the rest of the trait is), so the
    /// record lives behind a `RefCell` - a clone of the record comes back.
    pub fn statuses(&self) -> Vec<StatusCall> {
        self.statuses.borrow().clone()
    }

    /// Every `comment` call recorded so far, in call order (issue #29).
    /// The fake is read through `&self`, so the record lives behind a
    /// `RefCell` - a clone of the record comes back.
    pub fn comments(&self) -> Vec<CommentCall> {
        self.comments.borrow().clone()
    }

    /// Every label call recorded so far, adds and removals together in
    /// call order (issue #31). The fake is read through `&self`, so the
    /// record lives behind a `RefCell` - a clone of the record comes
    /// back.
    pub fn labels(&self) -> Vec<LabelCall> {
        self.labels.borrow().clone()
    }

    /// Configure the issue's comment bodies `issue_comments` answers
    /// with (issue #41) - the agent's landed reporter comments a test
    /// wants the runner's `· summary` scan to find. Each preset body
    /// also registers with an id the gate's dedup read addresses.
    pub fn with_comments(self, repo: &str, number: u64, bodies: Vec<String>) -> Self {
        let key = (repo.to_string(), number);
        self.texts
            .borrow_mut()
            .entry(key)
            .or_default()
            .extend(bodies.clone());
        {
            let mut posted = self.comment_bodies.borrow_mut();
            for body in bodies {
                let id = FAKE_COMMENT_ID_BASE + self.next_comment.get();
                self.next_comment.set(self.next_comment.get() + 1);
                posted.insert(id, (repo.into(), number, body));
            }
        }
        self
    }

    /// Configure the labels one issue carries right now (issue #235):
    /// the merge-gate re-run's stale-label cleanup reads them; the
    /// `add_label`/`remove_label` calls keep the state fresh.
    pub fn with_issue_labels(self, repo: &str, number: u64, labels: Vec<String>) -> Self {
        self.label_state
            .borrow_mut()
            .insert((repo.into(), number), labels);
        self
    }

    /// Every assignee call recorded so far, assignments and removals
    /// together in call order (issue #41). The fake is read through
    /// `&self`, so the record lives behind a `RefCell` - a clone of the
    /// record comes back.
    pub fn assignees(&self) -> Vec<AssigneeCall> {
        self.assignees.borrow().clone()
    }

    /// Every `create_release` call recorded so far, in call order (issue
    /// #33). The fake is read through `&self`, so the record lives
    /// behind a `RefCell` - a clone of the record comes back.
    pub fn releases_created(&self) -> Vec<ReleaseCall> {
        self.releases_created.borrow().clone()
    }

    /// Every `run_workflow` call recorded so far, in call order (issue
    /// #34). The fake is read through `&self`, so the record lives
    /// behind a `RefCell` - a clone of the record comes back.
    pub fn workflow_calls(&self) -> Vec<WorkflowCall> {
        self.workflow_calls.borrow().clone()
    }

    /// Every hook call recorded so far, in call order (issue #108). The
    /// fake is read through `&self`, so the record lives behind a
    /// `RefCell` - a clone of the record comes back.
    pub fn hook_calls(&self) -> Vec<HookCall> {
        self.hook_calls.borrow().clone()
    }

    /// Every `create_issue` call recorded so far, in call order (issue
    /// #34). The fake is read through `&self`, so the record lives
    /// behind a `RefCell` - a clone of the record comes back.
    pub fn issues_created(&self) -> Vec<IssueCall> {
        self.issues_created.borrow().clone()
    }

    /// Count the call and fail when the repo was configured to fail.
    fn fail(&self, repo: &str) -> Result<(), GhError> {
        self.calls.set(self.calls.get() + 1);
        if self.failing_repo.as_deref() == Some(repo) {
            return Err(GhError::Failed {
                stderr: "simulated failure".into(),
            });
        }
        Ok(())
    }
}

impl GitHub for FakeGitHub {
    fn pr_for_branch(&self, repo: &str, branch: &str) -> Result<Option<PullRequest>, GhError> {
        self.fail(repo)?;
        Ok(self
            .prs
            .borrow()
            .get(&(repo.to_string(), branch.to_string()))
            .and_then(|prs| {
                prs.iter()
                    .max_by(|a, b| ordered_ts(&a.created_at).cmp(&ordered_ts(&b.created_at)))
                    .cloned()
            }))
    }

    fn pr(&self, repo: &str, number: u64) -> Result<Option<PullRequest>, GhError> {
        self.fail(repo)?;
        // A queued flaw consumes one read (the same shape the check-run
        // calls' flaw queue has, issue #253): the reconciliation's
        // rate-limit and unreachable tests inject the read's failure
        // precisely. An exhausted queue lets the call through.
        if let Some(flaw) = self.pr_read_flaws.borrow_mut().pop_front() {
            return Err(flaw);
        }
        if let Some(found) = self
            .prs_by_number
            .borrow()
            .get(&(repo.to_string(), number))
            .cloned()
        {
            return Ok(Some(found));
        }
        // The branch-keyed storage (`pr_for_branch`'s `prs`): a test may
        // have configured the pull request there; one scan by number,
        // and a miss stays the no-answer answer (`None`).
        Ok(self
            .prs
            .borrow()
            .iter()
            .filter(|((key_repo, _), _)| key_repo == repo)
            .flat_map(|(_, prs)| prs.iter())
            .find(|candidate| candidate.number == number)
            .cloned())
    }

    fn checks(&self, repo: &str, pr: u64) -> Result<Vec<Check>, GhError> {
        self.fail(repo)?;
        Ok(self
            .checks
            .get(&(repo.to_string(), pr))
            .cloned()
            .unwrap_or_default())
    }

    fn issue(&self, repo: &str, number: u64) -> Result<Issue, GhError> {
        self.fail(repo)?;
        Ok(self
            .issues
            .get(&(repo.to_string(), number))
            .cloned()
            .unwrap_or_else(|| Issue {
                number,
                state: "open".into(),
                title: format!("issue {number}"),
                body: None,
                created_at: String::new(),
                updated_at: String::new(),
                closed_at: None,
                author: String::new(),
            }))
    }

    fn releases(&self, repo: &str, _limit: usize) -> Result<Vec<Release>, GhError> {
        self.fail(repo)?;
        Ok(self.releases.get(repo).cloned().unwrap_or_default())
    }

    fn latest_stable_tag(&self, repo: &str) -> Result<Option<String>, GhError> {
        let releases = self.releases(repo, 1)?;
        Ok(releases
            .into_iter()
            .map(|release| release.tag)
            .find(|tag| !tag.contains("-preview.")))
    }

    /// The repo's issues touched after `since_ts` (issue #35): when
    /// `since_ts` reads as a timestamp, the ones whose `updated_at`
    /// reads after it - an issue without a usable touch stays (the
    /// store drops its repeats either way).
    fn recent_issues(&self, repo: &str, since_ts: &str) -> Result<Vec<Issue>, GhError> {
        self.fail(repo)?;
        let issues = self.recent.get(repo).cloned().unwrap_or_default();
        Ok(filter_after(issues, since_ts, |issue| {
            Some(issue.updated_at.clone())
        }))
    }

    /// The merged pull requests of `repo` merged after `since_ts`
    /// (issue #35). An open or closed (unmerged) pull request never
    /// comes back.
    fn recent_merged_prs(&self, repo: &str, since_ts: &str) -> Result<Vec<PullRequest>, GhError> {
        self.fail(repo)?;
        let prs: Vec<PullRequest> = self
            .recent_prs
            .get(repo)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|pr| pr.state == "merged" && pr.merged_at.is_some())
            .collect();
        Ok(filter_after(prs, since_ts, |pr| pr.merged_at.clone()))
    }

    fn open_pull_requests(&self, repo: &str, limit: usize) -> Result<Vec<OpenPr>, GhError> {
        self.fail(repo)?;
        Ok(self
            .open_prs
            .get(repo)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(limit)
            .collect())
    }

    fn pr_diff(&self, repo: &str, pr: u64) -> Result<String, GhError> {
        self.fail(repo)?;
        Ok(self
            .diffs
            .get(&(repo.to_string(), pr))
            .cloned()
            .unwrap_or_default())
    }

    fn default_branch_ci(&self, repo: &str, branch: &str) -> Result<(String, String), GhError> {
        self.fail(repo)?;
        Ok(self
            .branch_cis
            .get(&(repo.to_string(), branch.to_string()))
            .cloned()
            .unwrap_or_else(|| ("unknown".into(), String::new())))
    }

    fn pr_files(&self, repo: &str, pr: u64) -> Result<Vec<String>, GhError> {
        self.fail(repo)?;
        Ok(self
            .files
            .get(&(repo.to_string(), pr))
            .cloned()
            .unwrap_or_default())
    }

    fn pr_reviews(
        &self,
        repo: &str,
        pr: u64,
    ) -> Result<Vec<spiral_core::review_history::ReviewSubmission>, GhError> {
        if let Some(flaw) = self.review_flaws.borrow_mut().pop_front() {
            return Err(flaw);
        }
        self.fail(repo)?;
        Ok(self
            .reviews
            .get(&(repo.to_string(), pr))
            .cloned()
            .unwrap_or_default())
    }

    fn create_release(
        &self,
        repo: &str,
        tag: &str,
        target_sha: &str,
        notes: &str,
    ) -> Result<(), GhError> {
        self.fail(repo)?;
        self.releases_created.borrow_mut().push(ReleaseCall {
            repo: repo.into(),
            tag: tag.into(),
            target_sha: target_sha.into(),
            notes: notes.into(),
        });
        Ok(())
    }

    fn comment(&self, repo: &str, number: u64, body: &str) -> Result<(), GhError> {
        self.fail(repo)?;
        self.comments.borrow_mut().push(CommentCall {
            repo: repo.into(),
            issue: number,
            body: body.into(),
        });
        let key = (repo.to_string(), number);
        self.texts
            .borrow_mut()
            .entry(key)
            .or_default()
            .push(body.into());
        // The gate's dedup read (issue #235): every posted comment gets
        // a stable id the `comment_id_for` scan and the `edit_comment`
        // update address.
        let id = FAKE_COMMENT_ID_BASE + self.next_comment.get();
        self.next_comment.set(self.next_comment.get() + 1);
        self.comment_bodies
            .borrow_mut()
            .insert(id, (repo.into(), number, body.into()));
        Ok(())
    }

    fn add_label(&self, repo: &str, number: u64, label: &str) -> Result<(), GhError> {
        self.fail(repo)?;
        self.labels.borrow_mut().push(LabelCall {
            repo: repo.into(),
            issue: number,
            label: label.into(),
            added: true,
        });
        let mut state = self.label_state.borrow_mut();
        let labels = state.entry((repo.into(), number)).or_default();
        if !labels.iter().any(|known| known == label) {
            labels.push(label.into());
        }
        Ok(())
    }

    fn remove_label(&self, repo: &str, number: u64, label: &str) -> Result<(), GhError> {
        if self.remove_label_panic.get() {
            std::panic::panic_any("label removal failed");
        }
        if self.remove_label_error.get() {
            return Err(GhError::Failed {
                stderr: "label removal refused".into(),
            });
        }
        self.fail(repo)?;
        self.labels.borrow_mut().push(LabelCall {
            repo: repo.into(),
            issue: number,
            label: label.into(),
            added: false,
        });
        if let Some(labels) = self
            .label_state
            .borrow_mut()
            .get_mut(&(repo.into(), number))
        {
            labels.retain(|known| known != label);
        }
        Ok(())
    }

    fn add_assignee(&self, repo: &str, number: u64, login: &str) -> Result<(), GhError> {
        self.fail(repo)?;
        self.assignees.borrow_mut().push(AssigneeCall {
            repo: repo.into(),
            issue: number,
            login: login.into(),
            added: true,
        });
        Ok(())
    }

    fn remove_assignee(&self, repo: &str, number: u64, login: &str) -> Result<(), GhError> {
        self.fail(repo)?;
        self.assignees.borrow_mut().push(AssigneeCall {
            repo: repo.into(),
            issue: number,
            login: login.into(),
            added: false,
        });
        Ok(())
    }

    fn issue_comments(&self, repo: &str, number: u64) -> Result<Vec<String>, GhError> {
        self.fail(repo)?;
        let key = (repo.to_string(), number);
        Ok(self.texts.borrow().get(&key).cloned().unwrap_or_default())
    }

    fn issue_labels(&self, repo: &str, number: u64) -> Result<Vec<String>, GhError> {
        self.fail(repo)?;
        Ok(self
            .label_state
            .borrow()
            .get(&(repo.to_string(), number))
            .cloned()
            .unwrap_or_default())
    }

    fn comment_id_for(
        &self,
        repo: &str,
        number: u64,
        needle: &str,
    ) -> Result<Option<u64>, GhError> {
        self.fail(repo)?;
        for (id, (comment_repo, comment_issue, body)) in self.comment_bodies.borrow().iter() {
            if comment_repo == repo && *comment_issue == number && body.contains(needle) {
                return Ok(Some(*id));
            }
        }
        Ok(None)
    }

    fn edit_comment(&self, repo: &str, comment_id: u64, body: &str) -> Result<(), GhError> {
        self.fail(repo)?;
        let (old, key) = {
            let mut bodies = self.comment_bodies.borrow_mut();
            let Some(entry) = bodies.get_mut(&comment_id) else {
                return Err(GhError::Failed {
                    stderr: format!("PATCH repos/…/issues/comments/{comment_id}: no such comment"),
                });
            };
            if entry.0 != repo {
                return Err(GhError::Failed {
                    stderr: format!(
                        "PATCH repos/…/issues/comments/{comment_id}: belongs to {}",
                        entry.0
                    ),
                });
            }
            let old = std::mem::replace(&mut entry.2, body.to_string());
            (old, (entry.0.clone(), entry.1))
        };
        // The texts map mirrors the comments API read: the edited body
        // replaces the old one there, so `issue_comments` sees the edit.
        if let Some(list) = self.texts.borrow_mut().get_mut(&key) {
            if let Some(slot) = list.iter_mut().find(|text| **text == old) {
                *slot = body.into();
            }
        }
        Ok(())
    }

    fn token_permissions(&self) -> Result<TokenPermissions, GhError> {
        match &self.token_answer {
            Some(Ok(answer)) => TokenPermissions::parse(answer).map_err(GhError::Json),
            // The configured failure, and the unconfigured fake (the
            // gate's fail-closed default): the verdict is `unverified`,
            // the reason names the canned stderr.
            Some(Err(stderr)) => Err(GhError::Failed {
                stderr: stderr.clone(),
            }),
            None => Err(GhError::Failed {
                stderr: "no token introspection answer configured (issue #246: the \
                         merge-scope gate fails closed)"
                    .into(),
            }),
        }
    }

    fn set_status(
        &self,
        repo: &str,
        sha: &str,
        context: &str,
        state: &str,
        description: &str,
    ) -> Result<(), GhError> {
        self.fail(repo)?;
        // The queued flaw, before anything is recorded (issue #237): a
        // refused write leaves no status behind.
        if let Some(error) = self
            .set_status_flaws
            .borrow_mut()
            .get_mut(repo)
            .and_then(|flaws| flaws.pop_front())
        {
            return Err(error);
        }
        self.statuses.borrow_mut().push(StatusCall {
            repo: repo.into(),
            sha: sha.into(),
            context: context.into(),
            state: state.into(),
            description: description.into(),
        });
        Ok(())
    }

    /// The branch protection of `(repo, branch)` (issue #237): the
    /// configured contexts; unconfigured is GitHub's 404 - no
    /// protection configured for the read to answer.
    fn required_status_checks(&self, repo: &str, branch: &str) -> Result<Vec<String>, GhError> {
        self.fail(repo)?;
        match self
            .required_checks
            .get(&(repo.to_string(), branch.to_string()))
        {
            Some(contexts) => Ok(contexts.clone()),
            None => Err(GhError::Failed {
                stderr: "gh: Not Found (HTTP 404)".into(),
            }),
        }
    }

    /// The repo's configured hooks plus the ones this fake created
    /// (issue #108), in id order, as `gh api repos/<repo>/hooks` lists.
    fn list_repo_hooks(&self, repo: &str) -> Result<Vec<RepoHook>, GhError> {
        self.fail(repo)?;
        let mut hooks: Vec<RepoHook> = self.repo_hooks.get(repo).cloned().unwrap_or_default();
        hooks.extend(
            self.hooks_live
                .borrow()
                .get(repo)
                .cloned()
                .unwrap_or_default(),
        );
        hooks.sort_by_key(|hook| hook.id);
        Ok(hooks)
    }

    /// Create the hook (issue #108): the answer is a fresh id, `active`
    /// at the url, and the call is recorded *without* the secret.
    fn create_repo_hook(&self, repo: &str, url: &str, _secret: &str) -> Result<RepoHook, GhError> {
        self.fail(repo)?;
        let id = 9000 + self.next_hook.get();
        self.next_hook.set(self.next_hook.get() + 1);
        self.hook_calls.borrow_mut().push(HookCall {
            repo: repo.into(),
            action: "created".into(),
            hook_id: id,
            url: url.into(),
        });
        self.hooks_live
            .borrow_mut()
            .entry(repo.to_string())
            .or_default()
            .push(RepoHook {
                id,
                active: true,
                url: url.into(),
            });
        Ok(RepoHook {
            id,
            active: true,
            url: url.into(),
        })
    }

    /// Delete the hook (issue #108): the hook leaves the live list and
    /// the delete is recorded.
    fn delete_repo_hook(&self, repo: &str, hook_id: u64) -> Result<(), GhError> {
        self.fail(repo)?;
        self.hook_calls.borrow_mut().push(HookCall {
            repo: repo.into(),
            action: "deleted".into(),
            hook_id,
            url: String::new(),
        });
        if let Some(hooks) = self.hooks_live.borrow_mut().get_mut(repo) {
            hooks.retain(|hook| hook.id != hook_id);
        }
        Ok(())
    }

    /// Update the adopted hook's secret (issue #108): the call is
    /// recorded - never the secret itself.
    fn update_repo_hook_secret(
        &self,
        repo: &str,
        hook_id: u64,
        _secret: &str,
    ) -> Result<(), GhError> {
        self.fail(repo)?;
        self.hook_calls.borrow_mut().push(HookCall {
            repo: repo.into(),
            action: "updated".into(),
            hook_id,
            url: String::new(),
        });
        Ok(())
    }

    /// The live check runs of the commit (issue #253): the configured
    /// ones plus every run a fake create made, in id order, as the
    /// checks API lists them.
    fn check_runs(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, GhError> {
        self.fail(repo)?;
        self.check_run_flaw()?;
        self.check_run_calls.borrow_mut().push(CheckRunCall {
            call: "list".into(),
            repo: repo.into(),
            sha: sha.into(),
            name: String::new(),
            external_id: String::new(),
            result: String::new(),
            id: 0,
        });
        let mut runs: Vec<CheckRun> = self
            .check_runs
            .borrow()
            .get(&(repo.to_string(), sha.to_string()))
            .cloned()
            .unwrap_or_default();
        runs.sort_by_key(|run| run.id);
        Ok(runs)
    }

    /// Create the check run (issue #253): the run goes into the
    /// commit's list with a fresh id (`8000 + n`) and every call is
    /// recorded exactly as the request carried it.
    fn create_check_run(
        &self,
        repo: &str,
        sha: &str,
        name: &str,
        external_id: &str,
        _output: (&str, &str),
        conclusion: Option<&str>,
    ) -> Result<CheckRun, GhError> {
        self.fail(repo)?;
        self.check_run_flaw()?;
        let id = 8000 + self.next_check_run.get();
        self.next_check_run.set(self.next_check_run.get() + 1);
        let run = CheckRun {
            id,
            name: name.into(),
            external_id: Some(external_id.into()),
            status: if conclusion.is_some() {
                "completed".into()
            } else {
                "in_progress".into()
            },
            conclusion: conclusion.map(str::to_string),
            head_sha: sha.into(),
        };
        self.check_run_calls.borrow_mut().push(CheckRunCall {
            call: "create".into(),
            repo: repo.into(),
            sha: sha.into(),
            name: name.into(),
            external_id: external_id.into(),
            result: run.conclusion.clone().unwrap_or_else(|| run.status.clone()),
            id,
        });
        self.check_runs
            .borrow_mut()
            .entry((repo.to_string(), sha.to_string()))
            .or_default()
            .push(run.clone());
        Ok(run)
    }

    /// Update the check run (issue #253): the run's state and conclusion
    /// take the request's shape and the call is recorded. An id the fake
    /// does not hold is gh's own error shape, not a silent no-op.
    fn update_check_run(
        &self,
        repo: &str,
        id: u64,
        _title: &str,
        _summary: &str,
        conclusion: Option<&str>,
    ) -> Result<CheckRun, GhError> {
        self.fail(repo)?;
        self.check_run_flaw()?;
        self.check_run_calls.borrow_mut().push(CheckRunCall {
            call: "update".into(),
            repo: repo.into(),
            sha: String::new(),
            name: String::new(),
            external_id: String::new(),
            result: conclusion.unwrap_or("in_progress").to_string(),
            id,
        });
        for runs in self.check_runs.borrow_mut().values_mut() {
            if let Some(run) = runs.iter_mut().find(|run| run.id == id) {
                run.status = if conclusion.is_some() {
                    "completed".into()
                } else {
                    "in_progress".into()
                };
                run.conclusion = conclusion.map(str::to_string);
                return Ok(run.clone());
            }
        }
        Err(GhError::Json(format!(
            "the fake holds no check run {id} to update"
        )))
    }

    fn workflow_runs(
        &self,
        repo: &str,
        workflow: &str,
        _limit: usize,
    ) -> Result<Vec<Run>, GhError> {
        self.fail(repo)?;
        Ok(self
            .workflows
            .get(&(repo.to_string(), workflow.to_string()))
            .cloned()
            .unwrap_or_default())
    }

    fn run_workflow(
        &self,
        repo: &str,
        workflow: &str,
        input: &str,
        value: &str,
    ) -> Result<(), GhError> {
        self.fail(repo)?;
        self.workflow_calls.borrow_mut().push(WorkflowCall {
            repo: repo.into(),
            workflow: workflow.into(),
            input: input.into(),
            value: value.into(),
        });
        Ok(())
    }

    fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[&str],
    ) -> Result<u64, GhError> {
        self.fail(repo)?;
        // Created issues number from 1000, clear of any configured issue
        // number; gh assigns monotonically increasing numbers as well.
        let number = 1000 + self.next_issue.get();
        self.next_issue.set(self.next_issue.get() + 1);
        self.issues_created.borrow_mut().push(IssueCall {
            repo: repo.into(),
            title: title.into(),
            body: body.into(),
            labels: labels.iter().map(|label| (*label).into()).collect(),
            number,
            created_at: String::new(),
        });
        Ok(number)
    }

    /// The open issues created through this fake carrying `label`
    /// (issue #37), newest first, as `gh issue list` orders. A created
    /// issue is open - what closed one is a test's own business, by
    /// reconfiguring `with_recent_issues` for the read the ingest sees.
    fn open_issues_with_label(&self, repo: &str, label: &str) -> Result<Vec<Issue>, GhError> {
        self.fail(repo)?;
        let calls = self.issues_created.borrow();
        let issues: Vec<Issue> = calls
            .iter()
            .filter(|call| call.repo == repo && call.labels.iter().any(|one| one == label))
            .map(|call| Issue {
                number: call.number,
                state: "open".into(),
                title: call.title.clone(),
                body: Some(call.body.clone()),
                created_at: call.created_at.clone(),
                updated_at: call.created_at.clone(),
                closed_at: None,
                author: "spiral".into(),
            })
            .collect();
        Ok(issues)
    }

    /// Open the pull request (issue #128): the queued flaw for
    /// `(repo, head)` answers first (a conflict the creation retries
    /// through), then the fake creates - numbered from 4000, clear of
    /// configured PRs - and every call reads back through
    /// [`FakeGitHub::pr_creates`].
    fn create_pull_request(
        &self,
        repo: &str,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<PullRequest, GhError> {
        self.fail(repo)?;
        let next_flaw = self
            .pr_create_flaws
            .borrow_mut()
            .get_mut(&(repo.to_string(), head.to_string()))
            .and_then(|flaws| flaws.pop_front());
        match next_flaw {
            Some(Some(fail)) => return Err(fail),
            Some(None) => {} // the configured success answer
            None => {}
        }
        let number = 4000 + self.pr_creates.borrow().len() as u64;
        let answer = PullRequest {
            number,
            title: title.into(),
            body: Some(body.into()),
            head_sha: String::new(),
            state: "open".into(),
            created_at: String::new(),
            merged_at: None,
            mergeable: None,
            merge_state: None,
        };
        self.pr_creates.borrow_mut().push(PrCreateCall {
            repo: repo.into(),
            title: title.into(),
            head: head.into(),
            base: base.into(),
            body: body.into(),
            number,
        });
        Ok(answer)
    }

    /// Set one pull request's body (issue #172): the queued flaw for
    /// `(repo, pr)` answers first - the flaky write the bounded retry
    /// fights through - then the fake records the call and rewrites the
    /// stored bodies (by branch and by number), so the next read sees
    /// the edit the way the real GitHub would.
    fn edit_pull_request(&self, repo: &str, pr: u64, body: &str) -> Result<(), GhError> {
        self.fail(repo)?;
        let next_flaw = self
            .pr_edit_flaws
            .borrow_mut()
            .get_mut(&(repo.to_string(), pr))
            .and_then(|flaws| flaws.pop_front());
        if let Some(Some(fail)) = next_flaw {
            return Err(fail);
        }
        for branch_prs in self.prs.borrow_mut().values_mut() {
            for stored in branch_prs.iter_mut().filter(|stored| stored.number == pr) {
                stored.body = Some(body.into());
            }
        }
        if let Some(stored) = self
            .prs_by_number
            .borrow_mut()
            .get_mut(&(repo.to_string(), pr))
        {
            stored.body = Some(body.into());
        }
        self.pr_edits.borrow_mut().push(PrEditCall {
            repo: repo.into(),
            pr,
            body: body.into(),
        });
        Ok(())
    }

    /// Merge the pull request (issue #229): the pinned-commit guard
    /// first - the configured pull request's head and state answer for
    /// the adapter's fresh read, a moved head or a non-open pull
    /// request refuses - then the call records and the fake's PR
    /// answers `merged` with the next ingest's `merged_at` unset (the
    /// caller stamps it when the merge record needs one).
    fn merge_pr(
        &self,
        repo: &str,
        pr: u64,
        expected_sha: &str,
        methods: &[MergeMethod],
    ) -> Result<MergeDecision, GhError> {
        self.fail(repo)?;
        // The fake's fresh read: the configured truth answers for the
        // `pr view` the adapter issues (issue #182's by-number read).
        // An unconfigured pull request has no head to compare, so the
        // merge refuses (fail closed).
        let Some(PullRequest {
            state, head_sha, ..
        }) = self
            .prs_by_number
            .borrow()
            .get(&(repo.to_string(), pr))
            .cloned()
        else {
            return Err(GhError::Failed {
                stderr: format!("pr merge: pr view {pr}: no such pull request"),
            });
        };
        if state != "open" {
            return Err(GhError::Failed {
                stderr: format!("pr merge: pull request {pr} is {state}, not open"),
            });
        }
        if head_sha != expected_sha {
            return Err(GhError::Failed {
                stderr: format!(
                    "pr merge: the head moved after the review ({expected_sha} was pinned, \
                     {head_sha} is live) - the standing merge authorization refuses"
                ),
            });
        }
        let rules = self.merge_rules.borrow();
        let decided =
            merge_method::resolve(methods, Some(rules.as_slice()), None).map_err(|why| {
                GhError::Failed {
                    stderr: format!("pr merge: {why}"),
                }
            })?;
        self.merges.borrow_mut().push(MergeCall {
            repo: repo.into(),
            pr,
            sha: expected_sha.into(),
            method: decided.method,
        });
        Ok(decided)
    }
}

/// Chronological key of an RFC 3339 UTC timestamp (spiral-core `ts_key`),
/// for ordering that survives fractional seconds.
fn ordered_ts(ts: &str) -> Option<(u64, u64, u64, u64, u64, u64, u64)> {
    spiral_core::span::ts_key(ts)
}

/// Filter the newest facts down to the ones touched after `since_ts`
/// (issue #35): when `since_ts` reads as a timestamp, only the facts
/// with a usable timestamp after it - a fact whose timestamp does not
/// read is kept (the caller cannot place it, and the store still drops
/// its repeats); when `since_ts` does not read, the caller's list whole.
fn filter_after<T, F: Fn(&T) -> Option<String>>(facts: Vec<T>, since_ts: &str, ts_of: F) -> Vec<T> {
    let Some(since) = ordered_ts(since_ts) else {
        return facts;
    };
    let mut kept = Vec::new();
    for fact in facts {
        let usable = ts_of(&fact).and_then(|ts| ordered_ts(&ts));
        if usable.is_none_or(|ts| ts > since) {
            kept.push(fact);
        }
    }
    kept
}

/// The `gh` CLI implementation of [`GitHub`] (ADR-0001 F6): every call runs
/// `gh <subcommand> … --json …`, is killed [`GH_TIMEOUT_SECS`] seconds in,
/// and no token is read or stored (ADR-0001 D12) - `gh` brings its own
/// auth, found on `PATH`.
#[derive(Debug, Clone)]
pub struct GhCli {
    timeout: Duration,
}

impl Default for GhCli {
    fn default() -> Self {
        GhCli {
            timeout: Duration::from_secs(GH_TIMEOUT_SECS),
        }
    }
}

impl GhCli {
    /// A gh client with the default 30-second per-call limit.
    pub fn new() -> Self {
        Self::default()
    }

    /// A gh client with a different per-call limit (tests of the bounded
    /// run use this; the shipped default is the [`GH_TIMEOUT_SECS`] const).
    pub fn with_timeout(timeout: Duration) -> Self {
        GhCli { timeout }
    }

    /// Run `gh` with `args`, capture its stdout and stderr, and return the
    /// three of them with the exit status. The child is killed when the
    /// timeout closes in. The JSON calls parse `stdout`; the write calls
    /// (`api`, issue #26) read the exit status and carry `stderr` in the
    /// error.
    pub(crate) fn gh_capture(
        &self,
        args: &[String],
    ) -> Result<(Vec<u8>, Vec<u8>, ExitStatus), GhError> {
        let mut cmd = Command::new("gh");
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| GhError::Spawn(e.to_string()))?;
        // Drain both pipes from their own threads, so a chatty gh never
        // blocks on a full pipe while the poll loop waits for exit.
        let stdout_pipe = child.stdout.take().expect("stdout is piped");
        let stderr_pipe = child.stderr.take().expect("stderr is piped");
        let stdout_reader = thread::spawn(move || {
            let mut buffer = Vec::new();
            let mut pipe = stdout_pipe;
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        });
        let stderr_reader = thread::spawn(move || {
            let mut buffer = Vec::new();
            let mut pipe = stderr_pipe;
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        });
        let finished = wait_for(
            self.timeout,
            &mut || child.try_wait().map(|status| status.is_some()),
            // The shipped path drives the wall clock; tests inject a
            // virtual clock into the same loop (issue #156).
            &mut WallClock::new(),
        )
        .map_err(|e| GhError::Spawn(e.to_string()))?;
        if !finished {
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(GhError::TimedOut {
                seconds: self.timeout.as_secs(),
            });
        }
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        let status = child.wait().map_err(|e| GhError::Failed {
            stderr: e.to_string(),
        })?;
        Ok((stdout, stderr, status))
    }

    /// Run a JSON-carrying `gh` call and parse its stdout.
    fn gh_json(&self, args: &[String]) -> Result<Value, GhError> {
        let (stdout, stderr, status) = self.gh_capture(args)?;
        if status.success() {
            let text = String::from_utf8_lossy(&stdout);
            return serde_json::from_str::<Value>(&text).map_err(|e| GhError::Json(e.to_string()));
        }
        Err(GhError::Failed {
            stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        })
    }

    /// The three review surfaces of one pull request (issue #4973): the
    /// review bodies, the inline threads and the conversation. Any failed
    /// read fails the whole call.
    pub fn review_feedback(&self, repo: &str, pr: u64) -> Result<Value, GhError> {
        let pages = |path: String| {
            self.gh_json(&[
                "api".to_string(),
                format!("repos/{repo}/{path}?per_page=100"),
                "--paginate".into(),
                "--slurp".into(),
            ])
        };
        // REST reviews carry no edit time, so they come from GraphQL.
        let (owner, name) = repo.split_once('/').ok_or_else(|| GhError::Failed {
            stderr: format!("not an owner/name repository: {repo}"),
        })?;
        let (reviews, head_at) = graphql_reviews(&self.gh_json(&[
            "api".to_string(),
            "graphql".into(),
            "--paginate".into(),
            "--slurp".into(),
            "-f".into(),
            format!("owner={owner}"),
            "-f".into(),
            format!("name={name}"),
            "-F".into(),
            format!("pr={pr}"),
            "-f".into(),
            format!("query={REVIEWS_QUERY}"),
        ])?)?;
        Ok(serde_json::json!({
            "reviews": reviews,
            "head_at": head_at,
            "inline": pages(format!("pulls/{pr}/comments"))?,
            "conversation": pages(format!("issues/{pr}/comments"))?,
        }))
    }

    /// Run a `gh` call whose success is its exit status and whose stdout
    /// this caller does not parse - the write calls, `api` (issue #26:
    /// the status response body needs no reading).
    fn gh_run(&self, args: &[String]) -> Result<(), GhError> {
        let (_, stderr, status) = self.gh_capture(args)?;
        if status.success() {
            return Ok(());
        }
        Err(GhError::Failed {
            stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        })
    }
}

const REVIEWS_QUERY: &str = "query($owner:String!,$name:String!,$pr:Int!,$endCursor:String){\
repository(owner:$owner,name:$name){pullRequest(number:$pr){\
commits(last:1){nodes{commit{committedDate}}}\
reviews(first:100,after:$endCursor){pageInfo{hasNextPage endCursor}\
nodes{databaseId author{__typename login} body state submittedAt lastEditedAt}}}}}";

/// The slurped pages of [`REVIEWS_QUERY`] as REST-shaped reviews (with
/// `edited_at`) and the head commit's time.
fn graphql_reviews(value: &Value) -> Result<(Vec<Value>, String), GhError> {
    let odd = |what: &str| GhError::Json(format!("the review query answered without {what}"));
    let mut reviews = Vec::new();
    let mut head_at = None;
    for page in value.as_array().ok_or_else(|| odd("pages"))? {
        let pull = page
            .pointer("/data/repository/pullRequest")
            .ok_or_else(|| odd("the pull request"))?;
        head_at = pull
            .pointer("/commits/nodes/0/commit/committedDate")
            .and_then(Value::as_str);
        for node in pull
            .pointer("/reviews/nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| odd("reviews"))?
        {
            reviews.push(serde_json::json!({
                "id": node["databaseId"],
                "user": {"login": node["author"]["login"], "type": node["author"]["__typename"]},
                "body": node["body"],
                "state": node["state"],
                "submitted_at": node["submittedAt"],
                "edited_at": node["lastEditedAt"],
            }));
        }
    }
    let head_at = head_at.ok_or_else(|| odd("the head commit"))?.to_string();
    Ok((reviews, head_at))
}

#[cfg(test)]
mod graphql_review_tests {
    use serde_json::json;

    #[test]
    fn reviews_keep_their_edit_time_and_a_short_answer_is_refused() -> Result<(), super::GhError> {
        let pages = json!([{"data": {"repository": {"pullRequest": {
            "commits": {"nodes": [{"commit": {"committedDate": "2026-01-01T00:00:00Z"}}]},
            "reviews": {"nodes": [{"databaseId": 1, "author": {"__typename": "User", "login": "ann"},
                "body": "b", "state": "COMMENTED", "submittedAt": "2026-01-02T00:00:00Z",
                "lastEditedAt": "2026-01-03T00:00:00Z"}]}}}}}]);
        let (reviews, head_at) = super::graphql_reviews(&pages)?;
        assert_eq!(head_at, "2026-01-01T00:00:00Z");
        assert_eq!(reviews[0]["edited_at"], "2026-01-03T00:00:00Z");
        assert_eq!(reviews[0]["user"]["type"], "User");
        assert!(super::graphql_reviews(&json!([{"data": {}}])).is_err());
        Ok(())
    }
}

/// The bodies of the comments whose author has a say in the repository,
/// by GitHub's own `author_association`, or is an installed app.
fn trusted_bodies(comments: &[Value]) -> Vec<String> {
    comments
        .iter()
        .filter(|entry| {
            let association = entry.get("author_association").and_then(Value::as_str);
            let kind = entry.pointer("/user/type").and_then(Value::as_str);
            matches!(association, Some("OWNER" | "MEMBER" | "COLLABORATOR")) || kind == Some("Bot")
        })
        .filter_map(|entry| entry.get("body").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod trusted_comment_tests {
    use super::trusted_bodies;
    use serde_json::json;

    #[test]
    fn only_people_with_a_say_and_apps_are_read() {
        let comment = |association: &str, kind: &str, body: &str| json!({"author_association": association, "user": {"type": kind}, "body": body});
        let comments = [
            comment("OWNER", "User", "owner"),
            comment("NONE", "User", "stranger"),
            comment("CONTRIBUTOR", "User", "past contributor"),
            comment("NONE", "Bot", "app"),
            json!({"body": "no author"}),
        ];
        assert_eq!(trusted_bodies(&comments), ["owner", "app"]);
    }
}

impl GitHub for GhCli {
    fn pr_for_branch(&self, repo: &str, branch: &str) -> Result<Option<PullRequest>, GhError> {
        let args = vec![
            "pr".to_string(),
            "list".to_string(),
            "-R".into(),
            repo.into(),
            "--state".into(),
            "all".into(),
            "--head".into(),
            branch.into(),
            // `--head` matches the branch name alone, forks' included
            // (issue #5132): read them all, so a cap cannot hide ours
            // behind theirs before they are dropped.
            "--limit".into(),
            "1000".into(),
            "--json".into(),
            "number,title,body,headRefOid,state,createdAt,mergedAt,isCrossRepository,mergeable,mergeStateStatus"
                .into(),
        ];
        newest_own_pr(&self.gh_json(&args)?)
    }

    /// One pull request by number (issue #182): the reconciliation pass's
    /// per-row read. `gh pr view` answers one row's truth; a missing or
    /// removed pull request is gh's non-zero exit - the failure's
    /// `stderr` is what the pass classifies (never interpreted as a
    /// closure), `Ok(None)` never happens here.
    fn pr(&self, repo: &str, number: u64) -> Result<Option<PullRequest>, GhError> {
        let args = vec![
            "pr".to_string(),
            "view".to_string(),
            number.to_string(),
            "-R".into(),
            repo.into(),
            "--json".into(),
            "number,title,body,headRefOid,state,createdAt,mergedAt".into(),
        ];
        let value = self.gh_json(&args)?;
        // One view answers ONE object; the list parser's array shape is
        // a different command. A single row parsed from the object, an
        // error class on anything else - never a misread. The body rides
        // the read (issue #248): the visual-evidence gate's description.
        Ok(parse_pr_view(&value))
    }

    fn checks(&self, repo: &str, pr: u64) -> Result<Vec<Check>, GhError> {
        let args = vec![
            "pr".to_string(),
            "view".to_string(),
            pr.to_string(),
            "-R".into(),
            repo.into(),
            "--json".into(),
            "statusCheckRollup".into(),
        ];
        let value = self.gh_json(&args)?;
        parse_checks(&value)
    }

    fn issue(&self, repo: &str, number: u64) -> Result<Issue, GhError> {
        let args = vec![
            "issue".to_string(),
            "view".to_string(),
            number.to_string(),
            "-R".into(),
            repo.into(),
            "--json".into(),
            "number,createdAt,updatedAt,state,title,body,closedAt,author".into(),
        ];
        let value = self.gh_json(&args)?;
        parse_issue(&value)
    }

    /// The repo's newest issues (issue #35), at most
    /// [`RECENT_SCAN_LIMIT`], trimmed to the ones updated after
    /// `since_ts` on the client side - the search grammar would be a
    /// second vocabulary to break, the fetch stays one bounded read
    /// (ADR-0001 D5). The touch, not the creation, is the filter: an
    /// old issue reopened today must still be seen.
    fn recent_issues(&self, repo: &str, since_ts: &str) -> Result<Vec<Issue>, GhError> {
        let args = vec![
            "issue".to_string(),
            "list".to_string(),
            "-R".into(),
            repo.into(),
            "--limit".into(),
            RECENT_SCAN_LIMIT.to_string(),
            "--json".into(),
            "number,state,title,body,createdAt,updatedAt,author".into(),
        ];
        let value = self.gh_json(&args)?;
        let issues = parse_issue_list(&value)?;
        Ok(filter_after(issues, since_ts, |issue| {
            Some(issue.updated_at.clone())
        }))
    }

    /// The repo's open issues labelled `label` (issue #37): the
    /// engine analysis's read of its own improvement issues - at most
    /// [`RECENT_SCAN_LIMIT`], one bounded read, the same list shape
    /// `recent_issues` asks gh for, filtered server-side by state and
    /// label.
    fn open_issues_with_label(&self, repo: &str, label: &str) -> Result<Vec<Issue>, GhError> {
        let args = vec![
            "issue".to_string(),
            "list".to_string(),
            "-R".into(),
            repo.into(),
            "--state".into(),
            "open".into(),
            "--label".into(),
            label.into(),
            "--limit".into(),
            RECENT_SCAN_LIMIT.to_string(),
            "--json".into(),
            "number,state,title,body,createdAt,updatedAt,author".into(),
        ];
        let value = self.gh_json(&args)?;
        parse_issue_list(&value)
    }

    /// The repo's newest merged pull requests (issue #35), at most
    /// [`RECENT_SCAN_LIMIT`], trimmed on the client side to the ones
    /// merged after `since_ts` - the revert facts.
    fn recent_merged_prs(&self, repo: &str, since_ts: &str) -> Result<Vec<PullRequest>, GhError> {
        let args = vec![
            "pr".to_string(),
            "list".to_string(),
            "-R".into(),
            repo.into(),
            "--state".into(),
            "merged".into(),
            "--limit".into(),
            RECENT_SCAN_LIMIT.to_string(),
            "--json".into(),
            "number,title,body,mergedAt".into(),
        ];
        let value = self.gh_json(&args)?;
        let prs = parse_pr_list(&value)?
            .into_iter()
            .filter(|pr| pr.state == "merged" && pr.merged_at.is_some())
            .collect();
        Ok(filter_after(prs, since_ts, |pr| pr.merged_at.clone()))
    }

    /// The repo's open pull requests (issue #196), at most `limit`, as
    /// gh answers (newest first) - the import's candidates, each with
    /// its head facts (`headRefName`, `headRefOid`, `author`).
    fn open_pull_requests(&self, repo: &str, limit: usize) -> Result<Vec<OpenPr>, GhError> {
        let args = vec![
            "pr".to_string(),
            "list".to_string(),
            "-R".into(),
            repo.into(),
            "--state".into(),
            "open".into(),
            "--limit".into(),
            limit.to_string(),
            "--json".into(),
            "number,title,headRefName,headRefOid,author".into(),
        ];
        let value = self.gh_json(&args)?;
        parse_open_pr_list(&value)
    }

    fn latest_stable_tag(&self, repo: &str) -> Result<Option<String>, GhError> {
        let args = [
            "release",
            "list",
            "-R",
            repo,
            "--limit",
            "1",
            "--exclude-drafts",
            "--exclude-pre-releases",
            "--json",
            "tagName,publishedAt",
        ]
        .map(String::from);
        let listed = parse_release_list(&self.gh_json(&args)?)?;
        Ok(listed.into_iter().next().map(|(tag, _)| tag))
    }

    fn releases(&self, repo: &str, limit: usize) -> Result<Vec<Release>, GhError> {
        let args = vec![
            "release".to_string(),
            "list".to_string(),
            "-R".into(),
            repo.into(),
            "--limit".into(),
            limit.to_string(),
            "--json".into(),
            "tagName,publishedAt".into(),
        ];
        let list = self.gh_json(&args)?;
        let listed = parse_release_list(&list)?;
        // One view call per tag for the target commit; `releases` is the
        // only trait method that needs a second call, and the limit keeps
        // it bounded.
        let mut releases = Vec::with_capacity(listed.len());
        for (tag, published_at) in listed {
            let args = vec![
                "release".to_string(),
                "view".to_string(),
                tag.clone(),
                "-R".into(),
                repo.into(),
                "--json".into(),
                "targetCommitish".into(),
            ];
            let detail = self.gh_json(&args)?;
            releases.push(Release {
                tag,
                published_at,
                target_sha: parse_release_target(&detail)?,
            });
        }
        Ok(releases)
    }

    /// Set one commit status (issue #26): `gh api
    /// repos/<repo>/statuses/<sha>` with the state, context and
    /// description as form fields. The response body (a status object)
    /// goes unread; the exit status answers the call.
    fn set_status(
        &self,
        repo: &str,
        sha: &str,
        context: &str,
        state: &str,
        description: &str,
    ) -> Result<(), GhError> {
        let args = vec![
            "api".to_string(),
            format!("repos/{repo}/statuses/{sha}"),
            "-f".into(),
            format!("state={state}"),
            "-f".into(),
            format!("context={context}"),
            "-f".into(),
            format!("description={description}"),
        ];
        self.gh_run(&args)
    }

    /// The branch protection's required checks (issue #237):
    /// `gh api repos/<repo>/branches/<branch>/protection/required_status_checks`
    /// `{"contexts": [...]}` shape. GitHub removed the endpoint for
    /// repos without branch protection (gh's 404) and answers
    /// `contexts` as strings; a legacy object entry is read by its
    /// `context` key and anything else is skipped. The unreadable read
    /// is the caller's warning case, not a pass error.
    fn required_status_checks(&self, repo: &str, branch: &str) -> Result<Vec<String>, GhError> {
        let args = vec![
            "api".to_string(),
            format!("repos/{repo}/branches/{branch}/protection/required_status_checks"),
        ];
        let value = self.gh_json(&args)?;
        let contexts = value
            .get("contexts")
            .and_then(Value::as_array)
            .ok_or_else(|| GhError::Json("required status checks answered no contexts".into()))?;
        Ok(contexts
            .iter()
            .filter_map(|entry| match entry {
                Value::String(name) => Some(name.clone()),
                Value::Object(object) => object
                    .get("context")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                _ => None,
            })
            .collect())
    }

    /// The repo's hooks (issue #108): `gh api repos/<repo>/hooks` - a
    /// bounded read, the ids and configs the sync flow reconciles.
    fn list_repo_hooks(&self, repo: &str) -> Result<Vec<RepoHook>, GhError> {
        let args = vec!["api".to_string(), format!("repos/{repo}/hooks?per_page=50")];
        let value = self.gh_json(&args)?;
        parse_repo_hooks(&value)
    }

    /// Create the hook (issue #108): `gh api repos/<repo>/hooks` with
    /// the form fields GitHub's webhook create takes - `web` of push
    /// events, `json` content, the url and the signing secret. The
    /// secret lives only inside this call's arguments; the answer (a
    /// hook object) gives the created id.
    fn create_repo_hook(&self, repo: &str, url: &str, secret: &str) -> Result<RepoHook, GhError> {
        let args = vec![
            "api".to_string(),
            format!("repos/{repo}/hooks"),
            "-f".to_string(),
            "name=web".into(),
            "-f".into(),
            "active=true".into(),
            "-f".into(),
            "events[]=push".into(),
            "-f".into(),
            format!("config[url]={url}"),
            "-f".into(),
            "config[content_type]=json".into(),
            "-f".into(),
            format!("config[secret]={secret}"),
        ];
        let value = self.gh_json(&args)?;
        parse_repo_hooks(&value)?
            .into_iter()
            .next()
            .ok_or_else(|| GhError::Json("hook create answered no hook".into()))
    }

    /// Delete the hook (issue #108): `gh api -X DELETE
    /// repos/<repo>/hooks/<id>`. The response body goes unread; the
    /// exit status answers the call.
    fn delete_repo_hook(&self, repo: &str, hook_id: u64) -> Result<(), GhError> {
        let args = vec![
            "api".to_string(),
            "-X".into(),
            "DELETE".into(),
            format!("repos/{repo}/hooks/{hook_id}"),
        ];
        self.gh_run(&args)
    }

    /// Update the hook's secret (issue #108): `gh api -X PATCH
    /// repos/<repo>/hooks/<id>` - the config secret (and url and
    /// content type, so the update is whole). The secret lives only
    /// inside this call's arguments; the response body goes unread.
    fn update_repo_hook_secret(
        &self,
        repo: &str,
        hook_id: u64,
        secret: &str,
    ) -> Result<(), GhError> {
        let args = vec![
            "api".to_string(),
            "-X".into(),
            "PATCH".into(),
            format!("repos/{repo}/hooks/{hook_id}"),
            "-f".to_string(),
            format!("config[secret]={secret}"),
            "-f".into(),
            "config[content_type]=json".into(),
            "-f".into(),
            "config[active]=true".into(),
        ];
        self.gh_run(&args)
    }

    /// The check runs of the commit (issue #253): `gh api
    /// repos/<repo>/commits/<sha>/check-runs?per_page=100` - the runs
    /// array's rows parse into [`CheckRun`]s (id, name, external id,
    /// status, conclusion, head sha). The head-sha read answers the
    /// exact commit, never the branch's current head.
    fn check_runs(&self, repo: &str, sha: &str) -> Result<Vec<CheckRun>, GhError> {
        let args = vec![
            "api".to_string(),
            format!("repos/{repo}/commits/{sha}/check-runs?per_page=100"),
        ];
        let value = self.gh_json(&args)?;
        let entries = value
            .get("check_runs")
            .and_then(Value::as_array)
            .ok_or_else(|| GhError::Json("check-run list carries no check_runs".into()))?;
        entries.iter().map(parse_check_run).collect()
    }

    /// Create one check run (issue #253): `gh api
    /// repos/<repo>/check-runs` with the head sha, the name, the
    /// stable external id and the output title/summary as form fields
    /// a set `conclusion` completes the run, none leaves it
    /// `in_progress`. The answer (the created run) gives the id the
    /// recovery matches on.
    fn create_check_run(
        &self,
        repo: &str,
        sha: &str,
        name: &str,
        external_id: &str,
        output: (&str, &str),
        conclusion: Option<&str>,
    ) -> Result<CheckRun, GhError> {
        let (title, summary) = output;
        let mut args = vec![
            "api".to_string(),
            format!("repos/{repo}/check-runs"),
            "-F".into(),
            format!("head_sha={sha}"),
            "-f".into(),
            format!("name={name}"),
            "-f".into(),
            format!("external_id={external_id}"),
            "-f".into(),
            format!(
                "status={}",
                if conclusion.is_some() {
                    "completed"
                } else {
                    "in_progress"
                }
            ),
            "-f".into(),
            format!("output[title]={title}"),
            "-f".into(),
            format!("output[summary]={summary}"),
        ];
        if let Some(conclusion) = conclusion {
            args.push("-f".into());
            args.push(format!("conclusion={conclusion}"));
        }
        let value = self.gh_json(&args)?;
        parse_check_run(&value)
    }

    /// Update one check run (issue #253): `gh api -X PATCH
    /// repos/<repo>/check-runs/<id>` with the output title/summary -
    /// a set `conclusion` completes the run, none refreshes the
    /// in-progress state. The answer (the updated run) goes back.
    fn update_check_run(
        &self,
        repo: &str,
        id: u64,
        title: &str,
        summary: &str,
        conclusion: Option<&str>,
    ) -> Result<CheckRun, GhError> {
        let mut args = vec![
            "api".to_string(),
            "-X".into(),
            "PATCH".into(),
            format!("repos/{repo}/check-runs/{id}"),
            "-f".into(),
            format!("output[title]={title}"),
            "-f".into(),
            format!("output[summary]={summary}"),
        ];
        args.push("-f".into());
        args.push(format!(
            "status={}",
            if conclusion.is_some() {
                "completed"
            } else {
                "in_progress"
            }
        ));
        if let Some(conclusion) = conclusion {
            args.push("-f".into());
            args.push(format!("conclusion={conclusion}"));
        }
        let value = self.gh_json(&args)?;
        parse_check_run(&value)
    }

    /// The pull request diff (issue #29): `gh pr diff <pr>` - plain text
    /// on stdout, read straight through.
    fn pr_diff(&self, repo: &str, pr: u64) -> Result<String, GhError> {
        let args = vec![
            "pr".to_string(),
            "diff".to_string(),
            pr.to_string(),
            "-R".into(),
            repo.into(),
        ];
        let (stdout, stderr, status) = self.gh_capture(&args)?;
        if status.success() {
            return Ok(String::from_utf8_lossy(&stdout).into_owned());
        }
        Err(GhError::Failed {
            stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
        })
    }

    /// The branch-head CI (issue #33): `gh api
    /// repos/<repo>/commits/<branch>/status` - the combined commit
    /// status of the branch's head commit, whose `state` is the
    /// conclusion and whose `sha` names the commit read.
    fn default_branch_ci(&self, repo: &str, branch: &str) -> Result<(String, String), GhError> {
        let args = vec![
            "api".to_string(),
            format!("repos/{repo}/commits/{branch}/status"),
        ];
        let value = self.gh_json(&args)?;
        let conclusion = as_string(value.get("state"), "commit status state")?.to_lowercase();
        let sha = value
            .get("sha")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok((conclusion, sha))
    }

    /// The changed files (issue #33): `gh pr view <pr> --json files` -
    /// the file paths, in gh's order, for the soak-path matching.
    fn pr_files(&self, repo: &str, pr: u64) -> Result<Vec<String>, GhError> {
        let args = vec![
            "pr".to_string(),
            "view".to_string(),
            pr.to_string(),
            "-R".into(),
            repo.into(),
            "--json".into(),
            "files".into(),
        ];
        let value = self.gh_json(&args)?;
        parse_pr_files(&value)
    }

    /// The review submissions of one pull request (issue #204): the
    /// reviews REST endpoint, paged whole (`--paginate --slurp`) so the
    /// answer is the complete history in ascending submission order.
    fn pr_reviews(
        &self,
        repo: &str,
        pr: u64,
    ) -> Result<Vec<spiral_core::review_history::ReviewSubmission>, GhError> {
        let args = vec![
            "api".to_string(),
            format!("repos/{repo}/pulls/{pr}/reviews?per_page=100"),
            "--paginate".into(),
            "--slurp".into(),
        ];
        let value = self.gh_json(&args)?;
        Ok(parse_pr_reviews(&value))
    }

    /// Publish one release (issue #33): `gh release create <tag>
    /// --target <sha> --notes <notes>`. The response (the release URL)
    /// goes unread; the exit status answers the call.
    fn create_release(
        &self,
        repo: &str,
        tag: &str,
        target_sha: &str,
        notes: &str,
    ) -> Result<(), GhError> {
        let args = vec![
            "release".to_string(),
            "create".to_string(),
            tag.into(),
            "-R".into(),
            repo.into(),
            "--target".into(),
            target_sha.into(),
            "--notes".into(),
            notes.into(),
        ];
        self.gh_run(&args)
    }

    /// Post one comment (issue #29): `gh issue comment <number>
    /// --body <body>`. The response goes unread; the exit status answers
    /// the call.
    fn comment(&self, repo: &str, number: u64, body: &str) -> Result<(), GhError> {
        let args = vec![
            "issue".to_string(),
            "comment".to_string(),
            number.to_string(),
            "-R".into(),
            repo.into(),
            "--body".into(),
            body.into(),
        ];
        self.gh_run(&args)
    }

    /// Add one label (issue #31): `gh issue edit <number> --add-label
    /// <label>`.
    fn add_label(&self, repo: &str, number: u64, label: &str) -> Result<(), GhError> {
        let args = vec![
            "issue".to_string(),
            "edit".to_string(),
            number.to_string(),
            "-R".into(),
            repo.into(),
            "--add-label".into(),
            label.into(),
        ];
        self.gh_run(&args)
    }

    /// Remove one label (issue #31): `gh issue edit <number>
    /// --remove-label <label>`.
    fn remove_label(&self, repo: &str, number: u64, label: &str) -> Result<(), GhError> {
        let args = vec![
            "issue".to_string(),
            "edit".to_string(),
            number.to_string(),
            "-R".into(),
            repo.into(),
            "--remove-label".into(),
            label.into(),
        ];
        self.gh_run(&args)
    }

    /// Assign one login (issue #41): `gh issue edit <number>
    /// --add-assignee <login>`.
    fn add_assignee(&self, repo: &str, number: u64, login: &str) -> Result<(), GhError> {
        let args = vec![
            "issue".to_string(),
            "edit".to_string(),
            number.to_string(),
            "-R".into(),
            repo.into(),
            "--add-assignee".into(),
            login.into(),
        ];
        self.gh_run(&args)
    }

    /// Unassign one login (issue #41): `gh issue edit <number>
    /// --remove-assignee <login>`.
    fn remove_assignee(&self, repo: &str, number: u64, login: &str) -> Result<(), GhError> {
        let args = vec![
            "issue".to_string(),
            "edit".to_string(),
            number.to_string(),
            "-R".into(),
            repo.into(),
            "--remove-assignee".into(),
            login.into(),
        ];
        self.gh_run(&args)
    }

    /// The issue's comment bodies (issue #41): `gh api
    /// repos/<repo>/issues/<number>/comments?per_page=50` - the same
    /// bounded read the daemon's `_summary_posted` scan made.
    fn issue_comments(&self, repo: &str, number: u64) -> Result<Vec<String>, GhError> {
        let args = vec![
            "api".to_string(),
            format!("repos/{repo}/issues/{number}/comments?per_page=50"),
        ];
        let value = self.gh_json(&args)?;
        let Some(list) = value.as_array() else {
            return Err(GhError::Json("issue comments: not a list".into()));
        };
        Ok(list
            .iter()
            .filter_map(|entry| entry.get("body").and_then(Value::as_str))
            .map(str::to_string)
            .collect())
    }

    /// `gh api repos/<repo>/issues/<number>/comments?per_page=100&since=…`
    /// (issue #4686): one page, bounded by the window the caller names.
    fn trusted_comments_since(
        &self,
        repo: &str,
        number: u64,
        since: &str,
    ) -> Result<Vec<String>, GhError> {
        let args = vec![
            "api".to_string(),
            format!("repos/{repo}/issues/{number}/comments?per_page=100&since={since}"),
        ];
        let value = self.gh_json(&args)?;
        let Some(list) = value.as_array() else {
            return Err(GhError::Json("issue comments: not a list".into()));
        };
        Ok(trusted_bodies(list))
    }

    /// The issue's labels (issue #235): `gh api
    /// repos/<repo>/issues/<number>/labels?per_page=50` - the read the
    /// gate's stale-label cleanup takes before it drops the prefix's
    /// stale members.
    fn issue_labels(&self, repo: &str, number: u64) -> Result<Vec<String>, GhError> {
        let args = vec![
            "api".to_string(),
            format!("repos/{repo}/issues/{number}/labels?per_page=50"),
        ];
        let value = self.gh_json(&args)?;
        let Some(list) = value.as_array() else {
            return Err(GhError::Json("issue labels: not a list".into()));
        };
        Ok(list
            .iter()
            .filter_map(|entry| entry.get("name").and_then(Value::as_str))
            .map(str::to_string)
            .collect())
    }

    /// The id of the issue's first comment carrying the needle (issue
    /// #235): the same comments read the bodies scan, but the `id` is
    /// kept - the handle the gate's edit-addressed dedup needs.
    fn comment_id_for(
        &self,
        repo: &str,
        number: u64,
        needle: &str,
    ) -> Result<Option<u64>, GhError> {
        let args = vec![
            "api".to_string(),
            format!("repos/{repo}/issues/{number}/comments?per_page=50"),
        ];
        let value = self.gh_json(&args)?;
        let Some(list) = value.as_array() else {
            return Err(GhError::Json("issue comments: not a list".into()));
        };
        for entry in list {
            let body = entry
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if body.contains(needle) {
                // The comments API answers an integer id; anything else
                // is an unreadable answer, not a missing needle.
                let id = entry
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| GhError::Json("issue comments: comment id missing".into()))?;
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// Edit one comment's body (issue #235): `gh api -X PATCH
    /// repos/<repo>/issues/comments/<id> -F body=<body>` - the dedup
    /// contract's update in place.
    fn edit_comment(&self, repo: &str, comment_id: u64, body: &str) -> Result<(), GhError> {
        let args = vec![
            "api".to_string(),
            "-X".to_string(),
            "PATCH".to_string(),
            format!("repos/{repo}/issues/comments/{comment_id}"),
            "-F".to_string(),
            format!("body={body}"),
        ];
        self.gh_run(&args)
    }

    /// The token's effective permissions (issue #246): `gh api
    /// /installation` - the installation endpoint's answer for the
    /// GitHub App the daemon authenticates as (`{"permissions":
    /// {…}}`), parsed by the core. A non-App token's 404/403 lands
    /// here as `GhError::Failed` - the gate's `unverified` verdict,
    /// never an allow.
    fn token_permissions(&self) -> Result<TokenPermissions, GhError> {
        let args = vec!["api".to_string(), "/installation".to_string()];
        let value = self.gh_json(&args)?;
        TokenPermissions::parse(&value).map_err(GhError::Json)
    }

    /// The deploy runs (issue #34): `gh run list --workflow <workflow>
    /// --limit <limit> --json headSha,headBranch,conclusion,completedAt`.
    fn workflow_runs(&self, repo: &str, workflow: &str, limit: usize) -> Result<Vec<Run>, GhError> {
        let args = vec![
            "run".to_string(),
            "list".to_string(),
            "-R".into(),
            repo.into(),
            "--workflow".into(),
            workflow.into(),
            "--limit".into(),
            limit.to_string(),
            "--json".into(),
            "headSha,headBranch,conclusion,completedAt".into(),
        ];
        let value = self.gh_json(&args)?;
        parse_run_list(&value)
    }

    /// The deploy re-run (issue #34): `gh workflow run <workflow>
    /// -R <repo> -f <input>=<value>`. The response goes unread; the
    /// exit status answers the call.
    fn run_workflow(
        &self,
        repo: &str,
        workflow: &str,
        input: &str,
        value: &str,
    ) -> Result<(), GhError> {
        let args = vec![
            "workflow".to_string(),
            "run".to_string(),
            workflow.into(),
            "-R".into(),
            repo.into(),
            "-f".into(),
            format!("{input}={value}"),
        ];
        self.gh_run(&args)
    }

    /// The rollback issue (issue #34): `gh issue create --title <title>
    /// --body <body> [--label <label>]…`. gh prints the new issue's URL
    /// on stdout; the number is its last path segment.
    fn create_issue(
        &self,
        repo: &str,
        title: &str,
        body: &str,
        labels: &[&str],
    ) -> Result<u64, GhError> {
        let mut args = vec![
            "issue".to_string(),
            "create".to_string(),
            "-R".into(),
            repo.into(),
            "--title".into(),
            title.into(),
            "--body".into(),
            body.into(),
        ];
        for label in labels {
            args.push("--label".into());
            args.push((*label).into());
        }
        let (stdout, stderr, status) = self.gh_capture(&args)?;
        if !status.success() {
            return Err(GhError::Failed {
                stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
            });
        }
        let printed = String::from_utf8_lossy(&stdout);
        let number = printed
            .trim()
            .rsplit('/')
            .next()
            .and_then(|tail| tail.trim().parse::<u64>().ok())
            .ok_or_else(|| {
                GhError::Json(format!(
                    "issue create printed no issue URL: {}",
                    printed.trim()
                ))
            })?;
        Ok(number)
    }

    /// Open the pull request (issue #128): `gh pr create --head <head>
    /// --base <base> --title <title> --body <body> -R <repo> --json
    /// number,url` - the number and URL the answer carries.
    fn create_pull_request(
        &self,
        repo: &str,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<PullRequest, GhError> {
        let args = vec![
            "pr".to_string(),
            "create".to_string(),
            "-R".into(),
            repo.into(),
            "--head".into(),
            head.into(),
            "--base".into(),
            base.into(),
            "--title".into(),
            title.into(),
            "--body".into(),
            body.into(),
            "--json".into(),
            "number,url".into(),
        ];
        let value = self.gh_json(&args)?;
        let number = value
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| GhError::Json("pr create: no number".into()))?;
        // gh's URL rides the answer; the setup record derives its own
        // owner/repo#n URL from the number, so the read needs nothing
        // more from this call.
        let _ = value
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(PullRequest {
            number,
            title: title.into(),
            body: Some(body.into()),
            head_sha: String::new(),
            state: "open".into(),
            created_at: String::new(),
            merged_at: None,
            mergeable: None,
            merge_state: None,
        })
    }

    /// Set one pull request's body (issue #172): `gh pr edit <pr>
    /// --body <body> -R <repo>` - the linkage gate's write, one call,
    /// the outcome the bounded retry reads. No read back: the next
    /// pass's `pr view` carries the new body the same way the real
    /// GitHub would.
    fn edit_pull_request(&self, repo: &str, pr: u64, body: &str) -> Result<(), GhError> {
        let args = vec![
            "pr".to_string(),
            "edit".to_string(),
            pr.to_string(),
            "--body".to_string(),
            body.to_string(),
            "-R".to_string(),
            repo.to_string(),
        ];
        self.gh_run(&args)
    }

    /// Merge the pull request (issue #229): the standing merge
    /// authorization's squash merge, under the pinned-commit guard. The
    /// adapter re-reads the pull request's live head and state first -
    /// `gh pr view <n> -R <repo> --json headRefOid,state` - and refuses
    /// the merge when the head moved after the review or the request is
    /// no longer open: the validation step that rejects an auto-merge
    /// whose commit changed. Only then does `gh pr merge --squash` run.
    fn merge_pr(
        &self,
        repo: &str,
        pr: u64,
        expected_sha: &str,
        methods: &[MergeMethod],
    ) -> Result<MergeDecision, GhError> {
        let view_args = vec![
            "pr".to_string(),
            "view".to_string(),
            pr.to_string(),
            "-R".into(),
            repo.into(),
            "--json".into(),
            "headRefOid,state,baseRefName".into(),
        ];
        let value = self.gh_json(&view_args)?;
        let state = value
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if state != "open" {
            return Err(GhError::Failed {
                stderr: format!("pr merge: pull request {pr} is {state:?}, not open"),
            });
        }
        let head = value
            .get("headRefOid")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if head != expected_sha {
            return Err(GhError::Failed {
                stderr: format!(
                    "pr merge: the head moved after the review ({expected_sha} was pinned, \
                     {head} is live) - the standing merge authorization refuses"
                ),
            });
        }
        let decided = if methods.is_empty() {
            merge_method::resolve(methods, None, None)
        } else {
            let base = value
                .get("baseRefName")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let rules = self.branch_rules(repo, base);
            let repository = self.gh_json(&["api".into(), format!("repos/{repo}")]).ok();
            merge_method::resolve(methods, rules.as_deref(), repository.as_ref())
        }
        .map_err(|why| GhError::Failed {
            stderr: format!("pr merge: {why}"),
        })?;
        self.gh_run(&[
            "pr".to_string(),
            "merge".to_string(),
            pr.to_string(),
            "-R".into(),
            repo.into(),
            format!("--{}", decided.method.name()),
        ])?;
        Ok(decided)
    }
}

impl GhCli {
    /// Every rule of one branch, or `None` when the read is incomplete: a
    /// later page may forbid what an earlier one allowed.
    fn branch_rules(&self, repo: &str, branch: &str) -> Option<Vec<Value>> {
        if branch.is_empty() {
            return None;
        }
        let branch = branch.replace('%', "%25").replace('#', "%23");
        let mut rules = Vec::new();
        for page in 1..=10 {
            let path = format!("repos/{repo}/rules/branches/{branch}?per_page=100&page={page}");
            let answer = self.gh_json(&["api".into(), path]).ok()?;
            let found = answer.as_array()?;
            rules.extend(found.iter().cloned());
            if found.len() < 100 {
                return Some(rules);
            }
        }
        None
    }
}

/// Poll `poll` until it returns `Ok(true)` or `timeout` of the clock
/// has passed; `Ok(false)` means "timed out". The clock is injected
/// (`spiral-test-timing::TestClock`, issue #156 - the generalization of
/// issue #16's injected sleep): the shipped path drives a real
/// [`WallClock`], the tests inject a [`VirtualClock`]-shaped step
/// function into the same loop, so the enforcement is tested without
/// spawning anything and without waiting on the wall clock (issue #16:
/// no test spawns a process).
pub(crate) fn wait_for(
    timeout: Duration,
    poll: &mut dyn FnMut() -> io::Result<bool>,
    clock: &mut dyn TestClock,
) -> io::Result<bool> {
    let start = clock.now();
    loop {
        if poll()? {
            return Ok(true);
        }
        if clock.now() - start >= timeout {
            return Ok(false);
        }
        clock.sleep(POLL_INTERVAL);
    }
}

// -- gh JSON parsers -------------------------------------------------------
//
// These unit-test the exact gh output shapes with canned values, so no
// network and no process is involved in testing the adapter.

/// Parse the error detail out of a JSON value: the message field when the
/// value is an object and has one, else its text form.
fn as_string(value: Option<&Value>, what: &str) -> Result<String, GhError> {
    match value {
        Some(Value::String(text)) => Ok(text.clone()),
        _ => Err(GhError::Json(format!("{what} is not a string"))),
    }
}

/// A nested string field: `value[field][key]` as a required string.
fn nested_string(value: &Value, field: &str, key: &str) -> Option<String> {
    value
        .get(field)
        .and_then(|inner| inner.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// gh's `pr view --json number,title,headRefOid,state,createdAt,mergedAt`:
/// ONE object, the reconciliation pass's per-row read (issue #182).
/// A value that is not that object answers `None` - the host carries no
/// such row (a removed PR), never a misread state.
/// gh's `mergeable` word; `UNKNOWN` (still being worked out) is no answer.
fn mergeable_of(value: &Value) -> Option<bool> {
    match value.get("mergeable").and_then(Value::as_str) {
        Some("MERGEABLE") => Some(true),
        Some("CONFLICTING") => Some(false),
        _ => None,
    }
}

fn parse_pr_view(value: &Value) -> Option<PullRequest> {
    let number = value.get("number")?.as_u64()?;
    Some(PullRequest {
        number,
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        body: value
            .get("body")
            .and_then(Value::as_str)
            .map(str::to_string),
        head_sha: as_string(value.get("headRefOid"), "pr headRefOid").unwrap_or_default(),
        state: value
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase(),
        created_at: as_string(value.get("createdAt"), "pr createdAt").unwrap_or_default(),
        merged_at: value
            .get("mergedAt")
            .and_then(Value::as_str)
            .map(str::to_string),
        mergeable: mergeable_of(value),
        merge_state: value
            .get("mergeStateStatus")
            .and_then(Value::as_str)
            .map(str::to_lowercase),
    })
}

/// The newest pull request of a listing whose head lives in the repository
/// itself. A fork's, or an entry that does not say, is never ours (issue
/// #5132).
fn newest_own_pr(value: &Value) -> Result<Option<PullRequest>, GhError> {
    let mut listed = value.clone();
    if let Some(entries) = listed.as_array_mut() {
        entries.retain(|e| e.get("isCrossRepository").and_then(Value::as_bool) == Some(false));
    }
    let mut prs = parse_pr_list(&listed)?;
    // Newest first on the client side, so the newest PR of the branch
    // wins whichever order gh listed in.
    prs.sort_by_key(|pr| std::cmp::Reverse(ordered_ts(&pr.created_at)));
    Ok(prs.into_iter().next())
}

/// gh's `pr list --json number,title,body,headRefOid,state,createdAt,mergedAt`.
fn parse_pr_list(value: &Value) -> Result<Vec<PullRequest>, GhError> {
    let entries = value
        .as_array()
        .ok_or_else(|| GhError::Json("pr list is not an array".into()))?;
    let mut prs = Vec::with_capacity(entries.len());
    for entry in entries {
        prs.push(parse_pr_object(entry)?);
    }
    Ok(prs)
}

/// One pull request from one gh JSON entry (`number,title,body,
/// headRefOid,state,createdAt,mergedAt`).
fn parse_pr_object(entry: &Value) -> Result<PullRequest, GhError> {
    Ok(PullRequest {
        number: entry
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| GhError::Json("pr has no number".into()))?,
        title: entry
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        body: entry
            .get("body")
            .and_then(Value::as_str)
            .map(str::to_string),
        head_sha: as_string(entry.get("headRefOid"), "pr headRefOid")?,
        state: as_string(entry.get("state"), "pr state")?.to_lowercase(),
        created_at: as_string(entry.get("createdAt"), "pr createdAt")?,
        merged_at: entry
            .get("mergedAt")
            .and_then(Value::as_str)
            .map(str::to_string),
        mergeable: mergeable_of(entry),
        merge_state: entry
            .get("mergeStateStatus")
            .and_then(Value::as_str)
            .map(str::to_lowercase),
    })
}

/// gh's `pr list --json number,title,headRefName,headRefOid,author` -
/// the import's candidate listing (issue #196).
fn parse_open_pr_list(value: &Value) -> Result<Vec<OpenPr>, GhError> {
    let entries = value
        .as_array()
        .ok_or_else(|| GhError::Json("pr list is not an array".into()))?;
    let mut prs = Vec::with_capacity(entries.len());
    for entry in entries {
        prs.push(parse_open_pr_object(entry)?);
    }
    Ok(prs)
}

/// One open pull request from one gh JSON entry (`number,title,
/// headRefName,headRefOid,author`). gh's `author` is a user object;
/// its `login` is the author the import stamps.
fn parse_open_pr_object(entry: &Value) -> Result<OpenPr, GhError> {
    Ok(OpenPr {
        number: entry
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| GhError::Json("pr has no number".into()))?,
        title: entry
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        head_sha: as_string(entry.get("headRefOid"), "pr headRefOid")?,
        branch: as_string(entry.get("headRefName"), "pr headRefName")?,
        author: entry
            .get("author")
            .and_then(|author| author.get("login"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

/// One check-run row → a [`CheckRun`] (issue #253). `external_id` and
/// `conclusion` may be null on GitHub's side; nulls survive as no
/// read, everything else is required.
fn parse_check_run(entry: &Value) -> Result<CheckRun, GhError> {
    Ok(CheckRun {
        id: entry
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| GhError::Json("check run has no id".into()))?,
        name: entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        external_id: entry
            .get("external_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        status: as_string(entry.get("status"), "check run status")?.to_lowercase(),
        conclusion: entry
            .get("conclusion")
            .and_then(Value::as_str)
            .map(str::to_lowercase),
        head_sha: as_string(entry.get("head_sha"), "check run head_sha")?,
    })
}

/// One status-rollup entry → a [`Check`], normalising both gh check runs
/// (`status`/`conclusion`) and commit-status entries (`state`). Entries
/// without a usable name are skipped.
fn parse_check(entry: &Value) -> Option<Check> {
    // A check run has a `name`, a commit status a `context`.
    let name = entry
        .get("name")
        .or_else(|| entry.get("context"))
        .and_then(Value::as_str)?
        .to_string();
    if let Some(status) = entry.get("status").and_then(Value::as_str) {
        let conclusion = entry
            .get("conclusion")
            .and_then(Value::as_str)
            .map(str::to_lowercase);
        return Some(Check {
            name,
            status: status.to_lowercase(),
            conclusion,
            completed_at: entry
                .get("completedAt")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }
    // Commit-status entry: `state` carries success/pending/failure.
    let state = entry.get("state").and_then(Value::as_str)?.to_lowercase();
    let (status, conclusion) = match state.as_str() {
        "pending" | "expected" => (state.clone(), None),
        other => ("completed".into(), Some(other.to_string())),
    };
    Some(Check {
        name,
        status,
        conclusion,
        completed_at: entry
            .get("completedAt")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// gh's `pr view --json statusCheckRollup`.
fn parse_checks(value: &Value) -> Result<Vec<Check>, GhError> {
    let rollup = value
        .get("statusCheckRollup")
        .and_then(Value::as_array)
        .ok_or_else(|| GhError::Json("no statusCheckRollup array".into()))?;
    let newest = spiral_core::ci_poll::newest_checks(rollup);
    Ok(newest.into_iter().filter_map(parse_check).collect())
}

/// gh's `issue view --json number,createdAt,updatedAt,state,title,body,closedAt,author`.
fn parse_issue(value: &Value) -> Result<Issue, GhError> {
    let author = nested_string(value, "author", "login")
        .or_else(|| nested_string(value, "author", "name"))
        .unwrap_or_default();
    Ok(Issue {
        number: value
            .get("number")
            .and_then(Value::as_u64)
            .ok_or_else(|| GhError::Json("issue has no number".into()))?,
        state: as_string(value.get("state"), "issue state")?.to_lowercase(),
        title: as_string(value.get("title"), "issue title")?,
        body: value
            .get("body")
            .and_then(Value::as_str)
            .map(str::to_string),
        created_at: as_string(value.get("createdAt"), "issue createdAt")?,
        updated_at: as_string(value.get("updatedAt"), "issue updatedAt")?,
        closed_at: value
            .get("closedAt")
            .and_then(Value::as_str)
            .map(str::to_string),
        author,
    })
}

/// gh's `issue list --json number,state,title,body,createdAt,updatedAt,author`
/// (issue #35): one entry per listed issue.
fn parse_issue_list(value: &Value) -> Result<Vec<Issue>, GhError> {
    let entries = value
        .as_array()
        .ok_or_else(|| GhError::Json("issue list is not an array".into()))?;
    entries.iter().map(parse_issue).collect()
}

/// gh's `release list --json tagName,publishedAt`: `(tag, published_at)`
/// pairs of published releases; drafts carry no `publishedAt` and are
/// skipped (nothing about them is a published fact).
fn parse_release_list(value: &Value) -> Result<Vec<(String, String)>, GhError> {
    let entries = value
        .as_array()
        .ok_or_else(|| GhError::Json("release list is not an array".into()))?;
    let mut listed = Vec::with_capacity(entries.len());
    for entry in entries {
        let tag = as_string(entry.get("tagName"), "release tagName")?;
        let Some(published_at) = entry.get("publishedAt").and_then(Value::as_str) else {
            continue;
        };
        listed.push((tag, published_at.to_string()));
    }
    Ok(listed)
}

/// gh's `release view --json targetCommitish`.
fn parse_release_target(value: &Value) -> Result<Option<String>, GhError> {
    Ok(value
        .get("targetCommitish")
        .and_then(Value::as_str)
        .map(str::to_string))
}

/// The hooks API's answer (issue #108): one entry per repository
/// webhook - `id`, `active` and `config.url`. The API never returns a
/// hook's secret, and this parse reads no other config key, so no
/// secret material can ride a hooks read back into the process.
fn parse_repo_hooks(value: &Value) -> Result<Vec<RepoHook>, GhError> {
    let entries = value
        .as_array()
        .ok_or_else(|| GhError::Json("hook list is not an array".into()))?;
    entries
        .iter()
        .map(|entry| {
            Ok(RepoHook {
                id: entry
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| GhError::Json("hook id is missing".into()))?,
                active: entry.get("active").and_then(Value::as_bool).unwrap_or(true),
                url: entry
                    .get("config")
                    .and_then(|config| config.get("url"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
        })
        .collect()
}

/// gh's `run list --json headSha,headBranch,conclusion,completedAt`
/// (issue #34): one entry per workflow run. A run still going carries
/// `null` for `conclusion` and `completedAt` - both read back as `None`.
fn parse_run_list(value: &Value) -> Result<Vec<Run>, GhError> {
    let entries = value
        .as_array()
        .ok_or_else(|| GhError::Json("run list is not an array".into()))?;
    let mut runs = Vec::with_capacity(entries.len());
    for entry in entries {
        runs.push(Run {
            head_sha: as_string(entry.get("headSha"), "run headSha")?,
            head_branch: as_string(entry.get("headBranch"), "run headBranch")?,
            conclusion: entry
                .get("conclusion")
                .and_then(Value::as_str)
                .map(str::to_string),
            completed_at: entry
                .get("completedAt")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }
    Ok(runs)
}

/// gh's `pr view --json files`: the changed file paths. Entries whose
/// `path` is not a string are skipped; a missing `files` array is a
/// shape error.
fn parse_pr_files(value: &Value) -> Result<Vec<String>, GhError> {
    let files = value
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| GhError::Json("no files array".into()))?;
    Ok(files
        .iter()
        .filter_map(|entry| entry.get("path").and_then(Value::as_str))
        .map(str::to_string)
        .collect())
}

/// The review history `gh api repos/…/pulls/…/reviews?per_page=100
/// --paginate --slurp` answers (issue #204): the reviews' JSON, the
/// pages slurped into one array of page-arrays, flattened in the
/// answer's order - ascending submission order, the API's own shape.
/// A plain single array (a page without slurp, or one short answer)
/// reads the same. Entries with no usable `id` are skipped, never a
/// shape error: a review the caller cannot order is a review the fold
/// cannot place.
fn parse_pr_reviews(value: &Value) -> Vec<spiral_core::review_history::ReviewSubmission> {
    use spiral_core::review_history::ReviewSubmission;
    let pages: Vec<&Value> = match value {
        // `--slurp`: one array whose members are each page's array.
        Value::Array(pages) => pages
            .iter()
            .flat_map(|page| match page {
                Value::Array(entries) => entries.iter().collect(),
                // A slurped answer with a bare member stays readable.
                entry => vec![entry],
            })
            .collect(),
        other => vec![other],
    };
    let mut submissions = Vec::new();
    for entry in pages {
        let Some(id) = entry.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let state = entry
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase();
        let reviewer = entry
            .pointer("/user/login")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let submitted_at = entry
            .get("submitted_at")
            .or_else(|| entry.get("submittedAt"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        submissions.push(ReviewSubmission {
            reviewer,
            state,
            submission: id,
            submitted_at,
        });
    }
    submissions
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_zero_limit_is_never_printed() {
        let shown = GhError::TimedOut { seconds: 0 }.to_string();
        assert_eq!(shown, "gh call killed at its time limit");
    }

    #[test]
    fn gh_timeout_is_thirty_seconds() {
        assert_eq!(GH_TIMEOUT_SECS, 30);
        assert_eq!(GhCli::default().timeout, Duration::from_secs(30));
    }

    /// The bounded-run loop keeps polling while the child runs and stops as
    /// soon as it is done - with an injected clock (issue #156: the
    /// virtual clock's auto-advance stands in for the sleep), no process
    /// spawned and no wall time spent.
    #[test]
    fn wait_for_returns_true_when_the_child_finishes() {
        let mut remaining = 2;
        let mut polls = 0;
        let mut clock = spiral_test_timing::VirtualClock::new();
        let start = clock.now();
        let done = wait_for(
            Duration::from_secs(30),
            &mut || {
                polls += 1;
                if remaining == 0 {
                    Ok(true)
                } else {
                    remaining -= 1;
                    Ok(false)
                }
            },
            &mut clock,
        )
        .expect("poll never errors");
        assert!(done, "the finishing poll wins");
        assert_eq!(polls, 3);
        // Two auto-advanced sleeps stand in for the child's exits.
        assert_eq!(clock.now() - start, 2 * POLL_INTERVAL);
    }

    /// A child still running at the timeout yields `Ok(false)` - the caller
    /// then kills. The poll count shows the deadline gates the loop, and
    /// the virtual clock's own arithmetic names the waited schedule.
    #[test]
    fn wait_for_returns_false_at_the_deadline() {
        let mut polls = 0;
        let mut clock = spiral_test_timing::VirtualClock::new();
        let start = clock.now();
        let done = wait_for(
            Duration::from_millis(100),
            &mut || {
                polls += 1;
                Ok(false)
            },
            &mut clock,
        )
        .expect("poll never errors");
        assert!(!done, "the deadline closes the loop");
        // POLL_INTERVAL is 25ms: 4 sleeps cover 100ms.
        assert_eq!(clock.now() - start, 4 * POLL_INTERVAL);
        assert_eq!(polls, 5); // before each sleep, plus once at the deadline
    }

    /// A failing poll is the error path of the loop - and a step of the
    /// clock that never happens: the error short-circuits the schedule.
    #[test]
    fn wait_for_propagates_a_failing_poll() {
        let mut polls = 0;
        let mut clock = spiral_test_timing::VirtualClock::new();
        let start = clock.now();
        let result = wait_for(
            Duration::from_secs(30),
            &mut || {
                polls += 1;
                Err(io::Error::other("kaboom"))
            },
            &mut clock,
        );
        assert!(result.is_err());
        assert_eq!(polls, 1);
        assert_eq!(
            clock.now() - start,
            Duration::ZERO,
            "no sleep before the error"
        );
    }

    #[test]
    fn parse_pr_list_reads_the_gh_shape() {
        let doc = json!([
            {
                "createdAt": "2026-12-10T22:13:35Z",
                "headRefName": "agent/issue-13",
                "headRefOid": "f5d4bf1dc1244820e8b8bcf37ae24ef19349c04e",
                "mergedAt": "2026-12-10T22:15:55Z",
                "number": 23,
                "state": "MERGED"
            },
            {
                "createdAt": "2026-12-10T21:00:00Z",
                "headRefOid": "abc",
                "mergedAt": null,
                "number": 24,
                "state": "OPEN"
            }
        ]);
        let prs = parse_pr_list(&doc).expect("the gh shape parses");
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].number, 23);
        assert_eq!(prs[0].state, "merged");
        assert_eq!(prs[0].merged_at.as_deref(), Some("2026-12-10T22:15:55Z"));
        assert_eq!(prs[1].state, "open");
        assert_eq!(prs[1].merged_at, None);
    }

    /// gh's `run list --json headSha,headBranch,conclusion,completedAt`
    /// (issue #34): a finished run keeps its conclusion, a running one
    /// reads `None`s back.
    #[test]
    fn parse_run_list_reads_finished_and_running_runs() {
        let doc = json!([
            {
                "headSha": "f5d4bf1dc1244820e8b8bcf37ae24ef19349c04e",
                "headBranch": "v0.1.2",
                "conclusion": "success",
                "completedAt": "2026-12-10T22:13:35Z"
            },
            {
                "headSha": "abc",
                "headBranch": "master",
                "conclusion": null,
                "completedAt": null
            }
        ]);
        let runs = parse_run_list(&doc).expect("the gh shape parses");
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].head_branch, "v0.1.2");
        assert_eq!(runs[0].conclusion.as_deref(), Some("success"));
        assert_eq!(
            runs[0].completed_at.as_deref(),
            Some("2026-12-10T22:13:35Z")
        );
        assert_eq!(runs[1].conclusion, None);
        assert_eq!(runs[1].completed_at, None);
    }

    #[test]
    fn mergeability_is_read_where_the_host_gives_it() -> Result<(), GhError> {
        let pr = |extra: Value| {
            let mut one = json!({"number": 1, "headRefOid": "a", "state": "OPEN",
                "createdAt": "2026-12-10T10:00:00Z"});
            for (key, value) in extra.as_object().into_iter().flatten() {
                one[key] = value.clone();
            }
            parse_pr_object(&one)
        };
        let read = pr(json!({"mergeable": "CONFLICTING", "mergeStateStatus": "DIRTY"}))?;
        assert_eq!(
            (read.mergeable, read.merge_state.as_deref()),
            (Some(false), Some("dirty"))
        );
        let read = pr(json!({"mergeable": "UNKNOWN"}))?;
        assert_eq!((read.mergeable, read.merge_state), (None, None));
        Ok(())
    }

    #[test]
    fn a_forks_pull_request_is_never_the_branchs() -> Result<(), GhError> {
        let pr = |number: u64, at: &str, fork: Value| json!({"number": number, "headRefOid": "a", "state": "OPEN", "createdAt": at, "isCrossRepository": fork});
        let fork = pr(9, "2026-12-12T00:00:00Z", json!(true));
        let unsaid = pr(8, "2026-12-11T00:00:00Z", Value::Null);
        let ours = pr(7, "2026-12-10T00:00:00Z", json!(false));
        let found = newest_own_pr(&json!([fork, unsaid, ours]))?;
        assert_eq!(found.map(|pr| pr.number), Some(7));
        assert_eq!(newest_own_pr(&json!([fork, unsaid]))?, None);
        assert!(newest_own_pr(&json!({"oops": 1})).is_err());
        Ok(())
    }

    #[test]
    fn parse_pr_list_no_prs_is_an_empty_list() {
        assert_eq!(
            parse_pr_list(&json!([])).expect("[]"),
            Vec::<PullRequest>::new()
        );
    }

    #[test]
    fn parse_pr_list_rejects_a_wrong_shape() {
        assert!(parse_pr_list(&json!({"oops": 1})).is_err());
        let missing_head =
            json!([{"createdAt": "2026-12-10T21:00:00Z", "number": 1, "state": "OPEN"}]);
        assert!(parse_pr_list(&missing_head).is_err());
    }

    #[test]
    fn parse_checks_reads_check_runs_and_status_contexts() {
        let doc = json!({
            "statusCheckRollup": [
                {
                    "__typename": "CheckRun",
                    "completedAt": "2026-12-10T22:31:40Z",
                    "conclusion": "SUCCESS",
                    "name": "checks (full)",
                    "status": "COMPLETED"
                },
                {
                    "__typename": "CheckRun",
                    "completedAt": null,
                    "conclusion": null,
                    "name": "checks (fast)",
                    "status": "IN_PROGRESS"
                },
                {
                    "__typename": "StatusContext",
                    "context": "guard",
                    "state": "SUCCESS"
                },
                {
                    "__typename": "StatusContext",
                    "context": "pending-thing",
                    "state": "EXPECTED"
                }
            ]
        });
        let checks = parse_checks(&doc).expect("the rollup parses");
        assert_eq!(checks.len(), 4);
        assert_eq!(checks[0].status, "completed");
        assert_eq!(checks[0].conclusion.as_deref(), Some("success"));
        assert_eq!(checks[1].status, "in_progress");
        assert_eq!(checks[1].conclusion, None);
        assert_eq!(checks[2].name, "guard");
        assert_eq!(checks[2].status, "completed");
        assert_eq!(checks[2].conclusion.as_deref(), Some("success"));
        assert_eq!(checks[3].status, "expected"); // not completed
        assert_eq!(checks[3].conclusion, None);
    }

    #[test]
    fn parse_checks_drops_a_superseded_run() -> Result<(), GhError> {
        let run = |conclusion: &str, at: &str| {
            json!({"name": "test", "workflowName": "ci", "status": "COMPLETED",
                "conclusion": conclusion, "startedAt": at, "completedAt": at})
        };
        let doc = json!({"statusCheckRollup": [
            run("CANCELLED", "2026-12-01T10:00:00Z"),
            run("SUCCESS", "2026-12-01T11:00:00Z"),
        ]});
        let checks = parse_checks(&doc)?;
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].conclusion.as_deref(), Some("success"));
        Ok(())
    }

    #[test]
    fn parse_checks_keeps_a_failing_commit_status() -> Result<(), GhError> {
        let doc = json!({"statusCheckRollup": [{"context": "guard", "state": "FAILURE"}]});
        let checks = parse_checks(&doc)?;
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].conclusion.as_deref(), Some("failure"));
        Ok(())
    }

    #[test]
    fn parse_checks_names_the_missing_rollup() {
        assert!(parse_checks(&json!({})).is_err());
    }

    #[test]
    fn parse_issue_reads_author_login_and_body() {
        let doc = json!({
            "number": 21,
            "author": {"login": "masoudghanbarii", "name": "Masoud"},
            "body": "the body",
            "closedAt": null,
            "state": "OPEN",
            "title": "[ADR-0001 F6] title",
            "createdAt": "2026-11-30T09:00:00Z",
            "updatedAt": "2026-11-30T09:00:00Z"
        });
        let issue = parse_issue(&doc).expect("parses");
        assert_eq!(issue.state, "open");
        assert_eq!(issue.author, "masoudghanbarii");
        assert_eq!(issue.body.as_deref(), Some("the body"));
        assert_eq!(issue.closed_at, None);

        let closed = json!({
            "number": 22,
            "author": {"login": "someone"},
            "body": null,
            "closedAt": "2026-12-10T22:40:00Z",
            "state": "CLOSED",
            "title": "done",
            "createdAt": "2026-12-01T09:00:00Z",
            "updatedAt": "2026-12-10T22:40:00Z"
        });
        let issue = parse_issue(&closed).expect("parses");
        assert_eq!(issue.state, "closed");
        assert_eq!(issue.closed_at.as_deref(), Some("2026-12-10T22:40:00Z"));
        assert_eq!(issue.body, None);
    }

    #[test]
    fn parse_release_list_skips_drafts_and_view_gives_the_target() {
        let doc = json!([
            {"isDraft": false, "publishedAt": "2026-12-10T21:57:29Z", "tagName": "v0.1.1"},
            {"isDraft": true, "publishedAt": null, "tagName": "v0.2.0-rc1"},
            {"isDraft": false, "publishedAt": "2026-12-09T22:23:26Z", "tagName": "v0.1.0"}
        ]);
        let released = parse_release_list(&doc).expect("parses");
        assert_eq!(
            released,
            vec![
                ("v0.1.1".to_string(), "2026-12-10T21:57:29Z".to_string()),
                ("v0.1.0".to_string(), "2026-12-09T22:23:26Z".to_string()),
            ]
        );

        let detail = json!({"targetCommitish": "257f549dd5ab74295f6fc9fd5961b9df44dab061"});
        assert_eq!(
            parse_release_target(&detail).expect("parses").as_deref(),
            Some("257f549dd5ab74295f6fc9fd5961b9df44dab061")
        );
    }

    #[test]
    fn fake_github_answers_defaults_and_counts_calls() {
        let gh = FakeGitHub::new();
        assert_eq!(
            gh.pr_for_branch("octo/sp", "agent/issue-1").expect("no pr"),
            None
        );
        assert!(gh.checks("octo/sp", 1).expect("no checks").is_empty());
        assert_eq!(gh.issue("octo/sp", 1).expect("default issue").state, "open");
        assert!(gh.releases("octo/sp", 20).expect("no releases").is_empty());
        assert_eq!(gh.calls(), 4);
    }

    #[test]
    fn fake_github_returns_the_newest_pr_of_a_branch() {
        let gh = FakeGitHub::new()
            .with_pr(
                "octo/sp",
                "agent/issue-1",
                PullRequest::open(5, "a", "2026-12-10T10:00:00Z"),
            )
            .with_pr(
                "octo/sp",
                "agent/issue-1",
                PullRequest::merged(7, "b", "2026-12-10T11:00:00Z", "2026-12-10T11:30:00Z"),
            )
            .with_pr(
                "octo/other",
                "agent/issue-1",
                PullRequest::open(9, "c", "2026-12-10T09:00:00Z"),
            );
        let pr = gh
            .pr_for_branch("octo/sp", "agent/issue-1")
            .expect("reads")
            .expect("a PR exists");
        assert_eq!(pr.number, 7);
        assert_eq!(pr.state, "merged");
        assert!(gh
            .pr_for_branch("octo/sp", "agent/issue-2")
            .expect("reads")
            .is_none());
    }

    #[test]
    fn fake_github_fails_only_the_configured_repo() {
        let gh = FakeGitHub::new().with_failing_repo("octo/bad").with_pr(
            "octo/good",
            "agent/issue-1",
            PullRequest::open(3, "a", "2026-12-10T10:00:00Z"),
        );
        assert!(gh.pr_for_branch("octo/bad", "agent/issue-1").is_err());
        assert!(gh.issue("octo/bad", 4).is_err());
        assert!(gh.checks("octo/good", 3).is_ok());
        assert!(gh.pr_for_branch("octo/good", "agent/issue-1").is_ok());
    }

    /// The permissions classifier (issue #237): GitHub's 403 (the
    /// refused write), 404 (the protected resource), and gh's own
    /// "not accessible" wording; any other failure is not.
    #[test]
    fn the_permissions_classifier_reads_the_refusal_wording() {
        for stderr in [
            "gh: HTTP 403: Resource not accessible by integration",
            "gh: HTTP 404: Not Found",
            "gh: Branch not protected: forbidden",
            "HTTP 403: Resource not accessible by personal access token",
        ] {
            assert!(
                GhError::Failed {
                    stderr: stderr.into()
                }
                .is_permissions_error(),
                "reads as refused: {stderr}"
            );
        }
        for stderr in [
            "gh: HTTP 502: Bad Gateway",
            "gh: HTTP 500: Internal Server Error",
            "gh: no pull requests found for branch",
            "",
        ] {
            assert!(
                !GhError::Failed {
                    stderr: stderr.into()
                }
                .is_permissions_error(),
                "not a refusal: {stderr}"
            );
        }
        assert!(
            !GhError::TimedOut { seconds: 30 }.is_permissions_error(),
            "a timeout is a retry, never a refusal"
        );
    }

    // Issue #192: the gh edge's HTML-page failures condense to one
    // structured line and never read as the API's permissions refusal.
    #[test]
    fn an_html_page_on_the_gh_edge_condenses_and_never_parks() {
        let gateway = GhError::Failed {
            stderr: "gh: * request failed: HTTP 502: <html><head><title>Bad Gateway</title>\
                     </head><body>the page nginx wrote</body></html>"
                .into(),
        };
        let deny = GhError::Failed {
            stderr: "gh: * request failed: HTTP 403: <html><head><title>Access Denied</title>\
                     </head><body>firewall block</body></html>"
                .into(),
        };
        // The words: one line, the status, no markup.
        assert!(gateway.to_string().contains("Bad Gateway"), "{}", gateway);
        assert!(!gateway.to_string().contains('<'), "{}", gateway);
        assert!(!deny.to_string().contains("firewall block"), "{}", deny);
        // The class: the edge's page is not the API's refusal.
        assert!(!gateway.is_permissions_error(), "{}", gateway);
        assert!(!deny.is_permissions_error(), "{}", deny);
        // The API's own refusal keeps its class.
        assert!(GhError::Failed {
            stderr: "gh: HTTP 403: Resource not accessible".into()
        }
        .is_permissions_error());
    }

    /// The fake's queued `set_status` failures (issue #237): every call
    /// until the queue is exhausted fails with the next error and
    /// records no status; then the status lands.
    #[test]
    fn the_fakes_set_status_failures_consume_and_then_release() {
        let gh = FakeGitHub::new().with_set_status_failures(
            "octo/sp",
            vec![
                GhError::Failed {
                    stderr: "gh: HTTP 403: Resource not accessible".into(),
                },
                GhError::Failed {
                    stderr: "gh: HTTP 404: Not Found".into(),
                },
            ],
        );
        let first = gh.set_status("octo/sp", "a", "spiral/verify", "pending", "d");
        assert!(first.is_err(), "the first refused call fails");
        assert!(gh.statuses().is_empty(), "a refused write leaves no status");
        assert!(gh
            .set_status("octo/sp", "a", "spiral/verify", "pending", "d")
            .is_err());
        assert!(gh
            .set_status("octo/sp", "a", "spiral/verify", "success", "done")
            .is_ok());
        let recorded = gh.statuses();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].state, "success");
        // The queue rides on `repo`: another repo fails from the start.
        let untouched = FakeGitHub::new();
        assert!(untouched
            .set_status("octo/other", "b", "spiral/verify", "pending", "d")
            .is_ok());
    }

    /// The fake's required-checks read (issue #237): the configured
    /// branch answers its contexts, an unconfigured (or unprotected)
    /// branch is GitHub's 404, and a failing repo fails the read.
    #[test]
    fn the_fakes_required_checks_answer_configured_and_404() {
        let gh = FakeGitHub::new()
            .with_required_checks(
                "octo/sp",
                "master",
                vec!["spiral/verify".into(), "ci/full".into()],
            )
            .with_failing_repo("octo/bad");
        assert_eq!(
            gh.required_status_checks("octo/sp", "master")
                .expect("the configured answer"),
            vec!["spiral/verify".to_string(), "ci/full".to_string()]
        );
        let unprotected = gh.required_status_checks("octo/sp", "dev");
        assert!(unprotected.is_err(), "no protection: the 404 case");
        assert!(gh.required_status_checks("octo/bad", "master").is_err());
    }

    /// gh's `pr view --json files`, and the broken entries filtered out.
    #[test]
    fn parse_pr_files_reads_the_gh_shape_and_skips_broken_entries() {
        let doc = json!({
            "files": [
                {"path": "rust/crates/spiral-core/src/release.rs", "additions": 100},
                {"nope": 1},
                {"path": "factory/factory.toml", "additions": 3}
            ]
        });
        let files = parse_pr_files(&doc).expect("the gh shape parses");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0], "rust/crates/spiral-core/src/release.rs");
        assert_eq!(files[1], "factory/factory.toml");
        assert!(parse_pr_files(&json!({})).is_err());
    }

    /// The issue #33 reads: a configured branch CI, the `unknown` default,
    /// the changed files, the recorded releases - and a failing repo
    /// fails the reads and records nothing.
    #[test]
    fn fake_github_answers_branch_ci_files_and_records_releases() {
        let gh = FakeGitHub::new()
            .with_branch_ci("octo/sp", "master", "success", "abc123")
            .with_files("octo/sp", 3, vec!["src/a.rs".into(), "docs/b.md".into()])
            .with_failing_repo("octo/bad");
        assert_eq!(
            gh.default_branch_ci("octo/sp", "master").expect("ci"),
            ("success".to_string(), "abc123".to_string())
        );
        assert_eq!(
            gh.default_branch_ci("octo/sp", "dev")
                .expect("the unknown default"),
            ("unknown".to_string(), String::new())
        );
        assert_eq!(
            gh.pr_files("octo/sp", 3).expect("files"),
            vec!["src/a.rs".to_string(), "docs/b.md".to_string()]
        );
        assert!(gh.pr_files("octo/sp", 9).expect("no files").is_empty());
        gh.create_release("octo/sp", "v0.1.1", "abc123", "- octo/sp#3")
            .expect("publish");
        let calls = gh.releases_created();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tag, "v0.1.1");
        assert_eq!(calls[0].target_sha, "abc123");
        assert_eq!(calls[0].notes, "- octo/sp#3");
        assert!(gh.default_branch_ci("octo/bad", "master").is_err());
        assert!(gh.pr_files("octo/bad", 3).is_err());
        assert!(gh.create_release("octo/bad", "v1", "s", "n").is_err());
        assert_eq!(
            gh.releases_created().len(),
            1,
            "the failing repo recorded nothing"
        );
    }
}

#[cfg(test)]
mod open_pr_tests {
    use super::*;

    /// The open-PR read (issue #196): the FakeGitHub serves the list
    /// the builder staged, in order, and an unknown repo answers empty
    /// the import treats both spellings the same way.
    #[test]
    fn the_fake_serves_the_open_pull_requests_of_a_target() {
        let gh = FakeGitHub::new().with_open_prs(
            "octo/sp",
            vec![
                OpenPr {
                    number: 12,
                    title: "fast path".into(),
                    head_sha: "abc".into(),
                    branch: "feat/fast".into(),
                    author: "octocat".into(),
                },
                OpenPr {
                    number: 13,
                    title: "fix".into(),
                    head_sha: "def".into(),
                    branch: "fix/one".into(),
                    author: "hubot".into(),
                },
            ],
        );
        let open = gh.open_pull_requests("octo/sp", 10).expect("open prs");
        assert_eq!(open.len(), 2);
        assert_eq!(open[0].number, 12);
        assert_eq!(open[0].branch, "feat/fast");
        assert_eq!(open[0].author, "octocat");
        assert_eq!(open[1].head_sha, "def");
        assert!(gh
            .open_pull_requests("octo/other", 10)
            .expect("unknown repo")
            .is_empty());
        // A lower limit caps the list, never truncates to a surprise.
        assert_eq!(gh.open_pull_requests("octo/sp", 1).expect("limit").len(), 1);
    }
}
