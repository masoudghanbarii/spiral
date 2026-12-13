//! spiral_core::loop_guard — the webhook loop guard (issue #139).
//!
//! The daemon acts on webhook events, and every action it takes is
//! itself a webhook: the comment it posts, the status it sets. Without
//! a guard a single run can enqueue its own successor forever — an
//! unbounded chain that burns budget and floods the queue. The guard
//! sits at the webhook ingestion layer, before events reach the queue:
//!
//!   - the author's **stable identity** — a GitHub numeric account id,
//!     never the mutable display name — is compared against the agent's
//!     own account id and against the registered bot identities; the
//!     conservative default rejects every `Bot`-typed sender;
//!   - a **per-item run-count ceiling** bounds a runaway to at most
//!     `max_runs_per_item` enqueues per issue or pull request inside
//!     the count window, even when the identity checks are fooled;
//!   - a commit-bearing webhook's hash is **normalised** against the
//!     trace store's known commits before any comparison, so a short
//!     form never makes a known commit look unknown, and a hash no
//!     known commit explains is an `unmatched_webhook`, never a silent
//!     drop;
//!   - every rejection names its reason on a `loop_guard_rejection`
//!     span (the spans live in [`crate::intake`]).
//!
//! Pure: takes data and returns data — no I/O, no clock, no store
//! (ADR-0001 D2); the known-commit set and the ceilings arrive as
//! parameters.

use crate::factory::LoopGuardConfig;
use crate::intake::WebhookEvent;

/// Why the loop guard rejected an event (issue #139); `as_str` gives the
/// span-attribute spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardReason {
    /// The sender is the agent's own account — its numeric id matched
    /// the configured identity key, whatever display name the payload
    /// carries (a rename can never dodge the check, and a name clash
    /// can never fake it).
    AgentSelfIdentity,
    /// The sender is a registered bot identity, or a `Bot`-typed sender
    /// under the conservative default: automation's comments do not
    /// trigger runs.
    BotIdentity,
    /// The item's run-count ceiling is reached: at most
    /// `max_runs_per_item` enqueues per item within the count window.
    RunsPerItem,
}

impl GuardReason {
    /// The span-attribute spelling of the reason.
    pub fn as_str(&self) -> &'static str {
        match self {
            GuardReason::AgentSelfIdentity => "agent_self_identity",
            GuardReason::BotIdentity => "bot_identity",
            GuardReason::RunsPerItem => "runs_per_item",
        }
    }

    /// The intake pipeline's spelling of the reason (issue #139): the
    /// [`crate::intake::SkipReason`] the [`Admit`] verdict carries.
    pub fn as_skip(&self) -> crate::intake::SkipReason {
        match self {
            GuardReason::AgentSelfIdentity => crate::intake::SkipReason::AgentSelfIdentity,
            GuardReason::BotIdentity => crate::intake::SkipReason::BotIdentity,
            GuardReason::RunsPerItem => crate::intake::SkipReason::RunsPerItem,
        }
    }
}

/// The identity verdict of the loop guard (issue #139): `Some(reason)`
/// when the event's author must never trigger a run. Order matters —
/// the agent's own identity is judged first, so a self-matched account
/// that is also a registered bot rejects as the agent it is.
pub fn author_rejection(event: &WebhookEvent, guard: &LoopGuardConfig) -> Option<GuardReason> {
    let id = event.sender_id();
    let kind = event.sender_type();
    if guard.agent_account_id.is_some() && guard.agent_account_id == id {
        return Some(GuardReason::AgentSelfIdentity);
    }
    if guard.reject_bots && kind.is_some_and(|kind| kind.eq_ignore_ascii_case("bot")) {
        return Some(GuardReason::BotIdentity);
    }
    if id.is_some_and(|id| guard.bot_account_ids.contains(&id)) {
        return Some(GuardReason::BotIdentity);
    }
    None
}

/// The count-verdict of the loop guard (issue #139): `Some(Reason)` when
/// the item's enqueues inside the count window have reached the ceiling,
/// so this event would exceed it.
pub fn ceiling_rejection(runs_in_window: usize, guard: &LoopGuardConfig) -> Option<GuardReason> {
    if (runs_in_window as u64) >= guard.max_runs_per_item {
        return Some(GuardReason::RunsPerItem);
    }
    None
}

/// The commit hash a webhook payload carries, before normalisation
/// (issue #139) — [`normalize_commit_sha`]'s seed. The first
/// commit-shaped field the payload names.
pub fn webhook_commit_sha(event: &WebhookEvent) -> Option<&str> {
    event.commit_seed()
}

/// The trace store's known commits (issue #139): every 40-character hex
/// `sha` attribute the spans carry (`attrs["sha"]` — the merge and verify
/// evidence the store already holds, decide-time's exact-match currency).
/// Case-folded to lowercase so a payload's spelling and a span's never
/// disagree about case; anything shorter, longer or non-hex is not a
/// commit hash and takes no seat.
pub fn known_commit_shas(spans: &[crate::span::Span]) -> std::collections::BTreeSet<String> {
    spans
        .iter()
        .filter_map(|span| span.attrs.get("sha").and_then(serde_json::Value::as_str))
        .filter(|sha| {
            sha.len() == 40
                && sha.bytes().all(|byte| {
                    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte.to_ascii_lowercase())
                })
        })
        .map(|sha| sha.to_ascii_lowercase())
        .collect()
}

/// Normalise one commit hash against the store's known commits (issue
/// #139): lowercased, hex-only; a full 40-character hash is itself, and
/// a short form resolves to the *exactly one* known commit that starts
/// with it. A seed with zero or several prefix matches resolves to
/// nothing — a silent-lookup failure is turned into an explicit
/// `unmatched_webhook` instead of a false correlation. Anything that is
/// not hex (a SHA-512 digest, a truncated sha3, a random word) is
/// equally unmatched.
pub fn normalize_commit_sha(
    seed: &str,
    known: &std::collections::BTreeSet<String>,
) -> Option<String> {
    let seed = seed.trim().to_ascii_lowercase();
    if seed.is_empty() || seed.len() > 40 {
        return None;
    }
    if !seed
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    if seed.len() == 40 {
        return Some(seed);
    }
    let mut matches = known.iter().filter(|commit| commit.starts_with(&seed));
    let first = matches.next()?;
    (matches.next().is_none()).then(|| first.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The event fixture: a signed-through body of one webhook shape.
    fn event_of(body: serde_json::Value) -> WebhookEvent {
        WebhookEvent {
            event: "status".into(),
            delivery: "d-guard".into(),
            signature: None,
            body: Some(body),
        }
    }

    /// The payload's commit hash is found on every usual shape; an issue
    /// shape without a commit field carries none.
    #[test]
    fn commit_sha_walks_the_payload_shapes() {
        let top = event_of(json!({"sha": "abcde"}));
        assert_eq!(webhook_commit_sha(&top), Some("abcde"));
        let suite = event_of(json!({"check_suite": {"head_sha": "suite0000"}}));
        assert_eq!(webhook_commit_sha(&suite), Some("suite0000"));
        let pull = event_of(json!({"pull_request": {"head": {"sha": "head00000"}}}));
        assert_eq!(webhook_commit_sha(&pull), Some("head00000"));
        let comment = event_of(json!({"comment": {"commit_id": "cid000000"}}));
        assert_eq!(webhook_commit_sha(&comment), Some("cid000000"));
        let run = event_of(json!({"workflow_run": {"head_sha": "wfr000000"}}));
        assert_eq!(webhook_commit_sha(&run), Some("wfr000000"));
        let issue = event_of(json!({"issue": {"number": 1}, "action": "opened"}));
        assert_eq!(
            webhook_commit_sha(&issue),
            None,
            "an issue event correlates by item, not by commit"
        );
    }

    /// A short seed resolves to the one known full hash it prefixes;
    /// a 40-character seed (any case) is itself, lowercased.
    #[test]
    fn a_short_hash_resolves_to_the_known_full_hash() {
        let known = std::collections::BTreeSet::from([
            "e5c9ee7a0bea4cb4827a44d7bf2e2f0f9644c9d1".to_string(),
            "0f9644c9d1aaaaaaaaaaaaaaaaaaaaaaaaaaaaa0".to_string(),
        ]);
        assert_eq!(
            normalize_commit_sha("E5C9EE7", &known).as_deref(),
            Some("e5c9ee7a0bea4cb4827a44d7bf2e2f0f9644c9d1")
        );
        assert_eq!(
            normalize_commit_sha("E5C9EE7A0BEA4CB4827A44D7BF2E2F0F9644C9D1", &known).as_deref(),
            Some("e5c9ee7a0bea4cb4827a44d7bf2e2f0f9644c9d1"),
            "a full hash lowercases to itself"
        );
    }

    /// A seed no known commit prefixes — or one with several matches, or
    /// not hex at all — resolves to nothing: an explicit unmatched, the
    /// precondition of the warning path.
    #[test]
    fn an_unknown_or_ambiguous_or_non_hex_seed_resolves_to_none() {
        let known = std::collections::BTreeSet::from([
            "e5c9ee7a0bea4cb4827a44d7bf2e2f0f9644c9d1".to_string(),
            "e5c9ee7000aaaaaaaaaaaaaaaaaaaaaaaaaaaa01".to_string(),
        ]);
        assert_eq!(normalize_commit_sha("fff0000", &known), None);
        assert_eq!(
            normalize_commit_sha("e5c9ee7", &known),
            None,
            "two known commits share the prefix: no single answer"
        );
        assert_eq!(normalize_commit_sha("not a sha", &known), None);
        assert_eq!(normalize_commit_sha("", &known), None);
        assert_eq!(
            normalize_commit_sha(
                "e5c9ee7a0bea4cb4827a44d7bf2e2f0f9644c9d1extra-too-long",
                &known
            ),
            None
        );
    }

    /// The agent's own account rejects by its numeric id alone — a
    /// renamed agent, or an id that arrives under a display name the
    /// trusted list happens to spell differently, is still the agent
    /// (issue #139's rename trap).
    #[test]
    fn the_agents_own_account_id_rejects() {
        let guard = LoopGuardConfig {
            agent_account_id: Some(4242),
            ..LoopGuardConfig::default()
        };
        let own = event_of(json!({
            "action": "created",
            "sender": {"login": "old-name", "id": 4242, "type": "User"},
            "comment": {"body": "no marker, just a status note"}
        }));
        assert_eq!(
            author_rejection(&own, &guard),
            Some(GuardReason::AgentSelfIdentity)
        );
        assert_eq!(
            author_rejection(&own, &LoopGuardConfig::default()),
            None,
            "unconfigured identity rejects nothing"
        );
    }

    /// Under the conservative default a `Bot`-typed sender rejects, and
    /// so does any registered bot id — a different bot's comment never
    /// queues a run; a human the trusted list knows still passes.
    #[test]
    fn bot_identities_reject_under_the_default() {
        let guard = LoopGuardConfig {
            bot_account_ids: vec![777],
            ..LoopGuardConfig::default()
        };
        assert_eq!(
            author_rejection(
                &event_of(json!({"sender": {"login": "ci", "id": 9, "type": "Bot"}})),
                &guard
            ),
            Some(GuardReason::BotIdentity)
        );
        assert_eq!(
            author_rejection(
                &event_of(
                    json!({"sender": {"login": "other-automation", "id": 777, "type": "User"}})
                ),
                &guard
            ),
            Some(GuardReason::BotIdentity)
        );
        assert_eq!(
            author_rejection(
                &event_of(json!({"sender": {"login": "masoudghanbarii", "id": 1, "type": "User"}})),
                &guard
            ),
            None,
            "a human sender is not a bot"
        );
    }

    /// The self-identity check wins over the bot reading: the agent's
    /// own account rejects as the agent, whatever it is also registered
    /// as (issue #139).
    #[test]
    fn the_self_identity_check_wins() {
        let guard = LoopGuardConfig {
            agent_account_id: Some(4242),
            bot_account_ids: vec![4242],
            ..LoopGuardConfig::default()
        };
        assert_eq!(
            author_rejection(
                &event_of(json!({"sender": {"id": 4242, "type": "Bot"}})),
                &guard
            ),
            Some(GuardReason::AgentSelfIdentity)
        );
    }

    /// The count ceiling rejects the run that would exceed the count,
    /// never the ones below it (issue #139).
    #[test]
    fn the_ceiling_rejects_beyond_the_count() {
        let guard = LoopGuardConfig::default();
        assert_eq!(ceiling_rejection(0, &guard), None);
        assert_eq!(ceiling_rejection(2, &guard), None);
        assert_eq!(
            ceiling_rejection(3, &guard),
            Some(GuardReason::RunsPerItem),
            "the default ceiling is 3: the fourth run in the window is the one that exceeds"
        );
        assert_eq!(ceiling_rejection(9, &guard), Some(GuardReason::RunsPerItem));
    }

    /// The known-commit scan takes exactly the 40-character hex `sha`
    /// attributes the spans carry — the store's merge and verify
    /// evidence — lowercased; a 64-character context `sha` (the
    /// span-id currency), a short prefix or a non-hex value takes no
    /// seat (issue #139).
    #[test]
    fn the_known_commit_scan_takes_only_full_hex_shas() {
        let span_with = |id: &str, sha: &str| {
            let mut span = crate::span::Span::new(
                id.to_string(),
                "2026-12-12T01:02:03Z".to_string(),
                None,
                None,
                crate::span::Stage::Intake,
                "note",
                "test",
                "factory0",
                serde_json::Map::new(),
            );
            span.attrs.insert("sha".into(), json!(sha));
            span
        };
        let spans = vec![
            span_with("s1", "e5c9ee7a0bea4cb4827a44d7bf2e2f0f9644c9d1"),
            // A 64-character value is a context span's identity
            // currency, not a commit hash: excluded by design.
            span_with(
                "s2",
                "1111111111111111111111111111111111111111111111111111111111111111",
            ),
            // A short spelling and a non-hex value are not seat-holders.
            span_with("s3", "e5c9ee7"),
            span_with("s4", "zz-not-hex-at-all"),
            // A span with no sha at all.
            crate::span::Span::new(
                "s5".to_string(),
                "2026-12-12T01:02:03Z".to_string(),
                None,
                None,
                crate::span::Stage::Intake,
                "note",
                "test",
                "factory0",
                serde_json::Map::new(),
            ),
        ];
        // An uppercase full hash folds into the scan's lowercase currency.
        let mut spans = spans;
        let uppercase = span_with("s6", "E5C9EE7A0BEA4CB4827A44D7BF2E2F0F9644C9D1");
        spans.push(uppercase);
        let known = known_commit_shas(&spans);
        assert_eq!(known.len(), 1);
        assert!(known.contains("e5c9ee7a0bea4cb4827a44d7bf2e2f0f9644c9d1"));
        assert!(!known.contains("1111111111111111"), "64-hex never matches");
    }
}
