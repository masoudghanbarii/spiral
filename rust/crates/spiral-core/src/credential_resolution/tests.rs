//! Acceptance tests for the credential resolution contract
//! (issue #357): the priority order, the first-match-wins rule, and
//! the non-sensitive identifier discipline. Pure: the module never
//! touches the store, the environment, or the clock, so the tests are
//! inline values only.

use super::*;

fn resolved_at() -> String {
    "2026-06-01T00:00:00Z".to_string()
}

#[test]
fn resolve_returns_the_first_matching_candidate() {
    let candidates = vec![
        CredentialCandidate::RunOverride {
            identifier: "github-api".into(),
        },
        CredentialCandidate::SavedSecret {
            identifier: "secret-42".into(),
        },
        CredentialCandidate::EnvironmentDefault {
            identifier: "ambient".into(),
        },
    ];
    let resolution = resolve(&candidates, &resolved_at()).expect("a candidate matched");
    assert_eq!(resolution.source_kind, CredentialSourceKind::RunOverride);
    assert_eq!(resolution.identifier, "github-api");
}

#[test]
fn no_later_source_overrides_an_earlier_match() {
    // The contract's core rule: the first match wins, and every later
    // candidate is never consulted. A run that binds its own credential
    // keeps it even when a saved secret and the ambient default both
    // exist.
    let candidates = vec![
        CredentialCandidate::RunOverride {
            identifier: "github-api".into(),
        },
        CredentialCandidate::SavedSecret {
            identifier: "secret-42".into(),
        },
        CredentialCandidate::ConnectedAccount {
            identifier: "acct-7".into(),
        },
        CredentialCandidate::EnvironmentDefault {
            identifier: "ambient".into(),
        },
    ];
    let resolution = resolve(&candidates, &resolved_at()).expect("a candidate matched");
    assert_eq!(resolution.source_kind, CredentialSourceKind::RunOverride);
    assert_eq!(resolution.identifier, "github-api");
    // Dropping the run's binding hands the win to the next source, and
    // dropping further sources walks the order — each drop re-resolves
    // to the next kind, never back to an earlier one.
    let without_override = &candidates[1..];
    let resolution = resolve(without_override, &resolved_at()).expect("a candidate matched");
    assert_eq!(resolution.source_kind, CredentialSourceKind::SavedSecret);
    let without_secret = &candidates[2..];
    let resolution = resolve(without_secret, &resolved_at()).expect("a candidate matched");
    assert_eq!(
        resolution.source_kind,
        CredentialSourceKind::ConnectedAccount
    );
    let only_default = &candidates[3..];
    let resolution = resolve(only_default, &resolved_at()).expect("a candidate matched");
    assert_eq!(
        resolution.source_kind,
        CredentialSourceKind::EnvironmentDefault
    );
}

#[test]
fn resolve_returns_none_when_no_candidate_matches() {
    // No candidate at all: the run has no credential. The gating path
    // refuses before a run starts; the module only reports the state.
    assert!(resolve(&[], &resolved_at()).is_none());
}

#[test]
fn the_resolution_carries_a_non_sensitive_identifier_only() {
    // The identifier is the candidate's name — the span, the API, and
    // the dashboard carry it, so it must never be the secret value.
    let candidates = vec![CredentialCandidate::SavedSecret {
        identifier: "secret-42".into(),
    }];
    let resolution = resolve(&candidates, &resolved_at()).expect("a candidate matched");
    assert_eq!(resolution.identifier, "secret-42");
    // The describe() form carries the kind and the identifier only.
    assert_eq!(resolution.describe(), "saved_secret:secret-42");
}

#[test]
fn the_source_kind_serialises_to_its_stable_wire_form() {
    // The wire spelling the span, the API, and the dashboard carry.
    assert_eq!(
        serde_json::to_string(&CredentialSourceKind::RunOverride).unwrap(),
        "\"run_override\""
    );
    assert_eq!(
        serde_json::to_string(&CredentialSourceKind::SavedSecret).unwrap(),
        "\"saved_secret\""
    );
    assert_eq!(
        serde_json::to_string(&CredentialSourceKind::ConnectedAccount).unwrap(),
        "\"connected_account\""
    );
    assert_eq!(
        serde_json::to_string(&CredentialSourceKind::EnvironmentDefault).unwrap(),
        "\"environment_default\""
    );
    // And back.
    assert_eq!(
        CredentialSourceKind::parse("saved_secret"),
        Some(CredentialSourceKind::SavedSecret)
    );
    assert_eq!(CredentialSourceKind::parse("nope"), None);
}

#[test]
fn the_resolution_serialises_with_its_identifier_and_instant() {
    let candidates = vec![CredentialCandidate::EnvironmentDefault {
        identifier: "ambient".into(),
    }];
    let resolution = resolve(&candidates, &resolved_at()).expect("a candidate matched");
    let value = serde_json::to_value(&resolution).expect("the resolution serialises");
    assert_eq!(value["source_kind"], "environment_default");
    assert_eq!(value["identifier"], "ambient");
    assert_eq!(value["resolved_at"], "2026-06-01T00:00:00Z");
}
