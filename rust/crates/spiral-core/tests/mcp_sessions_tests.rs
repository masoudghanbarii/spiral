//! Regression tests for session-tree MCP credential ownership (issue
//! #4659), pure registry and resolver layer.

use spiral_core::mcp_sessions::{
    CredentialRegistration, RefusalKind, RevokeOutcome, SessionRecord, SessionRegistry,
    ToolCallSpec, WalkBudget,
};
use spiral_core::span::ItemRef;
use std::cell::Cell;

fn item(issue: u64) -> ItemRef {
    ItemRef::parse(&format!("acme/spiral#{issue}")).unwrap()
}

fn session(id: &str, parent: Option<&str>, issue: u64, dir: &str) -> SessionRecord {
    SessionRecord {
        id: id.to_string(),
        parent: parent.map(str::to_string),
        working_dir: dir.to_string(),
        item: item(issue),
        run: Some(issue),
    }
}

fn cred(
    owner: &str,
    credential_id: &str,
    server_id: &str,
    tools: &[&str],
) -> CredentialRegistration {
    CredentialRegistration {
        credential_id: credential_id.to_string(),
        server_id: server_id.to_string(),
        owner_session: owner.to_string(),
        tools: tools.iter().map(|s| s.to_string()).collect(),
    }
}

fn clock() -> u64 {
    1_000
}

#[test]
fn shared_directory_siblings_are_foreign_even_under_a_common_root() {
    let mut reg = SessionRegistry::new();
    reg.session_created(session("root", None, 9000, "/shared/dir"));
    reg.session_created(session("A", Some("root"), 9001, "/shared/dir"));
    reg.session_created(session("B", Some("root"), 9002, "/shared/dir"));
    reg.session_created(session("A2", Some("A"), 9003, "/shared/dir"));
    reg.session_created(session("B2", Some("B"), 9004, "/shared/dir"));

    reg.register_credential(cred("A", "cred-a", "srv-a", &["tool_a"]))
        .unwrap();
    reg.register_credential(cred("B", "cred-b", "srv-b", &["tool_b"]))
        .unwrap();
    reg.register_credential(cred("root", "cred-root", "srv-root", &["tool_root"]))
        .unwrap();

    let mut now = clock;
    // Owner and its descendants can invoke.
    let ok = reg
        .authorize(Some("A"), "tool_a", &WalkBudget::default(), &mut now)
        .unwrap();
    assert_eq!(ok.credential_id, "cred-a");
    assert_eq!(ok.caller_session, "A");
    assert!(reg
        .authorize(Some("A2"), "tool_a", &WalkBudget::default(), &mut now)
        .is_ok());

    // Tree siblings in the same directory (even sharing parent "root")
    // cannot invoke each other's credential.
    for (caller, target, tool, expected_item) in [
        ("B", "A", "tool_a", item(9002)),
        ("B2", "A", "tool_a", item(9004)),
        ("A", "B", "tool_b", item(9001)),
        ("A2", "B", "tool_b", item(9003)),
    ] {
        let refusal = reg
            .authorize(Some(caller), tool, &WalkBudget::default(), &mut now)
            .expect_err("sibling must be refused");
        assert_eq!(
            refusal.kind,
            RefusalKind::ForeignSession,
            "{caller} -> {target}"
        );
        assert_eq!(refusal.session_id.as_deref(), Some(caller));
        assert_eq!(refusal.owner_session.as_deref(), Some(target));
        assert_eq!(refusal.item, Some(expected_item));
    }

    // An ancestor of the owner is not inside the owner's subtree.
    let up = reg
        .authorize(Some("root"), "tool_a", &WalkBudget::default(), &mut now)
        .expect_err("ancestor is outside descendant's owning subtree");
    assert_eq!(up.kind, RefusalKind::ForeignSession);

    // Discovery lists all servers, while callable_tools excludes
    // sibling-owned tools.
    assert_eq!(reg.servers().len(), 3);
    assert_eq!(
        reg.callable_tools(Some("B"), &WalkBudget::default(), &mut now),
        vec!["tool_b".to_string(), "tool_root".to_string()]
    );
}

#[test]
fn missing_unknown_and_foreign_session_refusals_are_distinct() {
    let mut reg = SessionRegistry::new();
    reg.session_created(session("A", None, 1, "/d"));
    reg.register_credential(cred("A", "cred-a", "srv-a", &["tool_a"]))
        .unwrap();
    let mut now = clock;

    for missing in [None, Some(""), Some("   ")] {
        let r = reg
            .authorize(missing, "tool_a", &WalkBudget::default(), &mut now)
            .expect_err("missing session id must be refused");
        assert_eq!(r.kind, RefusalKind::MissingSessionId);
    }
    let unknown = reg
        .authorize(
            Some("never-created"),
            "tool_a",
            &WalkBudget::default(),
            &mut now,
        )
        .expect_err("unknown session refused");
    assert_eq!(unknown.kind, RefusalKind::UnknownSession);

    reg.session_created(session("B", None, 2, "/d"));
    let foreign = reg
        .authorize(Some("B"), "tool_a", &WalkBudget::default(), &mut now)
        .expect_err("foreign session refused");
    assert_eq!(foreign.kind, RefusalKind::ForeignSession);
    assert_ne!(RefusalKind::MissingSessionId, RefusalKind::UnknownSession);
    assert_ne!(RefusalKind::UnknownSession, RefusalKind::ForeignSession);
}

#[test]
fn descendant_before_creation_event_is_refused_fail_closed_until_event_arrives() {
    let mut reg = SessionRegistry::new();
    reg.session_created(session("A", None, 1, "/shared"));
    reg.register_credential(cred("A", "cred-a", "srv-a", &["tool_a"]))
        .unwrap();
    let budget = WalkBudget::default();

    // Descendant "C" has not had its creation event processed yet: the
    // deliberate policy is fail-closed (UnknownSession), never allowed
    // by shared directory or missing parent link.
    let before = reg
        .authorize(Some("C"), "tool_a", &budget, &mut clock)
        .expect_err("pre-creation call must fail closed");
    assert_eq!(before.kind, RefusalKind::UnknownSession);
    assert_eq!(before.session_id.as_deref(), Some("C"));

    // Once the explicit creation event with parent link arrives, the
    // same descendant is inside A's tree and authorized.
    reg.session_created(session("C", Some("A"), 3, "/shared"));
    assert!(reg
        .authorize(Some("C"), "tool_a", &budget, &mut clock)
        .is_ok());
}

#[test]
fn cyclic_parent_chains_terminate_and_are_refused() {
    let mut reg = SessionRegistry::new();
    reg.session_created(session("O", None, 1, "/d"));
    reg.session_created(session("X", None, 2, "/d"));
    reg.session_created(session("Y", Some("X"), 3, "/d"));
    reg.session_created(session("S", None, 4, "/d"));
    reg.register_credential(cred("O", "cred-o", "srv-o", &["tool_o"]))
        .unwrap();

    // Two-node cycle containing the owner itself: still refused,
    // because the whole chain is validated before comparing ownership.
    reg.session_created(session("A", Some("B"), 5, "/d"));
    reg.session_created(session("B", Some("A"), 6, "/d"));
    reg.register_credential(cred("A", "cred-a", "srv-a", &["tool_a"]))
        .unwrap();
    let r1 = reg
        .authorize(Some("A"), "tool_a", &WalkBudget::default(), &mut clock)
        .expect_err("owner inside a cycle must still be refused");
    assert_eq!(r1.kind, RefusalKind::ParentCycle);

    // Cycle outside owner: X <-> Y, calling O's tool from X.
    reg.set_parent("X", Some("Y".to_string()));
    let r2 = reg
        .authorize(Some("X"), "tool_o", &WalkBudget::default(), &mut clock)
        .expect_err("cycle to root must be refused");
    assert_eq!(r2.kind, RefusalKind::ParentCycle);

    // Self-loop.
    assert!(reg.set_parent("S", Some("S".to_string())));
    let r3 = reg
        .authorize(Some("S"), "tool_o", &WalkBudget::default(), &mut clock)
        .expect_err("self loop refused");
    assert_eq!(r3.kind, RefusalKind::ParentCycle);
}

#[test]
fn ancestry_walk_times_out_and_respects_depth_bound_even_with_stalled_clock() {
    let mut reg = SessionRegistry::new();
    reg.session_created(session("root", None, 1, "/d"));
    let mut prev = "root".to_string();
    for i in 0..50 {
        let id = format!("s{i}");
        reg.session_created(session(&id, Some(&prev), 10 + i, "/d"));
        prev = id;
    }
    let last = prev;
    reg.register_credential(cred("root", "cred-r", "srv-r", &["tool_r"]))
        .unwrap();

    // Fake monotonic clock advances 4 ms on every read: timeout_ms=10
    // trips after a handful of hops without walking all 50 links and
    // without sleeping.
    let ticks = Cell::new(0u64);
    let mut fake_now = || {
        let v = ticks.get();
        ticks.set(v + 4);
        v
    };
    let budget = WalkBudget {
        max_depth: 1_000,
        timeout_ms: 10,
    };
    let refusal = reg
        .authorize(Some(&last), "tool_r", &budget, &mut fake_now)
        .expect_err("stalled/slow parent resolution must time out");
    assert_eq!(refusal.kind, RefusalKind::ResolutionTimeout);
    assert!(
        ticks.get() < 40,
        "walk stopped early: {} ticks",
        ticks.get()
    );

    // Frozen clock that never advances: depth bound still terminates.
    let mut frozen = || 0u64;
    let shallow = WalkBudget {
        max_depth: 5,
        timeout_ms: 1_000_000,
    };
    assert!(reg.ancestry(&last, &shallow, &mut frozen).is_err());
    let refusal2 = reg
        .authorize(Some(&last), "tool_r", &shallow, &mut frozen)
        .expect_err("depth bound refused");
    assert_eq!(refusal2.kind, RefusalKind::AncestryTooDeep);
}

#[test]
fn delayed_revocation_cannot_remove_newer_binding_of_same_credential() {
    let mut reg = SessionRegistry::new();
    reg.session_created(session("A", None, 1, "/d"));
    reg.session_created(session("B", None, 2, "/d"));
    let t1 = reg
        .register_credential(cred("A", "cred-x", "srv-x", &["tool_x"]))
        .unwrap();

    // Re-register the same credential to a different owner.
    let t2 = reg
        .register_credential(cred("B", "cred-x", "srv-x", &["tool_x"]))
        .unwrap();
    assert!(t2.binding_id > t1.binding_id);
    assert!(t2.seq > t1.seq);

    // Delayed revocation carrying t1's identity must be a no-op.
    assert_eq!(reg.revoke_credential(&t1), RevokeOutcome::Stale);
    let ok = reg
        .authorize(Some("B"), "tool_x", &WalkBudget::default(), &mut clock)
        .expect("newer binding still live");
    assert_eq!(ok.binding_id, t2.binding_id);
    assert_eq!(ok.owner_session, "B");
    // Old owner A is now foreign to the rebound credential.
    let a_now = reg
        .authorize(Some("A"), "tool_x", &WalkBudget::default(), &mut clock)
        .expect_err("A no longer owns cred-x");
    assert_eq!(a_now.kind, RefusalKind::ForeignSession);

    // Revoking with the current token still works.
    assert_eq!(reg.revoke_credential(&t2), RevokeOutcome::Revoked);
    assert!(reg.tool_binding("tool_x").is_none());
    assert_eq!(reg.revoke_credential(&t1), RevokeOutcome::Stale);
}

#[test]
fn batch_authorizes_every_element_not_just_the_first() {
    let mut reg = SessionRegistry::new();
    for (i, id) in ["A", "B", "C"].iter().enumerate() {
        reg.session_created(session(id, None, 100 + i as u64, "/shared"));
    }
    reg.register_credential(cred("A", "cred-a", "srv-a", &["tool_a"]))
        .unwrap();
    reg.register_credential(cred("B", "cred-b", "srv-b", &["tool_b"]))
        .unwrap();
    reg.register_credential(cred("C", "cred-c", "srv-c", &["tool_c"]))
        .unwrap();

    // First element authorized for A, second belongs to sibling B.
    let mixed = vec![
        ToolCallSpec::new(Some("A"), "tool_a"),
        ToolCallSpec::new(Some("A"), "tool_b"),
    ];
    let refusals = reg
        .authorize_batch(&mixed, &WalkBudget::default(), &mut clock)
        .expect_err("second element must fail the batch");
    assert_eq!(refusals.len(), 1);
    assert_eq!(refusals[0].tool.as_deref(), Some("tool_b"));
    assert_eq!(refusals[0].kind, RefusalKind::ForeignSession);

    // Multiple unauthorized elements: every one gets its own decision.
    let both_bad = vec![
        ToolCallSpec::new(Some("A"), "tool_b"),
        ToolCallSpec::new(Some("A"), "tool_c"),
    ];
    let refusals2 = reg
        .authorize_batch(&both_bad, &WalkBudget::default(), &mut clock)
        .expect_err("both unauthorized");
    assert_eq!(refusals2.len(), 2);

    // Fully authorized batch passes.
    let good = vec![
        ToolCallSpec::new(Some("A"), "tool_a"),
        ToolCallSpec::new(Some("B"), "tool_b"),
    ];
    assert_eq!(
        reg.authorize_batch(&good, &WalkBudget::default(), &mut clock)
            .unwrap()
            .len(),
        2
    );
}
