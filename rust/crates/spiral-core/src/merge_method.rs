//! Which merge method the standing authorization sends (issue #5027): the
//! operator's preference is a wish, the target branch's rules are the
//! authority. Pure; the GitHub adapter does the reads.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One way GitHub lands a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeMethod {
    Squash,
    Merge,
    Rebase,
}

impl MergeMethod {
    const ALL: [MergeMethod; 3] = [MergeMethod::Squash, MergeMethod::Merge, MergeMethod::Rebase];

    /// The word GitHub and `factory.toml` use.
    pub fn name(self) -> &'static str {
        match self {
            MergeMethod::Squash => "squash",
            MergeMethod::Merge => "merge",
            MergeMethod::Rebase => "rebase",
        }
    }

    /// The repository setting that switches the method on.
    fn setting(self) -> &'static str {
        match self {
            MergeMethod::Squash => "allow_squash_merge",
            MergeMethod::Merge => "allow_merge_commit",
            MergeMethod::Rebase => "allow_rebase_merge",
        }
    }
}

/// The method one merge sends, and why: the audit record's words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeDecision {
    pub method: MergeMethod,
    pub reason: String,
}

impl MergeDecision {
    /// Today's squash, when nothing may override it.
    pub fn squash(reason: impl Into<String>) -> Self {
        MergeDecision {
            method: MergeMethod::Squash,
            reason: reason.into(),
        }
    }
}

/// Pick the first method of `wanted` (the preference, then the fallback
/// order) that the branch permits.
///
/// - `wanted` empty: nothing configured, squash as before.
/// - `rules`: every rule of the target branch (`GET
///   /repos/{repo}/rules/branches/{branch}`, all pages). `None` is an
///   incomplete or failed read, which authorizes no override: squash if
///   `wanted` lists it, else a refusal.
/// - `repository`: the repository object. Its switches only narrow what
///   the acting identity may send; they never authorize a method.
pub fn resolve(
    wanted: &[MergeMethod],
    rules: Option<&[Value]>,
    repository: Option<&Value>,
) -> Result<MergeDecision, String> {
    let Some(preferred) = wanted.first() else {
        return Ok(MergeDecision::squash("no preference configured"));
    };
    let Some(rules) = rules else {
        if !wanted.contains(&MergeMethod::Squash) {
            return Err("branch rules unreadable and squash is not configured".into());
        }
        return Ok(MergeDecision::squash(
            "branch rules unreadable; preference not applied",
        ));
    };
    let branch_allows = |method: MergeMethod| {
        rules.iter().all(|rule| match rule["type"].as_str() {
            Some("required_linear_history") => method != MergeMethod::Merge,
            Some("pull_request") => rule["parameters"]["allowed_merge_methods"]
                .as_array()
                .is_none_or(|list| list.iter().any(|one| one == method.name())),
            _ => true,
        })
    };
    let permitted: Vec<MergeMethod> = MergeMethod::ALL
        .into_iter()
        .filter(|method| branch_allows(*method))
        .filter(|method| {
            repository.and_then(|repo| repo[method.setting()].as_bool()) != Some(false)
        })
        .collect();
    let names = permitted
        .iter()
        .map(|method| method.name())
        .collect::<Vec<_>>()
        .join(", ");
    match wanted.iter().find(|method| permitted.contains(method)) {
        Some(method) if method == preferred => Ok(MergeDecision {
            method: *method,
            reason: format!("preferred; the branch permits {names}"),
        }),
        Some(method) => Ok(MergeDecision {
            method: *method,
            reason: format!(
                "fallback: {} is not permitted; the branch permits {names}",
                preferred.name()
            ),
        }),
        None => Err(format!(
            "no configured merge method is permitted; the branch permits {}",
            if names.is_empty() { "none" } else { &names }
        )),
    }
}
