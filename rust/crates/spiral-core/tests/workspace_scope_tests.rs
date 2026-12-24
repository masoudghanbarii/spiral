//! Workspace-scoped isolation tests (issue #146): sibling isolation, retry
//! containment, per-run provenance, and the merge confidence gate. Pure —
//! no I/O, deterministic.

use serde_json::json;
use spiral_core::workspace_scope::{PrincipalOwner, ScopeRegistry, ScopeState};
use spiral_core::{review, span};

const ITEM: &str = "masoudghanbarii/spiral#146";

fn sp(ts: &str, kind: &str, attrs: serde_json::Value) -> span::Span {
    span::Span::new(
        spiral_core::span::span_id("daemon", &format!("{ts}:{kind}")),
        ts.into(),
        Some(ITEM.parse().expect("ref")),
        Some(11),
        spiral_core::span::Stage::Run,
        kind,
        "daemon",
        "3fa9c1e2b7d0",
        attrs.as_object().cloned().unwrap_or_default(),
    )
}

// ── sibling isolation (pitfall 1) ────────────────────────────────────────

/// Two concurrent runs; one's teardown must NOT touch the other — a
/// failed run cannot leak state into its sibling.
#[test]
fn teardown_of_one_scope_leaves_its_sibling_active() {
    let mut reg = ScopeRegistry::new();
    let a = reg
        .acquire(
            &ITEM.parse().expect("ref"),
            1,
            "2026-12-14T07:00:00Z",
            Some("m1"),
            None,
        )
        .expect("acquires")
        .id
        .clone();
    let b = reg
        .acquire(
            &ITEM.parse().expect("ref"),
            2,
            "2026-12-14T07:01:00Z",
            Some("m2"),
            None,
        )
        .expect("acquires")
        .id
        .clone();

    reg.teardown(&a).expect("tears down");
    assert_eq!(reg.get(&a).expect("a").state, ScopeState::TornDown);
    assert_eq!(
        reg.get(&b).expect("b").state,
        ScopeState::Active,
        "sibling unaffected"
    );
    assert_ne!(a, b, "scopes are unique");
}

// ── retry containment (pitfall 2) ────────────────────────────────────────

/// A retry after a focused fix must get a FRESH scope; the failed attempt's
/// scope must be torn down first — an unterminated parent refuses the
/// retry, a completed parent lets it through and the fresh scope knows its
/// parent for traceability.
#[test]
fn retry_gets_a_fresh_scope_and_refuses_while_the_parent_lives() {
    let mut reg = ScopeRegistry::new();
    let parent = reg
        .acquire(
            &ITEM.parse().expect("ref"),
            1,
            "2026-12-14T07:00:00Z",
            Some("m1"),
            None,
        )
        .expect("acquires")
        .id
        .clone();

    // Retry while the parent still holds an active scope: refused.
    assert!(reg
        .acquire(
            &ITEM.parse().expect("ref"),
            2,
            "2026-12-14T07:30:00Z",
            Some("m1"),
            Some(1)
        )
        .is_err());

    // The focused fix lands, the failed attempt tears down, the retry
    // acquires a fresh scope (uniquely different) that carries the parent.
    reg.teardown(&parent).expect("tears down");
    let retry = reg
        .acquire(
            &ITEM.parse().expect("ref"),
            2,
            "2026-12-14T07:31:00Z",
            Some("m1"),
            Some(1),
        )
        .expect("the retry acquires")
        .clone();
    assert_ne!(parent, retry.id);
    assert_eq!(retry.parent_run, Some(1));
    assert_eq!(retry.state, ScopeState::Active);
    assert_eq!(
        reg.get(&parent).expect("parent").state,
        ScopeState::TornDown
    );
}

// ── per-run provenance (pitfall 3) ───────────────────────────────────────

/// The scope records which model was intended, which actually executed,
/// and whether a fallback moved it — populated from the chain walk.
#[test]
fn provenance_records_intended_executed_and_fallback_reason() {
    let mut reg = ScopeRegistry::new();
    reg.acquire(
        &ITEM.parse().expect("ref"),
        1,
        "2026-12-14T07:00:00Z",
        Some("alpha"),
        None,
    )
    .expect("acquires");
    let id = "scope/run-1-1".to_string();

    // The chain stayed on the intended model: no fallback reason.
    reg.record_execution(&id, "alpha", None).expect("records");
    let scope = reg.get(&id).expect("scope");
    assert_eq!(scope.model_intended.as_deref(), Some("alpha"));
    assert_eq!(scope.model_executed.as_deref(), Some("alpha"));
    assert_eq!(scope.fallback_reason, None);

    // The chain moved to the fallback: both models plus the reason ride.
    reg.acquire(
        &ITEM.parse().expect("ref"),
        2,
        "2026-12-14T08:00:00Z",
        Some("alpha"),
        None,
    )
    .expect("acquires");
    let id2 = "scope/run-2-2";
    reg.record_execution(id2, "beta", Some("alpha exit 124"))
        .expect("records");
    let scope2 = reg.get(id2).expect("scope");
    assert_eq!(scope2.model_executed.as_deref(), Some("beta"));
    assert_eq!(scope2.fallback_reason.as_deref(), Some("alpha exit 124"));
}

// ── merge confidence (pitfall 4) ─────────────────────────────────────────

/// The merge gate blocks when the pull request's head diverged from the
/// commit that passed verification — unreviewed output cannot land.
#[test]
fn merge_confidence_blocks_a_diverged_head() {
    let spans = vec![
        sp("2026-12-11T09:00:00Z", "queued", json!({})),
        sp(
            "2026-12-11T09:01:00Z",
            "pr_opened",
            json!({"pr": 91, "sha": "verified1"}),
        ),
        sp(
            "2026-12-11T10:00:00Z",
            "ci_completed",
            json!({"pr": 91, "sha": "verified1", "conclusion": "success"}),
        ),
    ];

    // The head matches the verified sha: the gate passes through to the
    // review rules (empty rules here → no additional verdict gate fires).
    let allow = review::merge_verdict_checked(&spans, None, Some("verified1"), Some("verified1"));
    assert_eq!(allow, review::Verdict::Allow);

    // The head DIVERGED (a post-CI push): blocked with the merge gate.
    let blocked = review::merge_verdict_checked(&spans, None, Some("verified1"), Some("stalepush"));
    assert_eq!(
        blocked,
        review::Verdict::Block(review::BlockReason::CommitDiverged)
    );

    // No sha on the feed: the confidence check skips (fail-open), the
    // review rules still govern.
    let no_sha = review::merge_verdict_checked(&spans, None, None, None);
    assert_eq!(no_sha, review::Verdict::Allow);
}

/// The diverged-commit reason serialises for the spans and the board.
#[test]
fn commit_diverged_reason_serialises() {
    assert_eq!(
        review::BlockReason::CommitDiverged.as_str(),
        "merge_commit_diverged"
    );
}

// ── per-user principal isolation (issue #1818) ─────────────────────────────

/// Two runs by different principals; each scope belongs to its own
/// principal. `check_principal` enforces the boundary.
#[test]
fn per_user_scope_isolation() {
    let mut reg = ScopeRegistry::new();
    let item = ITEM.parse::<span::ItemRef>().unwrap();

    // Alice acquires a scope.
    {
        let alice_scope = reg
            .acquire_for_principal(
                &item,
                1,
                "2026-12-14T07:00:00Z",
                Some("m1"),
                None,
                &PrincipalOwner {
                    principal: "alice".into(),
                    workspace_root: "/home/alice/workspaces".into(),
                },
            )
            .expect("alice acquires");
        assert_eq!(alice_scope.principal.as_deref(), Some("alice"));
        assert_eq!(
            alice_scope.workspace_root.as_deref(),
            Some("/home/alice/workspaces")
        );
    }

    // Bob acquires a scope.
    {
        let bob_scope = reg
            .acquire_for_principal(
                &item,
                2,
                "2026-12-14T08:00:00Z",
                Some("m1"),
                None,
                &PrincipalOwner {
                    principal: "bob".into(),
                    workspace_root: "/home/bob/workspaces".into(),
                },
            )
            .expect("bob acquires");
        assert_eq!(bob_scope.principal.as_deref(), Some("bob"));
    }

    // Alice's scope is accessible to Alice.
    let alice_id = "scope/run-1-1";
    assert!(reg.check_principal(alice_id, "alice").is_ok());
    // Bob cannot access Alice's scope.
    assert!(reg.check_principal(alice_id, "bob").is_err());
    // Bob's scope is accessible to Bob.
    let bob_id = "scope/run-2-2";
    assert!(reg.check_principal(bob_id, "bob").is_ok());
    // Alice cannot access Bob's scope.
    assert!(reg.check_principal(bob_id, "alice").is_err());

    // scopes_for_principal returns only the right scopes.
    let alice_scopes = reg.scopes_for_principal("alice");
    assert_eq!(alice_scopes.len(), 1);
    let bob_scopes = reg.scopes_for_principal("bob");
    assert_eq!(bob_scopes.len(), 1);
}

/// A legacy scope (no principal) is accessible to any principal — the
/// unattributed-scope fallback.
#[test]
fn legacy_scope_no_principal_accessible() {
    let mut reg = ScopeRegistry::new();
    let item = ITEM.parse::<span::ItemRef>().unwrap();

    let scope_id = {
        let scope = reg
            .acquire(&item, 3, "2026-12-14T09:00:00Z", None, None)
            .expect("acquires");
        assert!(scope.principal.is_none());
        scope.id.clone()
    };

    // Any principal can access a scope with no principal.
    assert!(reg.check_principal(&scope_id, "alice").is_ok());
    assert!(reg.check_principal(&scope_id, "bob").is_ok());
}

/// Per-user workspace root confinement: the scope's workspace_root is
/// recorded and readable.
#[test]
fn per_user_workspace_root_recorded() {
    let mut reg = ScopeRegistry::new();
    let item = ITEM.parse::<span::ItemRef>().unwrap();

    let root = {
        let scope = reg
            .acquire_for_principal(
                &item,
                4,
                "2026-12-14T10:00:00Z",
                None,
                None,
                &PrincipalOwner {
                    principal: "carol".into(),
                    workspace_root: "/srv/spiral/users/carol".into(),
                },
            )
            .expect("acquires");
        scope.workspace_root.clone()
    };

    assert_eq!(root.as_deref(), Some("/srv/spiral/users/carol"));
}
