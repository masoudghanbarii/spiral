//! Pull requests, checks, merges and releases at the home of the code. The
//! same words for GitHub and GitLab; each asks its own API.

use serde_json::{json, Value};
use spiral_core::ci_poll::{ending, Ending};
use spiral_core::factory_line::work::Checks;
use spiral_core::factory_line::work::{judged, title};

use super::hands::Desk;
use super::tree::{git_far, Tree};
use super::Trouble;
use crate::connect::part;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Home {
    GitHub,
    GitLab,
}

/// The project's code home, for one step.
pub struct Code<'a> {
    desk: &'a Desk<'a>,
    home: Home,
    /// The project's path in the API.
    at: String,
}

/// A pull request, or a merge request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pull {
    pub number: u64,
    pub url: String,
    pub draft: bool,
    pub merged: bool,
    pub open: bool,
    /// The commit it stands at.
    pub head: String,
    /// The commit the merge made.
    pub made: String,
    node: String,
    title: String,
}

/// What a request may do, by the scope that allows it.
#[derive(Debug, Clone, Copy)]
pub enum For {
    Pull,
    Code,
    Checks,
    Issues,
    Release,
}

const DRAFT: &str = "Draft: ";

/// The connector and scope a rerun needs.
pub(super) const RERUN: (&str, &str) = ("github-actions", "github-actions");

/// One check of a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub name: String,
    pub ending: Ending,
    /// A check run's id: a new attempt has a new one.
    pub id: Option<u64>,
    /// The Actions workflow run it is a job of; what has none cannot be
    /// started again from here.
    pub workflow: Option<u64>,
}

impl Checked {
    fn new(name: String, word: &str) -> Checked {
        Checked {
            name,
            ending: ending(word),
            id: None,
            workflow: None,
        }
    }
}

/// `.../actions/runs/<run>/job/<job>`, for a check of GitHub Actions only.
fn workflow_of(check: &Value) -> Option<u64> {
    if check["app"]["slug"].as_str() != Some("github-actions") {
        return None;
    }
    let url = check["details_url"].as_str()?;
    let after = url.split_once("/actions/runs/")?.1;
    after.split('/').next()?.parse().ok()
}

/// How the checks of a commit stand, taken together.
pub fn stand(checks: &[Checked]) -> Checks {
    let each = checks.iter().map(|one| {
        let passed = match one.ending {
            Ending::Passed | Ending::Neutral => Some(true),
            Ending::Failed => Some(false),
            Ending::Running => None,
        };
        (one.name.clone(), passed)
    });
    judged(&each.collect::<Vec<_>>())
}

impl<'a> Code<'a> {
    /// `None` where the step has no code home. A step that names another home
    /// than the project's cannot do its work here.
    pub fn of(desk: &'a Desk<'a>) -> Result<Code<'a>, Trouble> {
        let about = desk.work.about;
        let named = desk.work.step.text("integration").unwrap_or(&about.code);
        let home = match about.code.as_str() {
            "github" => Home::GitHub,
            "gitlab" => Home::GitLab,
            _ => {
                return Err(Trouble::for_good(
                    "The project has no code home: its remote (the one `spiral.remote` names, `origin`, or the only one) is at neither GitHub nor a connected GitLab.",
                ))
            }
        };
        if named != about.code {
            let why = format!(
                "The step works at `{named}`, but the project's code is at `{}`.",
                about.code
            );
            return Err(Trouble::for_good(why));
        }
        let at = match home {
            Home::GitHub => format!("/repos/{}", about.repo),
            Home::GitLab => format!("/projects/{}", part(&about.repo)),
        };
        Ok(Code { desk, home, at })
    }

    pub(super) fn hub(&self) -> bool {
        self.home == Home::GitHub
    }

    /// The connector and the scope for a kind of request.
    pub fn scope(&self, used: For) -> (&'static str, &'static str) {
        match (self.home, used) {
            (Home::GitHub, For::Pull) => ("github", "github-pr"),
            (Home::GitHub, For::Code) => ("github", "github-code"),
            (Home::GitHub, For::Checks) => ("github", "github-checks"),
            (Home::GitHub, For::Issues) => ("github", "github-issues"),
            (Home::GitHub, For::Release) => ("github-actions", "github-release"),
            (Home::GitLab, For::Pull) => ("gitlab", "gitlab-mr"),
            (Home::GitLab, For::Code) => ("gitlab", "gitlab-code"),
            (Home::GitLab, For::Checks) => ("gitlab", "gitlab-pipelines"),
            (Home::GitLab, For::Issues) => ("gitlab", "gitlab-issues"),
            (Home::GitLab, For::Release) => ("gitlab-ci", "gitlab-release"),
        }
    }

    fn get(&self, used: For, what: &str, path: &str) -> Result<Option<Value>, Trouble> {
        let path = format!("{}{path}", self.at);
        self.desk.read(self.scope(used), what, &path)
    }

    fn found(&self, used: For, what: &str, path: &str) -> Result<Value, Trouble> {
        self.get(used, what, path)?
            .ok_or_else(|| Trouble::for_good(format!("Not found: {what}. May the key see it?")))
    }

    fn send(
        &self,
        used: For,
        what: &str,
        method: &'static str,
        path: &str,
        body: Value,
    ) -> Result<Value, Trouble> {
        let path = format!("{}{path}", self.at);
        self.desk
            .send(self.scope(used), what, method, &path, body)
            .map_err(|(_, trouble)| trouble)
    }

    /// The newest pull request of a branch.
    pub fn pull(&self, used: For, branch: &str) -> Result<Option<Pull>, Trouble> {
        let owner = self.desk.work.about.repo.split('/').next().unwrap_or("");
        let path = match self.home {
            Home::GitHub => format!(
                "/pulls?state=all&per_page=10&head={}:{}",
                part(owner),
                part(branch)
            ),
            Home::GitLab => format!(
                "/merge_requests?state=all&per_page=10&source_branch={}",
                part(branch)
            ),
        };
        let all = self.found(used, "read the pull request", &path)?;
        let all = all
            .as_array()
            .into_iter()
            .flatten()
            .map(|one| self.read(one));
        let mut all: Vec<Pull> = all.collect();
        // One that was closed without a merge is history.
        all.retain(|one| one.open || one.merged);
        Ok(all.into_iter().max_by_key(|one| one.number))
    }

    /// The branch a pull request conflicts with, when it does. `None` where
    /// it can be merged, or the host has not worked that out yet.
    pub fn conflict(&self, pull: &Pull) -> Result<Option<String>, Trouble> {
        let (path, told, when, base) = match self.home {
            Home::GitHub => ("pulls", "mergeable", false, "/base/ref"),
            Home::GitLab => ("merge_requests", "has_conflicts", true, "/target_branch"),
        };
        let path = format!("/{path}/{}", pull.number);
        let found = self.get(For::Pull, "read the pull request", &path)?;
        Ok(found
            .filter(|one| one[told].as_bool() == Some(when))
            .map(|one| {
                let base = one.pointer(base).and_then(Value::as_str);
                base.unwrap_or("the base branch").to_string()
            }))
    }

    fn read(&self, one: &Value) -> Pull {
        let text = |key: &str| one[key].as_str().unwrap_or("").to_string();
        match self.home {
            Home::GitHub => Pull {
                number: one["number"].as_u64().unwrap_or(0),
                url: text("html_url"),
                draft: one["draft"].as_bool().unwrap_or(false),
                merged: one["merged_at"].is_string(),
                open: text("state") == "open",
                head: one["head"]["sha"].as_str().unwrap_or("").into(),
                made: text("merge_commit_sha"),
                node: text("node_id"),
                title: text("title"),
            },
            Home::GitLab => Pull {
                number: one["iid"].as_u64().unwrap_or(0),
                url: text("web_url"),
                draft: one["draft"].as_bool().unwrap_or(false),
                merged: text("state") == "merged",
                open: matches!(text("state").as_str(), "opened" | "locked"),
                head: text("sha"),
                // A merge that only moves the branch makes no commit.
                made: ["squash_commit_sha", "merge_commit_sha", "sha"]
                    .map(text)
                    .into_iter()
                    .find(|made| !made.is_empty())
                    .unwrap_or_default(),
                node: String::new(),
                title: text("title"),
            },
        }
    }

    /// Push `commit` to the tree's branch. The key goes with this one call only, by the
    /// environment, and no hook of the project's sees it.
    pub fn push(&self, tree: &Tree, commit: &str) -> Result<(), Trouble> {
        let (connector, scope) = self.scope(For::Code);
        let (url, config) = self.keyed(connector, scope)?;
        // The commit goes by name, so a checkout that moves after this look
        // sends nothing else (issue #6256).
        tree.stands_at(commit).map_err(Trouble::for_good)?;
        let to = format!("{commit}:refs/heads/{}", tree.branch);
        // Only this run writes the branch, and it never rewrites it.
        let args = ["push", "-q", "--no-verify", &url, &to];
        let stop = self.desk.work.stop;
        let pushed = git_far(&tree.dir, &args, &config, stop).map(drop);
        tree.landed(pushed, commit, &url, &config, stop)
            .map_err(Trouble::failed)?;
        tree.sent(commit).map_err(Trouble::failed)?;
        (self.desk.work.note)(connector, scope, &format!("push {}", tree.branch));
        Ok(())
    }

    /// The newest commit of a branch, brought here.
    pub fn fetch(&self, tree: &Tree) -> Result<String, Trouble> {
        let (connector, scope) = self.scope(For::Code);
        let (url, config) = self.keyed(connector, scope)?;
        let from = format!("refs/heads/{}", tree.onto);
        git_far(
            &tree.dir,
            &["fetch", "-q", "--no-tags", &url, &from],
            &config,
            self.desk.work.stop,
        )
        .map_err(Trouble::failed)?;
        super::tree::git(&tree.dir, &["rev-parse", "FETCH_HEAD"]).map_err(Trouble::failed)
    }

    fn keyed(
        &self,
        connector: &str,
        scope: &str,
    ) -> Result<(String, Vec<(String, String)>), Trouble> {
        self.desk.may(connector, scope)?;
        let (key, host) = self.desk.key(connector)?;
        let (host, user) = match self.home {
            Home::GitHub => ("github.com".to_string(), "x-access-token"),
            Home::GitLab => (host.unwrap_or_else(|| "gitlab.com".into()), "oauth2"),
        };
        let shown = crate::connect::basic(&format!("{user}:{key}"));
        let set = |key: &str, value: String| (key.to_string(), value);
        let config = vec![
            set(
                &format!("http.https://{host}/.extraheader"),
                format!("Authorization: Basic {shown}"),
            ),
            set("http.followRedirects", "false".into()),
            // The person's own helpers would answer with another key.
            set("credential.helper", String::new()),
        ];
        let url = format!("https://{host}/{}.git", self.desk.work.about.repo);
        Ok((url, config))
    }

    /// Open the branch's pull request as a draft, or find it opened.
    pub fn open(&self, tree: &Tree, name: &str, body: &str) -> Result<Pull, Trouble> {
        if let Some(pull) = self.pull(For::Pull, &tree.branch)? {
            return Ok(pull);
        }
        let name = title(name);
        let what = "open a draft pull request";
        let made = match self.home {
            Home::GitHub => {
                let mut ask = json!({
                    "title": name, "head": tree.branch, "base": tree.onto,
                    "body": body, "draft": true,
                });
                match self.send(For::Pull, what, "POST", "/pulls", ask.clone()) {
                    // Some plans have no drafts in private repositories.
                    Err(Trouble::Failed { why, .. }) if why.contains("Draft pull requests") => {
                        ask["draft"] = json!(false);
                        self.send(For::Pull, "open a pull request", "POST", "/pulls", ask)
                    }
                    other => other,
                }
            }
            Home::GitLab => self.send(
                For::Pull,
                what,
                "POST",
                "/merge_requests",
                json!({
                    "title": format!("{DRAFT}{name}"), "source_branch": tree.branch,
                    "target_branch": tree.onto, "description": body,
                }),
            ),
        }?;
        Ok(self.read(&made))
    }

    pub fn mark_ready(&self, pull: &Pull) -> Result<(), Trouble> {
        if !pull.draft {
            return Ok(());
        }
        let what = format!("mark #{} ready", pull.number);
        if !self.hub() {
            let path = format!("/merge_requests/{}", pull.number);
            let name = pull.title.trim_start_matches(DRAFT);
            let ask = json!({ "title": name });
            return self.send(For::Pull, &what, "PUT", &path, ask).map(|_| ());
        }
        let query = "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { pullRequest { isDraft } } }";
        let ask = json!({ "query": query, "variables": { "id": pull.node } });
        let answer = self
            .desk
            .send(self.scope(For::Pull), &what, "POST", "/graphql", ask)
            .map_err(|(_, trouble)| trouble)?;
        match answer["errors"][0]["message"].as_str() {
            Some(why) => Err(Trouble::for_good(format!("GitHub: {why}"))),
            None => Ok(()),
        }
    }

    /// The checks of a commit.
    pub fn checks(&self, commit: &str) -> Result<Vec<Checked>, Trouble> {
        let what = "read the checks";
        let mut all: Vec<Checked> = Vec::new();
        if !self.hub() {
            let path = format!("/pipelines?sha={}&per_page=1", part(commit));
            let found = self.found(For::Checks, what, &path)?;
            let one = &found[0];
            let Some(status) = one["status"].as_str() else {
                return Ok(all);
            };
            all.push(Checked::new(format!("pipeline {}", one["id"]), status));
            return Ok(all);
        }
        for page in 1..=10 {
            let path = format!("/commits/{commit}/check-runs?per_page=100&page={page}");
            let found = self.found(For::Checks, what, &path)?;
            let runs = found["check_runs"].as_array().cloned().unwrap_or_default();
            all.extend(runs.iter().map(|one| {
                let name = one["name"].as_str().unwrap_or("a check");
                let word = match one["status"].as_str() {
                    // Ended with no word of how is no pass.
                    Some("completed") => one["conclusion"].as_str().unwrap_or("unknown"),
                    _ => "pending",
                };
                Checked {
                    id: one["id"].as_u64(),
                    workflow: workflow_of(one),
                    ..Checked::new(name.to_string(), word)
                }
            }));
            if runs.len() < 100 {
                break;
            }
        }
        // The older kind of check stands apart.
        let path = format!("/commits/{commit}/status?per_page=100");
        let found = self.found(For::Checks, what, &path)?;
        for one in found["statuses"].as_array().into_iter().flatten() {
            let name = one["context"].as_str().unwrap_or("a check").to_string();
            all.push(Checked::new(
                name,
                one["state"].as_str().unwrap_or("pending"),
            ));
        }
        Ok(all)
    }

    /// Whether this project may start workflows again.
    pub fn may_rerun(&self) -> bool {
        self.hub() && self.desk.may(RERUN.0, RERUN.1).is_ok()
    }

    /// Ask for the failed jobs of one workflow run again.
    pub fn rerun(&self, workflow: u64) -> Result<(), Trouble> {
        let path = format!("{}/actions/runs/{workflow}/rerun-failed-jobs", self.at);
        let what = format!("rerun the failed jobs of workflow run {workflow}");
        let sent = self.desk.send(RERUN, &what, "POST", &path, json!({}));
        sent.map(drop).map_err(|(_, trouble)| trouble)
    }

    /// What people said to the pull request as it stands: `Some(true)` when
    /// one approved and nobody asks for changes.
    pub fn reviews(&self, pull: &Pull) -> Result<Option<bool>, Trouble> {
        let what = "read the reviews";
        if !self.hub() {
            let path = format!("/merge_requests/{}/approvals", pull.number);
            let found = self.found(For::Pull, what, &path)?;
            let by = found["approved_by"].as_array();
            return Ok(by.is_some_and(|by| !by.is_empty()).then_some(true));
        }
        let path = format!("/pulls/{}/reviews?per_page=100", pull.number);
        let found = self.found(For::Pull, what, &path)?;
        let mut last = std::collections::BTreeMap::new();
        for one in found.as_array().into_iter().flatten() {
            let who = one["user"]["login"].as_str().unwrap_or("").to_string();
            let here = one["commit_id"].as_str() == Some(&pull.head);
            match one["state"].as_str() {
                Some("APPROVED") if here => last.insert(who, true),
                Some("CHANGES_REQUESTED") => last.insert(who, false),
                Some("APPROVED" | "DISMISSED") => last.remove(&who),
                _ => None,
            };
        }
        Ok(match last.values().any(|yes| !yes) {
            true => Some(false),
            false => (!last.is_empty()).then_some(true),
        })
    }

    /// Merge the pull request as it stood at `commit`, and only so.
    pub fn merge(&self, pull: &Pull, commit: &str) -> Result<String, Trouble> {
        let what = format!("merge #{} at {commit}", pull.number);
        let mut ways = ["squash", "merge", "rebase"].iter();
        let mut way = ways.next();
        let mut left = 6;
        loop {
            let sent = match self.home {
                Home::GitHub => {
                    let path = format!("/pulls/{}/merge", pull.number);
                    let ask = json!({ "sha": commit, "merge_method": way });
                    self.send(For::Code, &what, "PUT", &path, ask)
                }
                Home::GitLab => {
                    let path = format!("/merge_requests/{}/merge", pull.number);
                    let ask = json!({ "sha": commit, "squash": true });
                    self.send(For::Code, &what, "PUT", &path, ask)
                }
            };
            let why = match sent {
                Ok(made) if self.hub() => return Ok(made["sha"].as_str().unwrap_or("").into()),
                Ok(made) => return Ok(self.read(&made).made),
                Err(Trouble::Failed { why, .. }) => why,
                Err(other) => return Err(other),
            };
            if why.contains("not allowed on this repository") {
                way = ways.next();
                if way.is_some() {
                    continue;
                }
            }
            // GitHub works out for a moment whether it can merge.
            let soon = ["was modified", "not mergeable", "in progress", "try again"];
            left -= 1;
            if left == 0 || !soon.iter().any(|one| why.to_lowercase().contains(one)) {
                return Err(Trouble::for_good(why));
            }
            self.desk.pause(10)?;
        }
    }

    /// The tag of the newest release.
    pub fn latest(&self) -> Result<Option<String>, Trouble> {
        let path = match self.home {
            Home::GitHub => "/releases/latest",
            Home::GitLab => "/releases?per_page=1",
        };
        let found = self.get(For::Release, "read the newest release", path)?;
        let found = found.unwrap_or_default();
        let one = if self.hub() { &found } else { &found[0] };
        Ok(one["tag_name"].as_str().map(str::to_string))
    }

    /// The commit a tag stands at, when there is one.
    pub fn tagged(&self, tag: &str) -> Result<Option<String>, Trouble> {
        let what = "read the tag";
        if !self.hub() {
            let path = format!("/repository/tags/{}", part(tag));
            let found = self.get(For::Release, what, &path)?;
            return Ok(found.map(|one| one["commit"]["id"].as_str().unwrap_or("").into()));
        }
        let path = format!("/git/ref/tags/{}", part(tag));
        let Some(found) = self.get(For::Release, what, &path)? else {
            return Ok(None);
        };
        let sha = |one: &Value| Some(one.as_str().unwrap_or("").to_string());
        if found["object"]["type"] == "commit" {
            return Ok(sha(&found["object"]["sha"]));
        }
        // A tag with words of its own points on to the commit.
        let path = format!("/commits/tags/{}", part(tag));
        Ok(sha(&self.found(For::Release, what, &path)?["sha"]))
    }

    /// The page of a release, when there is one with this tag.
    pub fn released(&self, tag: &str) -> Result<Option<String>, Trouble> {
        let path = match self.home {
            Home::GitHub => format!("/releases/tags/{}", part(tag)),
            Home::GitLab => format!("/releases/{}", part(tag)),
        };
        let found = self.get(For::Release, "read the release", &path)?;
        Ok(found.map(|one| self.page(&one)))
    }

    fn page(&self, one: &Value) -> String {
        let page = match self.home {
            Home::GitHub => &one["html_url"],
            Home::GitLab => &one["_links"]["self"],
        };
        page.as_str().unwrap_or("").to_string()
    }

    pub fn release(&self, tag: &str, commit: &str, notes: &str) -> Result<String, Trouble> {
        let what = format!("release {tag}");
        let ask = match self.home {
            Home::GitHub => json!({
                "tag_name": tag, "target_commitish": commit, "name": tag,
                "body": notes, "generate_release_notes": notes.is_empty(),
            }),
            Home::GitLab => json!({
                "tag_name": tag, "ref": commit, "name": tag, "description": notes,
            }),
        };
        let made = self.send(For::Release, &what, "POST", "/releases", ask)?;
        Ok(self.page(&made))
    }

    /// A comment on the pull request, else on the issue.
    pub fn comment(&self, pull: Option<u64>, issue: u64, text: &str) -> Result<(), Trouble> {
        let number = pull.unwrap_or(issue);
        let (path, key) = match (self.home, pull) {
            (Home::GitHub, _) => (format!("/issues/{number}/comments"), "body"),
            (Home::GitLab, Some(_)) => (format!("/merge_requests/{number}/notes"), "body"),
            (Home::GitLab, None) => (format!("/issues/{number}/notes"), "body"),
        };
        let what = format!("comment on #{number}");
        self.send(For::Pull, &what, "POST", &path, json!({ key: text }))
            .map(|_| ())
    }

    pub fn label(&self, issue: u64, label: &str) -> Result<(), Trouble> {
        let what = format!("label #{issue}");
        let sent = match self.home {
            Home::GitHub => {
                let path = format!("/issues/{issue}/labels");
                self.send(
                    For::Issues,
                    &what,
                    "POST",
                    &path,
                    json!({ "labels": [label] }),
                )
            }
            Home::GitLab => {
                let path = format!("/issues/{issue}");
                self.send(
                    For::Issues,
                    &what,
                    "PUT",
                    &path,
                    json!({ "add_labels": label }),
                )
            }
        };
        sent.map(|_| ())
    }

    pub fn close(&self, issue: u64) -> Result<(), Trouble> {
        let what = format!("close #{issue}");
        let path = format!("/issues/{issue}");
        let sent = match self.home {
            Home::GitHub => {
                let ask = json!({ "state": "closed" });
                self.send(For::Issues, &what, "PATCH", &path, ask)
            }
            Home::GitLab => {
                let ask = json!({ "state_event": "close" });
                self.send(For::Issues, &what, "PUT", &path, ask)
            }
        };
        sent.map(|_| ())
    }
}
