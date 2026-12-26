//! spiral_exec::deliveries - the fact collection of the delivery-quality
//! sweep (spiral #91): closed issues of a watched repo, the pull request
//! merge resolved for each, and the release/target-commit pairs. The
//! policy applies in spiral-core (`classify`); this crate only collects
//! the facts through `gh`, and sweeps without a process or network in
//! tests via [`FakeDeliverySource`].

use serde_json::Value;
use spiral_core::delivery::DeliveryFact;
use std::process::Command;

/// One closed issue resolved into its delivery fact + the repo's
/// releases (tag, target commit) pairs, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swept {
    pub issue: u64,
    pub title: String,
    pub closed_at: String,
    pub fact: DeliveryFact,
    pub releases: Vec<(String, String)>,
}

/// The fact source: resolves the closed issues of one repo and every
/// fact the per-issue classification needs. `probe` covers the issue's
/// runtime surface (D5) when a probe URL exists.
pub trait DeliverySource {
    fn collect(&mut self, repo: &str, limit: u64) -> Result<Vec<Swept>, String>;
    fn probe(&mut self, url: &str) -> Result<bool, String>;
    /// The idempotency keys (`<repo>#<issue>/<gate>`) of the currently
    /// OPEN delivery-gap issues (spiral #92). The key body carries the
    /// `spiral:delivery-gap:"<key>"` marker.
    fn open_gap_keys(&mut self, repo: &str) -> Result<std::collections::BTreeSet<String>, String>;
    /// Open one `factory-improvement` gap issue; returns its number.
    fn open_gap_issue(
        &mut self,
        repo: &str,
        title: &str,
        body: &str,
        label: &str,
    ) -> Result<u64, String>;
}

/// The gh-backed source (the sweep's real edge).
#[derive(Debug)]
pub struct GhDeliverySource {
    pub gh_path: String,
}

impl Default for GhDeliverySource {
    fn default() -> Self {
        GhDeliverySource {
            gh_path: "gh".to_string(),
        }
    }
}

impl GhDeliverySource {
    fn gh_json(&self, args: &[&str]) -> Result<Value, String> {
        let out = Command::new(&self.gh_path)
            .args(args)
            .output()
            .map_err(|e| format!("spawn gh: {e}"))?;
        if !out.status.success() {
            let cmd = args.first().copied().unwrap_or("").to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).to_string();
            return Err(format!("gh {cmd} failed: {stderr}"));
        }
        serde_json::from_slice(&out.stdout).map_err(|e| format!("gh json: {e}"))
    }

    /// `gh api repos/<repo>/compare/<base>...<tip>`: status `ahead` means
    /// the tip contains the base commit.
    fn contains(&self, repo: &str, base: &str, tip: &str) -> Result<bool, String> {
        let status = self
            .gh_json(&["api", &format!("repos/{repo}/compare/{base}...{tip}")])?
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("diverged")
            .to_string();
        Ok(status == "ahead")
    }

    /// Deref a tag ref once (annotated tags point at a tag object).
    fn tag_commit(&self, repo: &str, tag: &str) -> Result<String, String> {
        let object = self
            .gh_json(&["api", &format!("repos/{repo}/git/ref/tags/{tag}")])?
            .get("object")
            .cloned()
            .ok_or_else(|| format!("tag {tag}: no object"))?;
        let object_type = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("commit");
        if object_type == "tag" {
            let object_sha = object
                .get("sha")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            self.gh_json(&["api", &format!("repos/{repo}/git/tags/{object_sha}")])
                .map_err(|e| format!("tag {tag}: deref failed: {e}"))?
                .pointer("/object/sha")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("tag {tag}: deref failed"))
        } else {
            Ok(object
                .get("sha")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string())
        }
    }

    /// `(tag, target_commit)` pairs, newest first.
    fn releases(&self, repo: &str) -> Result<Vec<(String, String)>, String> {
        let list = self.gh_json(&[
            "release", "list", "-R", repo, "--limit", "20", "--json", "tagName",
        ])?;
        let Some(items) = list.as_array() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for rel in items {
            let Some(tag) = rel.get("tagName").and_then(Value::as_str) else {
                continue;
            };
            let sha = self.tag_commit(repo, tag)?;
            out.push((tag.to_string(), sha));
        }
        Ok(out)
    }

    fn ci_green_on(&self, repo: &str, sha: &str) -> Result<bool, String> {
        let v = self.gh_json(&[
            "run",
            "list",
            "-R",
            repo,
            "--commit",
            sha,
            "--limit",
            "10",
            "--json",
            "status,conclusion",
        ])?;
        let Some(runs) = v.as_array() else {
            return Ok(false);
        };
        Ok(runs.iter().any(|r| {
            r.get("status").and_then(Value::as_str) == Some("completed")
                && r.get("conclusion").and_then(Value::as_str) == Some("success")
        }))
    }

    fn sweep_repository(&self, repo: &str, limit: u64) -> Result<Vec<Swept>, String> {
        let issues = self.gh_json(&[
            "issue",
            "list",
            "-R",
            repo,
            "--state",
            "closed",
            "--limit",
            &limit.to_string(),
            "--json",
            "number,title,closedAt",
        ])?;
        let Some(list) = issues.as_array() else {
            return Err("unexpected gh issue list payload".into());
        };
        let tip = self
            .gh_json(&["api", &format!("repos/{repo}/commits/master")])?
            .get("sha")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let releases = self.releases(repo)?;
        let deployed_marker = self
            .gh_json(&["api", &format!("repos/{repo}/git/ref/tags/deployed")])
            .ok()
            .and_then(|v| {
                v.pointer("/object/sha")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });

        let mut swept = Vec::new();
        for item in list {
            let Some(number) = item.get("number").and_then(Value::as_u64) else {
                continue;
            };
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let closed_at = item
                .get("closedAt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();

            // The timeline names the closing/linked pull requests; the
            // first LANDED pull request wins (the audit's rule).
            let timeline = self.gh_json(&[
                "api",
                &format!("repos/{repo}/issues/{number}/timeline?per_page=100"),
            ])?;
            let mut merge_sha: Option<String> = None;
            if let Some(events) = timeline.as_array() {
                for ev in events {
                    let Some(pr_url) = ev
                        .pointer("/source/issue/pull_request/url")
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let Some(_merged) = ev
                        .pointer("/source/issue/pull_request/merged_at")
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    let Some(pr_number) = pr_url
                        .rsplit('/')
                        .next()
                        .and_then(|p| p.parse::<u64>().ok())
                    else {
                        continue;
                    };
                    let pr = self.gh_json(&["api", &format!("repos/{repo}/pulls/{pr_number}")])?;
                    if let Some(sha) = pr.get("merge_commit_sha").and_then(Value::as_str) {
                        merge_sha = Some(sha.to_string());
                        break;
                    }
                }
            }

            // D1: contained in the master tip.
            let merged_on_master = merge_sha
                .as_ref()
                .map(|sha| self.contains(repo, sha, &tip))
                .transpose()
                .unwrap_or(None);
            // D2: some release's target commit descends from the merge.
            let released = merge_sha.as_ref().and_then(|sha| {
                releases
                    .iter()
                    .find(|(_, target)| {
                        target.as_str() == sha.as_str()
                            || self.contains(repo, sha, target).unwrap_or(false)
                    })
                    .map(|(tag, _)| tag.clone())
            });
            // The ci proof runs on the RELEASED tree when there is one.
            let ci_green = released.as_ref().and_then(|tag| {
                let (_, target) = releases.iter().find(|(t, _)| t == tag)?;
                self.ci_green_on(repo, target).ok()
            });
            // D3 when the repo ships a deployed marker.
            let deployed = merge_sha.as_ref().and_then(|sha| {
                deployed_marker.as_ref().map(|marker| {
                    marker.as_str() == sha.as_str()
                        || self.contains(repo, sha, marker).unwrap_or(false)
                })
            });

            swept.push(Swept {
                issue: number,
                title,
                closed_at,
                fact: DeliveryFact {
                    repo: repo.to_string(),
                    issue: number,
                    merge_sha: merge_sha.clone(),
                    master_tip_sha: tip.clone(),
                    merged_on_master,
                    released,
                    deployed,
                    ci_green_on_released_tree: ci_green,
                    probe_ok: None,
                },
                releases: releases.clone(),
            });
        }
        Ok(swept)
    }
}

impl DeliverySource for GhDeliverySource {
    fn collect(&mut self, repo: &str, limit: u64) -> Result<Vec<Swept>, String> {
        self.sweep_repository(repo, limit)
    }

    fn open_gap_keys(&mut self, repo: &str) -> Result<std::collections::BTreeSet<String>, String> {
        let v = self.gh_json(&[
            "issue",
            "list",
            "-R",
            repo,
            "--state",
            "open",
            "--label",
            "factory-improvement",
            "--limit",
            "60",
            "--json",
            "body",
        ])?;
        let mut keys = std::collections::BTreeSet::new();
        if let Some(items) = v.as_array() {
            for item in items {
                let Some(body) = item.get("body").and_then(Value::as_str) else {
                    continue;
                };
                let needle = "spiral:delivery-gap:\"";
                let Some(start) = body.find(needle) else {
                    continue;
                };
                let tail = &body[start + needle.len()..];
                if let Some(end) = tail.find('"') {
                    keys.insert(tail[..end].to_string());
                }
            }
        }
        Ok(keys)
    }

    fn open_gap_issue(
        &mut self,
        repo: &str,
        title: &str,
        body: &str,
        label: &str,
    ) -> Result<u64, String> {
        let url = self
            .gh_json(&[
                "issue", "create", "-R", repo, "--title", title, "--body", body, "--label", label,
            ])?
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        url.rsplit('/')
            .next()
            .and_then(|p| p.parse::<u64>().ok())
            .ok_or_else(|| format!("issue create returned {url}"))
    }

    fn probe(&mut self, url: &str) -> Result<bool, String> {
        let code = Command::new("curl")
            .args(["-s", "-o", "/dev/null", "-w", "%{http_code}", url])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        Ok(code == "200")
    }
}

/// The in-memory source for tests: returns fixed swept rows, no gh, no
/// network (the issue's own rule).
#[derive(Debug, Default)]
pub struct FakeDeliverySource {
    pub rows: Vec<Swept>,
    pub probe_ok: bool,
    /// The marker keys the test seeds as already-open gap issues.
    pub open_gap_bodies: std::collections::BTreeSet<String>,
    /// The titles the fake recorded when the loop opened gap issues.
    pub created: Vec<String>,
}

impl DeliverySource for FakeDeliverySource {
    fn open_gap_keys(&mut self, _repo: &str) -> Result<std::collections::BTreeSet<String>, String> {
        Ok(std::collections::BTreeSet::from_iter(
            self.open_gap_bodies.iter().cloned(),
        ))
    }

    fn open_gap_issue(
        &mut self,
        _repo: &str,
        title: &str,
        _body: &str,
        _label: &str,
    ) -> Result<u64, String> {
        self.created.push(title.to_string());
        Ok(self.created.len() as u64)
    }

    fn collect(&mut self, repo: &str, limit: u64) -> Result<Vec<Swept>, String> {
        Ok(self
            .rows
            .iter()
            .filter(|r| r.fact.repo == repo)
            .take(limit as usize)
            .cloned()
            .collect())
    }

    fn probe(&mut self, _url: &str) -> Result<bool, String> {
        Ok(self.probe_ok)
    }
}
