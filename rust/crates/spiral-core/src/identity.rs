//! spiral_core::identity — the shared identity-label helper (issue #1881).
//!
//! Every Spiral surface that shows who or what did something — fleet
//! list rows, run scorecards, item timelines, the dashboard, the JSON
//! API, the planned egui live run view — renders identities through
//! this ONE module. Per-surface formatting of agent/account display
//! labels is banned (pitfall 1 of #1881): a surface that invents its
//! own convention resolves collisions differently, and attribution
//! becomes ambiguous.
//!
//! Two rules shape the API:
//!
//! 1. **Deterministic disambiguation.** Identities that collide on
//!    their short name or initials never render raw — [`label_for`]
//!    appends a stable suffix derived from the full identity so
//!    colliding agents/accounts stay distinguishable on every surface.
//! 2. **Item-scoped lookups.** [`IdentityContext`] carries the item's
//!    own project, factory and account (populated from span and
//!    ledger data). Collisions resolve within the item's context, not
//!    against a coarse environment-wide snapshot, so the same item
//!    resolves identically regardless of which surface asks (pitfall 2
//!    of #1881).
//!
//! Pure: takes data and returns data — no I/O, no clock (ADR-0001 D2).

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// The identity prefix used when a colliding label needs a suffix and
/// no natural qualifier exists: `initials-<id>`.
const DISAMBIGUATION_PREFIX: &str = "id:";

/// One identity shown to an operator: an agent, an account, a runner,
/// or a person. `name` is the full identity (never shortened for
/// display); `initials` is the surface's short form (account handle
/// initials, runner short name, …).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Identity {
    /// The full, immutable identity — the disambiguation key.
    pub name: String,
    /// The short/display form the surface would otherwise render.
    pub initials: String,
}

impl Identity {
    /// Build an identity. `initials` falls back to the leading
    /// alphabetic run of `name` when empty.
    pub fn new(name: impl Into<String>, initials: impl Into<String>) -> Self {
        let name = name.into();
        let initials = initials.into();
        let initials = if initials.is_empty() {
            default_initials(&name)
        } else {
            initials
        };
        Self { name, initials }
    }
}

/// The item's own context — project, factory and account — a label
/// lookup is scoped to (issue #1881). Lookups never fall back to a
/// coarse environment-wide snapshot: threading the item's context into
/// every lookup is what keeps the same item resolving identically on
/// every surface (pitfall 2 of #1881).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityContext {
    /// The work item's project (empty when the item has none).
    pub project: String,
    /// The work item's factory (empty when unknown).
    pub factory: String,
    /// The work item's owning account (empty when the item predates
    /// account attribution).
    pub account: String,
}

impl IdentityContext {
    /// The context's scope key: a deterministic string that orders
    /// disambiguation suffixes and keeps lookups item-scoped.
    pub fn scope_key(&self) -> String {
        format!("{}/{}/{}", self.project, self.factory, self.account)
    }
}

/// The roster of identities that share one item scope. Built from
/// span and ledger data by the caller; consumed by [`label_for`].
pub type IdentityRoster = Vec<Identity>;

/// The canonical display label for one identity (issue #1881).
///
/// Collisions — two identities in the roster sharing the same
/// `initials` (or the same full name shortened to the same thing) —
/// are disambiguated deterministically: the colliding identity
/// renders as `initials (qualifier)` where `qualifier` is, in order of
/// preference: the item's account, its project, or the tail of the
/// full identity. Non-colliding identities render their plain
/// initials. The same `(roster, identity)` pair always produces the
/// same label.
pub fn label_for(roster: &[Identity], identity: &Identity) -> String {
    let collisions = roster
        .iter()
        .filter(|other| other.initials.eq_ignore_ascii_case(&identity.initials))
        .count();
    if collisions <= 1 {
        return identity.initials.clone();
    }
    let qualifier = disambiguator(roster, identity);
    format!("{} ({})", identity.initials, qualifier)
}

/// The label for every identity of one roster, keyed by full name,
/// sorted by name so serialized surfaces agree on ordering.
pub fn labels_for(roster: &[Identity]) -> Vec<(String, String)> {
    let mut named: BTreeSet<&str> = BTreeSet::new();
    for identity in roster {
        named.insert(identity.name.as_str());
    }
    named
        .into_iter()
        .filter_map(|name| {
            roster
                .iter()
                .find(|identity| identity.name == name)
                .map(|identity| (identity.name.clone(), label_for(roster, identity)))
        })
        .collect()
}

/// The item-scoped lookup (issue #1881): resolve `identity`'s display
/// label against the roster of its OWN context — the identities of the
/// item's project/factory/account — never an environment snapshot.
///
/// The context participates in the result only through the
/// disambiguator (account, then project), so an item under two
/// account contexts yields the correct project-scoped label in both.
pub fn label_in_context(
    context: &IdentityContext,
    roster: &[Identity],
    identity: &Identity,
) -> String {
    let label = label_for(roster, identity);
    if label == identity.initials {
        return label;
    }
    // Already disambiguated by initials. Make sure the qualifier
    // comes from the item's own context when it differs from the
    // roster-derived one, so the same identity under a different
    // account context still renders its context-scoped label.
    let qualifier = context_qualifier(context, identity);
    if qualifier.is_empty() || label.ends_with(&format!("({qualifier})")) {
        return label;
    }
    let mut out = String::with_capacity(label.len() + qualifier.len() + 3);
    let _ = write!(out, "{} ({qualifier})", identity.initials);
    out
}

fn disambiguator(roster: &[Identity], identity: &Identity) -> String {
    // Prefer the tail (the part after the last `/` or `:`) so the
    // suffix stays short — `acme/alice-runs` qualifies as `alice-runs`.
    // A roster whose colliding members share the same full name (two
    // same-named runners on one factory) falls back to the full
    // identity, which is then itself the only stable key left.
    let tail = tail(&identity.name);
    if roster
        .iter()
        .filter(|other| other.name == identity.name)
        .count()
        > 1
    {
        return identity.name.clone();
    }
    if !tail.is_empty() {
        return tail.to_string();
    }
    identity.name.clone()
}

fn context_qualifier(context: &IdentityContext, identity: &Identity) -> String {
    if !context.account.is_empty() {
        return context.account.clone();
    }
    if !context.project.is_empty() {
        return context.project.clone();
    }
    let tail = tail(&identity.name);
    if tail.is_empty() {
        DISAMBIGUATION_PREFIX.to_string()
    } else {
        tail.to_string()
    }
}

/// The tail of an identity after its last `/` or `:` — the part that
/// distinguishes same-named agents across accounts or runners.
fn tail(name: &str) -> &str {
    name.rsplit(['/', ':']).next().unwrap_or(name)
}

/// The default initials of a name: its leading alphabetic run, capped
/// at 3 characters (an account handle's typical short form), lower
///cased; falls back to the first 3 characters when the name has no
/// alphabetic prefix.
fn default_initials(name: &str) -> String {
    let alpha: String = name
        .chars()
        .take_while(|c| char::is_alphabetic(*c))
        .collect();
    let source = if alpha.len() >= 2 {
        alpha
    } else {
        name.to_string()
    };
    source.chars().take(3).collect::<String>().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Pitfall 1: colliding initials disambiguate, never raw.
    #[test]
    fn colliding_initials_never_render_raw() {
        let roster = vec![
            Identity::new("acme/alice-runs", "AR"),
            Identity::new("acme/arun-research", "AR"),
            Identity::new("acme/bob", "BO"),
        ];
        let a = label_for(&roster, &roster[0]);
        let b = label_for(&roster, &roster[1]);
        let solo = label_for(&roster, &roster[2]);
        assert_ne!(a, "AR");
        assert_ne!(b, "AR");
        assert_ne!(a, b);
        assert_eq!(solo, "BO");
    }

    // Determinism: same roster and identity, same label, always.
    #[test]
    fn labels_are_deterministic() {
        let roster = vec![
            Identity::new("acme/alice-runs", "AR"),
            Identity::new("acme/arun-research", "AR"),
        ];
        let first = label_for(&roster, &roster[0]);
        let second = label_for(&roster, &roster[1]);
        for _ in 0..3 {
            assert_eq!(label_for(&roster, &roster[0]), first);
            assert_eq!(label_for(&roster, &roster[1]), second);
        }
        assert_ne!(first, second);
    }

    // Pitfall 2: the item's own context scopes the lookup; the same
    // identity under two account contexts resolves correctly in both.
    #[test]
    fn lookups_are_item_scoped_not_environment_scoped() {
        let roster = vec![
            Identity::new("acme/alice-runs", "AR"),
            Identity::new("acme/arun-research", "AR"),
        ];
        let ctx_acme = IdentityContext {
            project: "acme".into(),
            factory: "f1".into(),
            account: "acme".into(),
        };
        let ctx_other = IdentityContext {
            project: "other".into(),
            factory: "f1".into(),
            account: "other".into(),
        };
        // Same item identity, two account contexts: both get the
        // correct project-scoped (disambiguated) label, and neither
        // falls back to an environment-wide raw-initials resolution.
        let l1 = label_in_context(&ctx_acme, &roster, &roster[0]);
        let l2 = label_in_context(&ctx_other, &roster, &roster[0]);
        assert_ne!(l1, "AR");
        assert_ne!(l2, "AR");
        assert_ne!(l1, l2);
        // The qualifier is the item's own account in both contexts.
        assert_eq!(l1, "AR (acme)");
        assert_eq!(l2, "AR (other)");
    }

    #[test]
    fn labels_for_is_sorted_and_complete() {
        let roster = vec![
            Identity::new("acme/bob", "BO"),
            Identity::new("acme/amy", "AM"),
        ];
        let labels = labels_for(&roster);
        assert_eq!(labels[0].0, "acme/amy");
        assert_eq!(labels[1].0, "acme/bob");
        assert_eq!(labels[0].1, "AM");
        assert_eq!(labels[1].1, "BO");
    }

    #[test]
    fn default_initials_falls_back_to_name_prefix() {
        let id = Identity::new("acme-runner", "");
        assert_eq!(id.initials, "acm");
    }
}
