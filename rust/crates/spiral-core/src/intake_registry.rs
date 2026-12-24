//! spiral_core::intake_registry — the single source of truth for intake
//! routing across pipeline definitions (issue #127). Three pieces:
//!
//! * the *event identity* — the delivery-independent key an incoming
//!   event claims under (`intake_event_key`): two pipeline definitions
//!   receive one GitHub webhook event with two different delivery GUIDs
//!   (one per relay), so the per-process dedupe gate never sees them as
//!   one, and a cross-definition claim needs an identifier the webhook
//!   body itself fixes;
//! * the *registry* — the `event key → claiming definition` map,
//!   append-only in spirit: the first record recorded for a key is the
//!   authority, and nothing a definition does later — re-declaring the
//!   claim, losing its routing, being removed — rewrites it or hands
//!   the event to another definition. The file side lives in
//!   `spiral_store::intake_claims` (ADR-0001 D2: the I/O there);
//! * the *overlap validation* — the pairwise check every pipeline
//!   definition load runs across all loaded definitions, warning when
//!   two of them route the same event source (`overlap_warnings`).
//!
//! Pure: takes data and returns data. No file, no clock, no process —
//! the caller brings the parsed event, the loaded routings and the
//! already-read claim records (ADR-0001 D2).

use crate::factory::{IntakeRouting, Target};
use crate::intake::WebhookEvent;
use crate::span::ItemRef;

// ---------------------------------------------------------------------------
// The event identity
// ---------------------------------------------------------------------------

/// The FNV-1a 64-bit offset basis (the empty hash).
const FNV1A_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
/// The FNV-1a 64-bit prime.
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// The delivery-independent identity of an incoming event, the key the
/// registry claims under (issue #127). The webhook body fixes it: the
/// work item (`owner/repo#issue`), the event type and the action — and,
/// for comments, the comment itself (its GitHub id, falling back to a
/// FNV-1a hash of the body when the payload carries no id), so one
/// comment claimed once stays claimed across every relay while a new
/// comment claims fresh. Every definition sees the same body, so every
/// definition derives the same key — the property the per-process
/// delivery GUID dedupe cannot give (each relay's GUID differs).
///
/// `None` when the payload names no work item: nothing is claimable
/// (and the registry is only ever consulted after the gates admitted
/// the event, which need the item).
///
/// The identity reads from the parts, so callers that hold the body as
/// a value, not a [`WebhookEvent`], derive the same key: the admission
/// ledger's key (issue #249) reads it from the queued job's payload.
pub fn intake_event_key(event: &WebhookEvent) -> Option<String> {
    event_key_parts(
        &event.item()?,
        &event.event,
        event.action()?,
        event.comment_id(),
        event.comment_body(),
    )
}

/// [`intake_event_key`] from the parts the webhook body fixes: the work
/// item, the event type and the action, with the comment's own
/// discriminator for comment events. The building block the event and
/// the queued-job paths share, so one event derives one key whichever
/// of the two holds it (issue #249).
pub fn event_key_parts(
    item: &ItemRef,
    event_type: &str,
    action: &str,
    comment_id: Option<u64>,
    comment_body: Option<&str>,
) -> Option<String> {
    if event_type == "issue_comment" {
        return Some(match comment_id {
            Some(id) => format!("{item}:issue_comment:{action}:comment:{id}"),
            None => {
                let body = comment_body.unwrap_or_default();
                format!(
                    "{item}:issue_comment:{action}:comment:{:016x}",
                    fnv1a_64(body.as_bytes())
                )
            }
        });
    }
    Some(format!("{item}:{event_type}:{action}"))
}

/// FNV-1a 64-bit over `bytes` (the same primitive
/// `crate::factory::factory_version` hashes the definition files with).
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV1A_OFFSET;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

// ---------------------------------------------------------------------------
// The registry
// ---------------------------------------------------------------------------

/// One claim record of the registry (issue #127): the event key and the
/// pipeline definition that claimed it first, with the claim's RFC 3339
/// UTC stamp. A claim is never rewritten nor reassigned — the append
/// the record comes from is the registry's only write.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IntakeClaim {
    /// The event key (`intake_event_key`).
    pub key: String,
    /// The claiming definition's identifier (the daemon of a checkout
    /// identifies as its canonical checkout root).
    #[serde(rename = "definition")]
    pub definition: String,
    /// The claim's RFC 3339 UTC stamp.
    pub ts: String,
}

/// The verdict of a claim attempt ([`IntakeRegistry::claim`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    /// No record held the key yet: the claim is new.
    Won,
    /// The key is already claimed — by any definition, ours or not:
    /// the first record for a key is the authority, and an event
    /// claimed once is never re-run by another definition.
    Held {
        /// The authoritative claimant of the key.
        definition: String,
    },
}

/// The in-memory registry: the claim records, in file order. The first
/// record for a key is the authority ([`IntakeRegistry::claimant`]);
/// later records for the same key (a racing writer's lost claim) are
/// auditable history, never a reassignment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntakeRegistry {
    claims: Vec<IntakeClaim>,
}

impl IntakeRegistry {
    /// The registry out of the records as read (file order preserved).
    pub fn from_claims(claims: Vec<IntakeClaim>) -> IntakeRegistry {
        IntakeRegistry { claims }
    }

    /// The claim records, in file order.
    pub fn claims(&self) -> &[IntakeClaim] {
        &self.claims
    }

    /// The authoritative claimant of a key: the first record that names
    /// it. `None` is an unclaimed event.
    pub fn claimant(&self, key: &str) -> Option<&str> {
        self.claims
            .iter()
            .find(|claim| claim.key == key)
            .map(|claim| claim.definition.as_str())
    }

    /// Claim `key` for `definition`. Won, the record is appended in
    /// memory (the caller's file append makes it durable); held, the
    /// registry is untouched and the authority rides the verdict.
    pub fn claim(&mut self, key: &str, definition: &str, ts: &str) -> ClaimOutcome {
        if let Some(claimant) = self.claimant(key) {
            return ClaimOutcome::Held {
                definition: claimant.to_string(),
            };
        }
        self.claims.push(IntakeClaim {
            key: key.to_string(),
            definition: definition.to_string(),
            ts: ts.to_string(),
        });
        ClaimOutcome::Won
    }
}

// ---------------------------------------------------------------------------
// The cross-definition overlap validation
// ---------------------------------------------------------------------------

/// One pipeline definition as the load-time validation sees it
/// (issue #127): a stable identifier, the `[[target]]` repositories it
/// watches, and its parsed `[intake_routing]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntakeDefinition {
    /// The definition's identifier (the canonical checkout root).
    pub id: String,
    /// The `[[target]]` repos, in file order.
    pub targets: Vec<String>,
    /// The definition's intake routing.
    pub routing: IntakeRouting,
}

impl IntakeDefinition {
    /// The repositories the definition is responsible for: the routing
    /// narrows the targets; an absent routing is the wildcard over all
    /// of them. A definition with neither contributes no repositories
    /// and no overlap.
    fn repos_of(&self) -> Vec<String> {
        if self.routing.repos.is_empty() {
            self.targets.clone()
        } else {
            self.routing.repos.clone()
        }
    }

    /// The label side, as the warnings name it: `(any label)` when the
    /// definition narrows no labels (it claims every issue event of the
    /// repo), the quoted labels otherwise.
    fn labels_of(&self) -> String {
        if self.routing.labels.is_empty() {
            "(any label)".to_string()
        } else {
            format!("labels {:?}", self.routing.labels)
        }
    }

    /// The comment side, as the warnings name it: `(any comment)` when
    /// the definition narrows no patterns.
    fn patterns_of(&self) -> String {
        if self.routing.comment_patterns.is_empty() {
            "(any comment)".to_string()
        } else {
            format!("patterns {:?}", self.routing.comment_patterns)
        }
    }
}

/// The load-time overlap validation (issue #127): pairwise across every
/// loaded pipeline definition, one warning per overlapping
/// (pair, repository) — sorted, deterministic, never silent. A repo two
/// definitions share only warns when the event sources actually
/// intersect: two label narrowings of disjoint labels are two disjoint
/// responsibilities, not a conflict.
///
/// Labels ride the issue events (and the issue of a comment), so their
/// sets overlap when one is empty (no narrowing, every issue event of
/// the repo is claimable) or they share a label. Comment patterns are
/// literal substrings, so their sets overlap when one is empty or a
/// pattern of one set is a substring of one of the other's — some body
/// then matches both.
pub fn overlap_warnings(definitions: &[IntakeDefinition]) -> Vec<String> {
    let mut warnings = Vec::new();
    for (i, first) in definitions.iter().enumerate() {
        for second in definitions.iter().skip(i + 1) {
            // Repositories both definitions are responsible for, sorted.
            let mut shared: Vec<String> = first
                .repos_of()
                .into_iter()
                .filter(|repo| second.repos_of().contains(repo))
                .collect();
            shared.sort();
            shared.dedup();
            for repo in shared {
                let mut reasons = Vec::new();
                if let Some(reason) = issue_overlap(first, second) {
                    reasons.push(reason);
                }
                if let Some(reason) = comment_overlap(first, second) {
                    reasons.push(reason);
                }
                if !reasons.is_empty() {
                    warnings.push(format!(
                        "intake overlap: {} and {} both route {repo} — {}",
                        first.id,
                        second.id,
                        reasons.join("; ")
                    ));
                }
            }
        }
    }
    warnings.sort();
    warnings
}

/// Whether the label declarations let one issue of the shared repo reach
/// both definitions: an unset label list claims every issue, so one
/// unset side admits the pair; two narrowed lists meet only on a
/// common label.
fn label_pair_admits(first: &IntakeDefinition, second: &IntakeDefinition) -> bool {
    let one = &first.routing.labels;
    let other = &second.routing.labels;
    one.is_empty() || other.is_empty() || one.iter().any(|label| other.contains(label))
}

/// Whether the pattern declarations let one comment body reach both
/// definitions: an unset pattern list claims every comment, two narrowed
/// lists meet only when a body can carry both (see [`contains`]).
fn pattern_pair_admits(first: &IntakeDefinition, second: &IntakeDefinition) -> bool {
    let one = &first.routing.comment_patterns;
    let other = &second.routing.comment_patterns;
    one.is_empty() || other.is_empty() || one.iter().any(|a| other.iter().any(|b| contains(a, b)))
}

/// The issue-event side of one pair's overlap over their shared repo:
/// `Some(reason)` when some issue event reaches both. The pair's label
/// gates must meet, and a non-empty pattern declaration unsatisfies
/// every issue event of that side (the missing comment body).
fn issue_overlap(first: &IntakeDefinition, second: &IntakeDefinition) -> Option<String> {
    if !first.routing.comment_patterns.is_empty() || !second.routing.comment_patterns.is_empty() {
        return None;
    }
    if !label_pair_admits(first, second) {
        return None;
    }
    Some(format!(
        "issue events ({}, {})",
        first.labels_of(),
        second.labels_of()
    ))
}

/// The comment-event side of one pair's overlap over their shared repo:
/// `Some(reason)` when some comment reaches both — the label gates meet
/// (the parent issue carries labels) and the pattern gates meet.
fn comment_overlap(first: &IntakeDefinition, second: &IntakeDefinition) -> Option<String> {
    if !label_pair_admits(first, second) || !pattern_pair_admits(first, second) {
        return None;
    }
    Some(format!(
        "comment events ({}, {})",
        first.patterns_of(),
        second.patterns_of()
    ))
}

/// Whether two literal comment patterns can match one body: identical,
/// or either a substring of the other.
fn contains(left: &str, right: &str) -> bool {
    left == right || left.contains(right) || right.contains(left)
}

// ---------------------------------------------------------------------------
// The definition-level routing errors
// ---------------------------------------------------------------------------

/// The routing-only validation [`crate::factory::validate`] folds in
/// (issue #127): the routing narrows what the factory watches — a
/// `repos` entry must be a `[[target]]`, a list never repeats an entry,
/// and no entry is empty. One message per problem, in field order.
pub fn routing_errors(routing: &IntakeRouting, targets: &[Target]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen_repos: Vec<String> = Vec::new();
    for repo in &routing.repos {
        if repo.trim().is_empty() {
            errors.push("factory.toml: intake_routing.repos holds an empty repo".into());
            continue;
        }
        if !targets.iter().any(|target| &target.repo == repo) {
            errors.push(format!(
                "factory.toml: intake_routing.repos entry {repo:?} is not a [[target]] repo"
            ));
        }
        if seen_repos.contains(repo) {
            errors.push(format!(
                "factory.toml: intake_routing.repos repeats the repo {repo:?}"
            ));
        }
        seen_repos.push(repo.clone());
    }
    let mut seen_labels: Vec<String> = Vec::new();
    for label in &routing.labels {
        if label.trim().is_empty() {
            errors.push("factory.toml: intake_routing.labels holds an empty label".into());
            continue;
        }
        if seen_labels.contains(label) {
            errors.push(format!(
                "factory.toml: intake_routing.labels repeats the label {label:?}"
            ));
        }
        seen_labels.push(label.clone());
    }
    let mut seen_patterns: Vec<String> = Vec::new();
    for pattern in &routing.comment_patterns {
        if pattern.trim().is_empty() {
            errors.push(
                "factory.toml: intake_routing.comment_patterns holds an empty pattern".into(),
            );
            continue;
        }
        if seen_patterns.contains(pattern) {
            errors.push(format!(
                "factory.toml: intake_routing.comment_patterns repeats the pattern {pattern:?}"
            ));
        }
        seen_patterns.push(pattern.clone());
    }
    errors
}

/// Whether an event is inside a routing's declaration — the conjunctive
/// narrowing of [`IntakeRouting`]: every declared list must match, an
/// empty list never narrows. A declared list a comment-event-only
/// payload cannot satisfy (a `comment_patterns` routing against an
/// `issues.*` event's missing comment body) is unsatisfiable, so the
/// event is outside the declaration; comments match on the literal
/// substring. The absent routing matches everything (the wildcard of
/// the pre-routing factories).
pub fn routing_matches(routing: &IntakeRouting, event: &WebhookEvent) -> bool {
    if routing.is_absent() {
        return true;
    }
    if !routing.repos.is_empty()
        && !event
            .repo()
            .is_some_and(|repo| routing.repos.iter().any(|want| want == repo))
    {
        return false;
    }
    if !routing.labels.is_empty()
        && !event
            .label_names()
            .iter()
            .any(|label| routing.labels.iter().any(|want| want == *label))
    {
        return false;
    }
    if !routing.comment_patterns.is_empty()
        && !event.comment_body().is_some_and(|body| {
            routing
                .comment_patterns
                .iter()
                .any(|pattern| body.contains(pattern))
        })
    {
        return false;
    }
    true
}
