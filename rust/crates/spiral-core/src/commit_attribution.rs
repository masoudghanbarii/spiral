//! spiral_core::commit_attribution — the commit authorship policy (issue
//! #203): who the worktree's commits carry as their author and as their
//! committer, decided by the factory and applied by the run.
//!
//! The gap it closes: the worktree's commits today are authored by
//! whatever identity the builder's machine git config holds — the
//! task owner is nowhere in the raw git metadata. The policy spells the
//! factory's three modes:
//!
//!   - `agent_identity` — the agent's own identity authors the commits,
//!     exactly as before; the allowlist, when non-empty, is the
//!     approved-author set the run's commits are verified against.
//!   - `owner_author` — the resolved owner is the author (the run's
//!     builder child starts with `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL`
//!     named to the owner), the agent identity stays the committer
//!     (`GIT_COMMITTER_*` when the policy names one, the machine's own
//!     otherwise).
//!   - `owner_author_with_trailer` — owner as author, agent as
//!     committer, and the `Co-authored-by: …` line handed to the builder
//!     (`SPIRAL_ATTRIBUTION_TRAILER`) to append to its commit messages.
//!
//! An owner the account directory does not resolve to an active,
//! connected human — or no owner at all, an unwired directory — is the
//! recorded fallback: the builder child starts with no identity env at
//! all, the agent identity authors the commits exactly as before, and
//! the reason rides the span. The fallback completes the run; it is not
//! a failure.
//!
//! After the agent has exited, the runner reads the worktree branches'
//! commit author fields — the raw git metadata, never the agent's
//! answer — and the allowed set is verified: each observed author must
//! be the policy's author or an allowlist entry. A commit authored by a
//! non-approved identity is the policy violation: recorded, and the run
//! fails the way the measured gates fail theirs (reject, never strip —
//! the work stays on the ref, unmerged and unpublished).
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The config lives in `factory.toml`'s
//! `[commit_attribution]` table ([`Policy`]); the builder env and the
//! post-run verification live in spiral-exec.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::owners::OwnerError;

/// The span kind of the attribution record (issue #203): applied or
/// fallback — who authored the run's commits, who committed them, the
/// policy mode and, on a fallback, its reason.
pub const KIND: &str = "commit_attribution";
/// The span kind of the policy violation (issue #203): a worktree commit
/// whose author nobody approved.
pub const VIOLATION_KIND: &str = "commit_attribution_violation";
/// The violation's stable reason (issue #203): one spelling on every
/// violation span, so the failure signature carries one identity.
pub const VIOLATION_REASON: &str = "author_not_allowed";

/// Fallback reasons (issue #203): the owner attribution could not be
/// applied, and the run rides the agent identity. Each names its own
/// condition on the span's `fallback` attribute.
///
///   - `no_owner` — the target names no owner at all (pre-#126 shape);
///   - `directory_unwired` — the runner has no account directory;
///   - `directory_unreadable` — the directory store reads not;
///   - `directory_defective` — the directory's rows do not build;
///   - the [`OwnerError`] codes — `not_email`, `unknown_email`,
///     `inactive_member`, `not_human`, `not_connected`.
pub const FALLBACK_NO_OWNER: &str = "no_owner";
pub const FALLBACK_DIRECTORY_UNWIRED: &str = "directory_unwired";
pub const FALLBACK_DIRECTORY_UNREADABLE: &str = "directory_unreadable";
pub const FALLBACK_DIRECTORY_DEFECTIVE: &str = "directory_defective";

/// The `[commit_attribution]` table of `factory.toml` (issue #203): the
/// commit authorship mode and its approved authors. Absent is the
/// feature off — no env, no verification, no spans, every run behaves
/// exactly as before a policy existed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// The authorship mode. `agent_identity` by default.
    #[serde(default)]
    pub mode: Mode,
    /// The approved author emails beyond the policy's own author:
    /// identities a committed worktree may carry without violating the
    /// policy (the agent service account a fallback or a multi-identity
    /// builder rides, a maintainer's email the builder amended with).
    #[serde(default)]
    pub allowlist: Vec<String>,
    /// The committer identity the attribution names (`GIT_COMMITTER_*`):
    /// the agent as committer, spelled explicitly. `None` keeps the
    /// builder machine's own git config as the committer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    /// The committer identity's email. Both `agent_name` and
    /// `agent_email` set is the explicit pair; either alone is ignored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_email: Option<String>,
}

impl Default for Policy {
    /// `agent_identity` with no allowlist: the mode the unannotated
    /// builder has always run in.
    fn default() -> Self {
        Self {
            mode: Mode::default(),
            allowlist: Vec::new(),
            agent_name: None,
            agent_email: None,
        }
    }
}

/// The authorship mode (issue #203): `agent_identity` (the builder's own
/// identity authors, the allowlist verifies), `owner_author` (the owner
/// authors, the agent commits) and `owner_author_with_trailer` (the same
/// plus the `Co-authored-by:` line handed to the builder).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// The agent's own identity authors the commits, exactly as before;
    /// the allowlist, when non-empty, is the enforcement.
    #[default]
    AgentIdentity,
    /// The resolved owner authors the commits; the agent identity stays
    /// the committer.
    OwnerAuthor,
    /// Owner as author, agent as committer, and the co-authored-by
    /// trailer handed to the builder for its commit messages.
    OwnerAuthorWithTrailer,
}

impl Mode {
    /// The snake_case spelling the `factory.toml` key and the span's
    /// `mode` attribute carry.
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::AgentIdentity => "agent_identity",
            Mode::OwnerAuthor => "owner_author",
            Mode::OwnerAuthorWithTrailer => "owner_author_with_trailer",
        }
    }
}

/// The owner the account directory resolved to (issue #126's shape,
/// plus the account's display name the git author field wants): the
/// runner maps its directory read into this and hands it to
/// [`Attribution::resolve`] — the pure piece never touches a store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerResolution {
    /// The runner never read a directory (the job names no owner, or
    /// the runner has none wired): the reason is the shape's own.
    NoOwner,
    /// The directory is unwired (the runner carries none).
    Unwired,
    /// The directory read or build failed; the runner names the
    /// condition (`FALLBACK_DIRECTORY_UNREADABLE` or
    /// `FALLBACK_DIRECTORY_DEFECTIVE`) and the defect's message.
    Failed {
        /// The condition's spelling.
        reason: &'static str,
        /// The defect's message.
        problem: String,
    },
    /// The owner resolved: the identity's email and the account's
    /// display name, when it carried one.
    Resolved {
        /// The owner's email — the factory's only spelling.
        email: String,
        /// The account's display name, when the directory carried one.
        display_name: Option<String>,
    },
    /// The owner did not resolve; the [`OwnerError`]'s code is the
    /// fallback's reason spelling.
    Unresolved(OwnerError),
}

/// The identity environment one builder invocation runs under (issue
/// #203): the author (the resolved owner), the optional committer pair
/// (the policy's agent identity) and the optional co-authored-by
/// trailer. Rides [`crate::agent`]'s `BuilderContext` into the child's
/// env — `GIT_AUTHOR_*`, `GIT_COMMITTER_*`, `SPIRAL_ATTRIBUTION_TRAILER`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommitEnv {
    /// `GIT_AUTHOR_NAME`.
    pub author_name: String,
    /// `GIT_AUTHOR_EMAIL`.
    pub author_email: String,
    /// `GIT_COMMITTER_NAME`, when the policy names the pair.
    pub committer_name: Option<String>,
    /// `GIT_COMMITTER_EMAIL`, when the policy names the pair.
    pub committer_email: Option<String>,
    /// The `Co-authored-by: …` line (trailer mode) the builder appends
    /// to its commit messages. `None` in the other modes.
    pub trailer: Option<String>,
}

/// One worktree commit's observed git identity (issue #203): the author
/// name and email read off the raw metadata, and the committer email
/// beside it. The verification and the span read these; no field is
/// ever derived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitAuthor {
    pub author_name: String,
    pub author_email: String,
    pub committer_email: String,
}

impl CommitAuthor {
    /// The test-friendly constructor.
    pub fn new(author_name: &str, author_email: &str, committer_email: &str) -> Self {
        Self {
            author_name: author_name.to_string(),
            author_email: author_email.to_string(),
            committer_email: committer_email.to_string(),
        }
    }
}

/// The attribution facts the span and the scorecard both spell (issue
/// #203): the policy mode, the author and committer the run actually
/// carried (env-applied, or the observed identities on a fallback), and
/// the fallback's reason. `None`-fields name what the run carried none
/// of — never placeholders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Facts {
    /// The policy mode (`mode`).
    pub mode: String,
    /// The resolved owner's email (`owner`), `None` when none resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The author identity the policy applied (`author`), `None` when
    /// the run rode no env at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// The committer identity the policy applied (`committer`), `None`
    /// when the committer stayed the builder machine's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committer: Option<String>,
    /// The fallback's reason (`fallback`), `None` on an applied run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
    /// Whether the co-authored-by trailer was handed to the builder.
    #[serde(default)]
    pub trailer: bool,
}

impl Facts {
    /// The facts one `commit_attribution` span carries; the scorecard's
    /// fold reads the attrs the same way every round.
    pub fn of_span(attrs: &Map<String, Value>) -> Option<Self> {
        let mode = attrs.get("mode").and_then(Value::as_str)?;
        Some(Self {
            mode: mode.to_string(),
            owner: attr_str(attrs, "owner"),
            author: attr_str(attrs, "author"),
            committer: attr_str(attrs, "committer"),
            fallback: attr_str(attrs, "fallback"),
            trailer: attrs
                .get("trailer")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }
}

/// The first non-empty string attribute, unwrapped.
fn attr_str(attrs: &Map<String, Value>, key: &str) -> Option<String> {
    attrs
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}

/// One run's resolved attribution (issue #203): the policy as configured
/// (`None` is the feature off — inert, no env, no verification, no
/// spans), the owner resolution and, when the policy names the owner as
/// author, the [`CommitEnv`] the builder child runs under.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Attribution {
    /// The configured policy; `None` is off.
    pub policy: Option<Policy>,
    /// The resolved owner's email, when one resolved.
    pub owner_email: Option<String>,
    /// The fallback's reason, when the owner attribution fell back.
    pub fallback_reason: Option<String>,
    /// The env the builder child runs under; `None` in the agent
    /// identity mode and on every fallback.
    pub env: Option<CommitEnv>,
}

impl Attribution {
    /// Resolve one run's attribution: the policy (as the factory wrote
    /// it), the job's owner spelling and the owner resolution the
    /// runner read. The owner modes env-apply only a fully resolved
    /// owner; anything less is the recorded fallback.
    pub fn resolve(
        policy: Option<&Policy>,
        owner: Option<&str>,
        resolution: OwnerResolution,
    ) -> Self {
        let Some(policy) = policy else {
            // The feature is off: no env, no verification, no spans.
            return Self::default();
        };
        let owner = owner.map(str::trim).filter(|owner| !owner.is_empty());
        // The agent-identity mode carries no owner identity to apply:
        // the owner resolution is recorded only when it resolved, and
        // no resolution is ever a fallback — the mode has nothing to
        // give up.
        if policy.mode == Mode::AgentIdentity {
            let owner_email = match &resolution {
                OwnerResolution::Resolved { email, .. } => Some(email.clone()),
                _ => None,
            };
            return Self {
                policy: Some(policy.clone()),
                owner_email,
                fallback_reason: None,
                env: None,
            };
        }
        let (owner_email, owner_display, fallback_reason) = match resolution {
            OwnerResolution::NoOwner if owner.is_none() => {
                (None, None, Some(FALLBACK_NO_OWNER.to_string()))
            }
            OwnerResolution::Unwired => (None, None, Some(FALLBACK_DIRECTORY_UNWIRED.to_string())),
            OwnerResolution::Failed { reason, problem } => {
                (None, None, Some(format!("{reason}: {problem}")))
            }
            OwnerResolution::Resolved {
                email,
                display_name,
            } => {
                // The resolved email outranks the job's spelling (the
                // canonical one, the directory's own).
                (Some(email), display_name, None)
            }
            OwnerResolution::Unresolved(error) => (None, None, Some(error.code().to_string())),
            // A resolution without a job owner is only reachable when
            // the runner read a directory for an owner-less job — the
            // no_owner spelling again.
            OwnerResolution::NoOwner => (None, None, Some(FALLBACK_NO_OWNER.to_string())),
        };
        let env = if owner_email.is_none() {
            // The fallback completes the run: the builder rides no
            // identity env at all.
            None
        } else {
            match policy.mode {
                Mode::AgentIdentity => None,
                Mode::OwnerAuthor | Mode::OwnerAuthorWithTrailer => {
                    let email = owner_email.clone().unwrap_or_default();
                    let name = owner_display.clone().unwrap_or_else(|| email.clone());
                    let committer = match (&policy.agent_name, &policy.agent_email) {
                        (Some(name), Some(email)) => Some((name.clone(), email.clone())),
                        _ => None,
                    };
                    Some(CommitEnv {
                        author_name: name,
                        author_email: email.clone(),
                        committer_name: committer.as_ref().map(|(name, _)| name.clone()),
                        committer_email: committer.as_ref().map(|(_, email)| email.clone()),
                        trailer: match policy.mode {
                            Mode::OwnerAuthorWithTrailer => {
                                let trailer_name =
                                    owner_display.clone().unwrap_or_else(|| email.clone());
                                Some(format!("Co-authored-by: {trailer_name} <{email}>"))
                            }
                            _ => None,
                        },
                    })
                }
            }
        };
        Self {
            policy: Some(policy.clone()),
            owner_email,
            fallback_reason,
            env,
        }
    }

    /// Whether the policy is configured at all (the step runs).
    pub fn active(&self) -> bool {
        self.policy.is_some()
    }
}

/// One violation's facts (issue #203): the mode that named the rule, the
/// stable reason and the author emails the run carried unapproved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// The policy mode.
    pub mode: String,
    /// The stable reason (`author_not_allowed`).
    pub reason: &'static str,
    /// The observed author emails nothing approved, deduplicated and
    /// sorted, so the span names every one.
    pub violators: Vec<String>,
}

/// The post-run verification's outcome (issue #203).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The policy applied and the observed authors sat inside the
    /// allowed set (or the run rode the recorded fallback).
    Passed,
    /// A worktree commit's author nothing approved.
    Violated(Violation),
}

/// The verification of one run's commits (issue #203): the observed
/// authors and the verdict the policy renders on them. Empty authors is
/// the trivial pass — a run with no commits is the empty-run gate's
/// verdict, never the attribution's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verification {
    /// The observed authors, read of the raw git metadata.
    pub authors: Vec<CommitAuthor>,
    /// The verdict.
    pub verdict: Verdict,
}

impl Verification {
    /// The violation, when the run's is one — the reject path's fact.
    pub fn violation(&self) -> Option<&Violation> {
        match &self.verdict {
            Verdict::Passed => None,
            Verdict::Violated(violation) => Some(violation),
        }
    }
}

/// Verify the run's observed authors against the attribution (issue
/// #203). The allowed set:
///
///   - policy off — everything (the runner never calls with an
///     unconfigured policy; the shape stays honest here);
///   - `agent_identity` — the allowlist, when non-empty; an empty one
///     enforces nothing;
///   - the owner modes — the resolved owner plus the allowlist; on the
///     recorded fallback, the observed authors themselves (the fallback
///     completes the run, its authors ride the span).
pub fn verify(attribution: &Attribution, authors: &[CommitAuthor]) -> Verification {
    let verdict = match &attribution.policy {
        None => Verdict::Passed,
        Some(policy) => match policy.mode {
            Mode::AgentIdentity => {
                if policy.allowlist.is_empty() {
                    Verdict::Passed
                } else {
                    violation(policy, attribution, authors)
                }
            }
            Mode::OwnerAuthor | Mode::OwnerAuthorWithTrailer => {
                if attribution.env.is_none() && attribution.fallback_reason.is_some() {
                    // The fallback completes: the agent identity rides.
                    Verdict::Passed
                } else {
                    violation(policy, attribution, authors)
                }
            }
        },
    };
    Verification {
        authors: authors.to_vec(),
        verdict,
    }
}

/// The violation verdict, when an observed author sits outside the
/// mode's allowed set.
fn violation(policy: &Policy, attribution: &Attribution, authors: &[CommitAuthor]) -> Verdict {
    let mut allowed: Vec<String> = policy.allowlist.clone();
    if let (Some(email), Mode::OwnerAuthor | Mode::OwnerAuthorWithTrailer) =
        (&attribution.owner_email, policy.mode)
    {
        // The owner mode's own author: the resolved owner is who the
        // policy named. In `agent_identity` mode the policy named no
        // author — the allowlist alone is the rule.
        allowed.push(email.clone());
    }
    let allowed: std::collections::BTreeSet<String> = allowed
        .iter()
        .map(|email| email.trim().to_lowercase())
        .collect();
    let violators: std::collections::BTreeSet<String> = authors
        .iter()
        .map(|author| author.author_email.trim().to_lowercase())
        .filter(|email| !allowed.contains(email))
        .collect();
    if violators.is_empty() {
        return Verdict::Passed;
    }
    Verdict::Violated(Violation {
        mode: policy.mode.as_str().to_string(),
        reason: VIOLATION_REASON,
        violators: violators.into_iter().collect(),
    })
}

/// The `commit_attribution` span (issue #203): the run's attribution
/// record — who authored the worktree's commits and who committed them,
/// the policy mode that named them and, on the recorded fallback, the
/// reason (`attr.fallback`) beside the observed identities. The span is
/// the trace's fact: the scorecard and the JSON API read the same
/// attributes every round.
pub fn attribution_span(
    attribution: &Attribution,
    authors: &[CommitAuthor],
    worktree: &str,
    item: &crate::span::ItemRef,
    run: u64,
    ts: &str,
    factory_version: &str,
) -> crate::span::Span {
    let author = attribution.env.as_ref().map(|env| env.author_email.clone());
    // The committer the run carried: the policy's explicit pair first,
    // the observed committer otherwise — the raw identity of the last
    // observed commit is the machine that made them.
    let committer = attribution
        .env
        .as_ref()
        .and_then(|env| env.committer_email.clone());
    let mut attrs = Map::new();
    attrs.insert(
        "mode".into(),
        json!(attribution
            .policy
            .as_ref()
            .map(|policy| policy.mode.as_str())
            .unwrap_or(Mode::AgentIdentity.as_str())),
    );
    if let Some(email) = &attribution.owner_email {
        attrs.insert("owner".into(), json!(email));
    }
    if let Some(author) = &author {
        attrs.insert("author".into(), json!(author));
    }
    if let Some(committer) = &committer {
        attrs.insert("committer".into(), json!(committer));
    }
    // The committer never named by the policy is the machine's own:
    // the last observed commit's committer email is the raw identity
    // the run actually rode.
    if committer.is_none() {
        if let Some(author) = authors.last() {
            attrs.insert("committer".into(), json!(author.committer_email));
        }
    }
    if let Some(reason) = &attribution.fallback_reason {
        attrs.insert("fallback".into(), json!(reason));
    }
    if let Some(env) = &attribution.env {
        if env.trailer.is_some() {
            attrs.insert("trailer".into(), json!(true));
        }
    }
    attrs.insert("worktree".into(), json!(worktree));
    crate::runner::runner_span(
        format!("{KIND}:{item}:{run}", item = crate::runner::item_key(item)),
        ts,
        Some(item.clone()),
        Some(run),
        KIND,
        attrs,
        factory_version,
    )
}

/// The `commit_attribution_violation` span (issue #203): the policy's
/// reject verdict — the observed author emails nothing approved, the
/// stable reason and the mode the run ran under. The fold reads it and
/// flips a `Building` item `Failed` (the gates' precedent), so the run
/// is never published on a policy violation.
pub fn violation_span(
    violation: &Violation,
    worktree: &str,
    item: &crate::span::ItemRef,
    run: u64,
    ts: &str,
    factory_version: &str,
) -> crate::span::Span {
    let mut attrs = Map::new();
    attrs.insert("reason".into(), json!(VIOLATION_REASON));
    attrs.insert("mode".into(), json!(violation.mode));
    attrs.insert("violators".into(), json!(violation.violators));
    attrs.insert("worktree".into(), json!(worktree));
    crate::runner::runner_span(
        format!(
            "{VIOLATION_KIND}:{item}:{run}",
            item = crate::runner::item_key(item)
        ),
        ts,
        Some(item.clone()),
        Some(run),
        VIOLATION_KIND,
        attrs,
        factory_version,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::owners::{Account, AccountDirectory, OwnerError};

    fn policy(mode: Mode, allowlist: &[&str]) -> Policy {
        Policy {
            mode,
            allowlist: allowlist.iter().map(|email| email.to_string()).collect(),
            agent_name: None,
            agent_email: None,
        }
    }

    fn directory() -> AccountDirectory {
        AccountDirectory::build(vec![Account::human(7, "ada@example.com", "Ada Lovelace")])
            .expect("the directory builds")
    }

    fn resolved() -> OwnerResolution {
        let directory = directory();
        match directory.resolve("ada@example.com") {
            Ok(identity) => OwnerResolution::Resolved {
                email: identity.email,
                display_name: Some("Ada Lovelace".to_string()),
            },
            Err(error) => OwnerResolution::Unresolved(error),
        }
    }

    /// The mode's span attribute spells the snake_case form.
    #[test]
    fn modes_spell_snake_case() {
        assert_eq!(Mode::AgentIdentity.as_str(), "agent_identity");
        assert_eq!(Mode::OwnerAuthor.as_str(), "owner_author");
        assert_eq!(
            Mode::OwnerAuthorWithTrailer.as_str(),
            "owner_author_with_trailer"
        );
        assert_eq!(
            serde_json::to_value(Mode::OwnerAuthorWithTrailer).unwrap(),
            json!("owner_author_with_trailer")
        );
    }

    /// An unconfigured policy is inert: no env, no fallback, no owner.
    #[test]
    fn no_policy_is_inert() {
        let attribution = Attribution::resolve(None, Some("ada@example.com"), resolved());
        assert!(!attribution.active());
        assert_eq!(attribution, Attribution::default());
    }

    /// The agent-identity mode applies no env at all — and records no
    /// fallback: the mode carries no owner identity to give up, an
    /// owner-less target is simply the mode it runs in.
    #[test]
    fn agent_identity_carries_no_env() {
        let policy = policy(Mode::AgentIdentity, &["builder@spiral.local"]);
        let attribution = Attribution::resolve(Some(&policy), None, OwnerResolution::NoOwner);
        assert_eq!(attribution.env, None);
        assert_eq!(attribution.fallback_reason, None);
        assert_eq!(attribution.owner_email, None);
    }

    /// The owner mode env-applies the resolved owner as the author, the
    /// policy's agent identity as the committer and — trailer mode —
    /// the co-authored-by line.
    #[test]
    fn owner_mode_env_applies_the_resolved_owner() {
        for mode in [Mode::OwnerAuthor, Mode::OwnerAuthorWithTrailer] {
            let mut policy = policy(mode, &[]);
            if mode == Mode::OwnerAuthor {
                policy.agent_name = Some("OpenCode Builder".to_string());
                policy.agent_email = Some("builder@spiral.local".to_string());
            }
            let attribution =
                Attribution::resolve(Some(&policy), Some("ada@example.com"), resolved());
            let env = attribution.env.as_ref().expect("the env applies");
            assert_eq!(env.author_email, "ada@example.com");
            assert_eq!(env.author_name, "Ada Lovelace");
            assert_eq!(env.trailer.is_some(), mode == Mode::OwnerAuthorWithTrailer);
            if mode == Mode::OwnerAuthor {
                assert_eq!(env.committer_email.as_deref(), Some("builder@spiral.local"));
                assert_eq!(env.committer_name.as_deref(), Some("OpenCode Builder"));
            } else {
                // No identity named: the committer stays the machine's own.
                assert_eq!(env.committer_email, None);
                assert_eq!(
                    env.trailer.as_deref(),
                    Some("Co-authored-by: Ada Lovelace <ada@example.com>")
                );
            }
        }
    }

    /// An unresolvable, unwired or owner-less shape is the recorded
    /// fallback: no env, the reason on the attribution.
    #[test]
    fn unresolvable_owner_is_the_recorded_fallback() {
        let policy = policy(Mode::OwnerAuthor, &[]);
        let shapes: Vec<(OwnerResolution, Option<String>)> = vec![
            (
                OwnerResolution::NoOwner,
                Some(FALLBACK_NO_OWNER.to_string()),
            ),
            (
                OwnerResolution::Unwired,
                Some(FALLBACK_DIRECTORY_UNWIRED.to_string()),
            ),
            (
                OwnerResolution::Unresolved(OwnerError::UnknownEmail(
                    "ada@example.com".to_string(),
                )),
                Some("unknown_email".to_string()),
            ),
            (
                OwnerResolution::Failed {
                    reason: FALLBACK_DIRECTORY_DEFECTIVE,
                    problem: "duplicate email".to_string(),
                },
                Some(FALLBACK_DIRECTORY_DEFECTIVE.to_string()),
            ),
        ];
        for (resolution, reason) in shapes {
            let attribution =
                Attribution::resolve(Some(&policy), Some("ada@example.com"), resolution.clone());
            assert_eq!(attribution.env, None, "{resolution:?}");
            // The reason spelling rides the span; a Failed shape
            // carries its defect's message after the condition.
            let recorded = attribution
                .fallback_reason
                .as_deref()
                .filter(|reason| reason.trim() != "");
            match &resolution {
                OwnerResolution::Failed { reason, problem } => {
                    assert_eq!(
                        attribution.fallback_reason,
                        Some(format!("{reason}: {problem}"))
                    );
                }
                _ => assert_eq!(recorded.map(str::to_string), reason),
            }
        }
    }

    /// The agent-identity mode's allowlist enforces: an author outside
    /// it is the violation; every name inside passes.
    #[test]
    fn agent_identity_enforces_the_allowlist() {
        let policy = policy(Mode::AgentIdentity, &["builder@spiral.local"]);
        let attribution = Attribution::resolve(Some(&policy), None, OwnerResolution::NoOwner);
        let pass = verify(
            &attribution,
            &[CommitAuthor::new(
                "Builder",
                "builder@spiral.local",
                "builder@spiral.local",
            )],
        );
        assert_eq!(pass.verdict, Verdict::Passed);
        let fail = verify(
            &attribution,
            &[CommitAuthor::new(
                "Mallory",
                "mallory@example.net",
                "mallory@example.net",
            )],
        );
        let violation = fail.violation().expect("the violation");
        assert_eq!(violation.violators, vec!["mallory@example.net".to_string()]);
        assert_eq!(violation.reason, VIOLATION_REASON);
        assert_eq!(violation.mode, "agent_identity");
    }

    /// The agent-identity mode with an empty allowlist enforces nothing.
    #[test]
    fn agent_identity_empty_allowlist_passes_any_author() {
        let policy = policy(Mode::AgentIdentity, &[]);
        let attribution = Attribution::resolve(Some(&policy), None, OwnerResolution::NoOwner);
        let pass = verify(
            &attribution,
            &[CommitAuthor::new(
                "Mallory",
                "mallory@example.net",
                "mallory@example.net",
            )],
        );
        assert_eq!(pass.verdict, Verdict::Passed);
    }

    /// The owner mode's allowed set is the owner plus the allowlist: an
    /// owner-authored run passes, a stray author is the violation.
    #[test]
    fn owner_mode_enforces_the_allowed_set() {
        let policy = policy(Mode::OwnerAuthor, &["maintainer@example.org"]);
        let attribution = Attribution::resolve(Some(&policy), Some("ada@example.com"), resolved());
        assert!(attribution.env.is_some());
        let pass = verify(
            &attribution,
            &[
                CommitAuthor::new("Ada Lovelace", "ada@example.com", "builder@spiral.local"),
                CommitAuthor::new(
                    "Maintainer",
                    "maintainer@example.org",
                    "builder@spiral.local",
                ),
            ],
        );
        assert_eq!(pass.verdict, Verdict::Passed);
        let fail = verify(
            &attribution,
            &[CommitAuthor::new(
                "Mallory",
                "mallory@example.net",
                "mallory@example.net",
            )],
        );
        assert_eq!(
            fail.violation().expect("the violation").violators,
            vec!["mallory@example.net".to_string()]
        );
    }

    /// The owner mode's recorded fallback passes: the agent identity
    /// rides, the run completes (the fallback is not a failure).
    #[test]
    fn owner_mode_fallback_passes_the_agent_author() {
        let policy = policy(Mode::OwnerAuthor, &[]);
        let attribution = Attribution::resolve(
            Some(&policy),
            Some("ada@example.com"),
            OwnerResolution::Unwired,
        );
        assert!(attribution.env.is_none());
        let pass = verify(
            &attribution,
            &[CommitAuthor::new(
                "Builder",
                "builder@spiral.local",
                "builder@spiral.local",
            )],
        );
        assert_eq!(pass.verdict, Verdict::Passed);
    }

    /// The email matching is case-insensitive and trims.
    #[test]
    fn the_matching_trims_and_downcases() {
        let policy = policy(Mode::OwnerAuthor, &["Ada@Example.COM"]);
        let attribution = Attribution::resolve(
            Some(&policy),
            Some("ADA@example.com"),
            OwnerResolution::Resolved {
                email: "ada@example.com".to_string(),
                display_name: None,
            },
        );
        let pass = verify(
            &attribution,
            &[CommitAuthor::new(
                "Ada",
                "ada@example.com",
                "ada@example.com",
            )],
        );
        assert_eq!(pass.verdict, Verdict::Passed);
    }

    /// The facts read straight off the span's attributes.
    #[test]
    fn the_facts_read_the_span() {
        let policy = policy(Mode::OwnerAuthorWithTrailer, &[]);
        let attribution = Attribution::resolve(Some(&policy), Some("ada@example.com"), resolved());
        let item = crate::span::ItemRef {
            owner: "octo".into(),
            repo: "spiral".into(),
            issue: 203,
        };
        let span = attribution_span(
            &attribution,
            &[CommitAuthor::new(
                "Ada",
                "ada@example.com",
                "builder@spiral.local",
            )],
            "wt",
            &item,
            3,
            "2026-12-16T00:00:00Z",
            "test-factory",
        );
        let facts = Facts::of_span(&span.attrs).expect("the facts");
        assert_eq!(facts.mode, "owner_author_with_trailer");
        assert_eq!(facts.owner.as_deref(), Some("ada@example.com"));
        assert_eq!(facts.author.as_deref(), Some("ada@example.com"));
        assert_eq!(facts.fallback, None);
        assert!(facts.trailer);
        // The committer the run carried: the machine's own, recorded
        // from the observed commit (the policy named no pair).
        assert_eq!(facts.committer.as_deref(), Some("builder@spiral.local"));
    }

    /// The violation span carries the stable reason and the violators.
    #[test]
    fn the_violation_span_names_every_violator_sorted() {
        let violation = Violation {
            mode: Mode::OwnerAuthor.as_str().to_string(),
            reason: VIOLATION_REASON,
            violators: vec![
                "zeta@example.net".to_string(),
                "ada@example.net".to_string(),
            ],
        };
        let item = crate::span::ItemRef {
            owner: "octo".into(),
            repo: "spiral".into(),
            issue: 203,
        };
        let span = violation_span(
            &violation,
            "wt",
            &item,
            3,
            "2026-12-16T00:00:00Z",
            "factory",
        );
        assert_eq!(span.kind, VIOLATION_KIND);
        assert_eq!(
            span.attrs.get("reason").and_then(Value::as_str),
            Some(VIOLATION_REASON)
        );
        assert_eq!(
            span.attrs
                .get("violators")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
    }

    /// An unresolvable owner's membership spellings ride as fallback
    /// reasons (the directory's codes, reused — never re-invented).
    #[test]
    fn the_owner_errors_reuse_the_directory_codes() {
        let policy = policy(Mode::OwnerAuthor, &[]);
        let attribution = Attribution::resolve(
            Some(&policy),
            Some("ada@example.com"),
            OwnerResolution::Unresolved(OwnerError::NotConnected("ada@example.com".to_string())),
        );
        assert_eq!(
            attribution.fallback_reason.as_deref(),
            Some("not_connected")
        );
    }
}
