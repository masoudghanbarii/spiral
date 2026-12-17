//! spiral_core::credential_scopes — the credential door's contracts
//! (issue #288). Fakes only: the windows compare caller-supplied
//! instants (the module keeps no clock), the vault stays in memory,
//! and nothing here touches a filesystem, a process or a socket —
//! step 9's "no test writes a credential value to disk, no test passes
//! a credential as a command-line argument" holds by construction.

use std::collections::BTreeMap;

use spiral_core::credential_scopes::{
    credential_span, headers_after_redirect, is_credential_env_name, render_git_credential_answer,
    sanitize_environment, CredentialAction, CredentialBroker, CredentialId, CredentialScopes,
    CredentialSet, DoorError, GitCredentialRequest,
};
use spiral_core::factory::{validate, Factory, Invariants};
use spiral_core::span::{Span, Stage};

// Caller-supplied clocks: window ends are explicit, never measured.
const T0: &str = "2026-12-17T09:00:00Z";
const T30: &str = "2026-12-17T09:00:30Z";
const T45: &str = "2026-12-17T09:00:45Z";
const T60: &str = "2026-12-17T09:01:00Z";

fn scopes() -> CredentialScopes {
    let mut sets = BTreeMap::new();
    sets.insert(
        "agent_read".to_string(),
        CredentialSet {
            credentials: vec![CredentialId::RepoRead],
            hosts: vec!["github.com".to_string(), "api.github.com".to_string()],
        },
    );
    sets.insert(
        "agent_ship".to_string(),
        CredentialSet {
            credentials: vec![CredentialId::RepoRead, CredentialId::RepoPush],
            hosts: vec!["github.com".to_string()],
        },
    );
    let mut runs = BTreeMap::new();
    runs.insert("build".to_string(), "agent_read".to_string());
    runs.insert("release".to_string(), "agent_ship".to_string());
    CredentialScopes { runs, sets }
}

/// A broker whose vault holds a value for every credential the policy
/// names — values in memory only.
fn broker() -> CredentialBroker {
    let mut door = CredentialBroker::new(scopes());
    door.hold("agent_read", CredentialId::RepoRead, "read-token")
        .expect("the read value holds");
    door.hold("agent_ship", CredentialId::RepoRead, "ship-read")
        .expect("the ship value holds");
    door.hold("agent_ship", CredentialId::RepoPush, "push-token")
        .expect("the push value holds");
    door
}

// ------------------------------------------------- step 2: the broker

/// A grant dispenses the run's declared scope, keyed by set; a revoke
/// invalidates every grant for the run; and a later grant for the same
/// run is the explicit typed denial — never an empty credential.
#[test]
fn a_revoked_window_denies_the_late_grant_explicitly() {
    let mut door = broker();
    let grant = door.begin(7, "release", T0, T60).expect("the run scopes");
    assert_eq!(grant.set, "agent_ship");
    assert_eq!(grant.run, 7);
    assert!(grant.credentials.contains_key(&CredentialId::RepoPush));

    door.revoke(7, T30).expect("the revoke lands");

    let err = door
        .grant(7, "agent_ship", T45)
        .expect_err("the run's window is over");
    match &err {
        DoorError::ScopeEnded { run, why } => {
            assert_eq!(*run, 7);
            assert_eq!(*why, "revoked");
        }
        other => panic!("expected the explicit ScopeEnded denial, got {other:?}"),
    }
    // The denial is recorded — and no error message ever carries the
    // token value (issue #288: no credential in an error message).
    let trail = door.audit();
    assert!(trail.iter().any(|r| r.run == 7
        && r.set == "agent_ship"
        && r.action == CredentialAction::Deny
        && r.reason == "revoked"));
    assert!(!format!("{err}").contains("push-token"));
    assert!(!format!("{err:?}").contains("push-token"));
}

/// A set the run's declared scope does not include is refused: there
/// is no global token to fall back to (issue #288, the pitfall).
#[test]
fn a_grant_outside_the_declared_scope_is_refused_not_fallback() {
    let mut door = broker();
    door.begin(3, "build", T0, T60).expect("the run scopes");

    let err = door.grant(3, "agent_ship", T30).expect_err("undeclared");
    match &err {
        DoorError::NotDeclared { run, set } => {
            assert_eq!(*run, 3);
            assert_eq!(set, "agent_ship");
        }
        other => panic!("expected the NotDeclared denial, got {other:?}"),
    }
    assert!(door
        .audit()
        .iter()
        .any(|r| r.run == 3 && r.reason == "set_not_declared"));
}

/// The vault is keyed by set name, and a hold names an unknown set is
/// refused; a hold for a set slot replaces the value (a rotation).
#[test]
fn holds_land_in_memory_and_replace_by_slot() {
    let mut door = broker();
    let err = door
        .hold("ghost", CredentialId::RepoRead, "value")
        .expect_err("no such set");
    assert!(matches!(err, DoorError::UnknownSet(set) if set == "ghost"));

    door.hold("agent_read", CredentialId::RepoRead, "rotated-token")
        .expect("the rotation replaces the value");
    door.begin(1, "build", T0, T60).expect("the run scopes");
    assert_eq!(
        door.lookup(1, CredentialId::RepoRead, T30)
            .expect("the rotation dispenses"),
        "rotated-token"
    );
}

// --------------------------------------------- step 3: env sanitizer

/// The base environment's credential-bearing variables — GH_TOKEN,
/// GITHUB_TOKEN, API_SECRET, and the wider markers KEY/PASSWORD/
/// CREDENTIAL in any case — are stripped, then exactly the granted
/// set is injected.
#[test]
fn the_sanitizer_strips_the_parents_secrets_then_injects_only_the_scoped_set() {
    let mut base = BTreeMap::new();
    for (name, value) in [
        ("GH_TOKEN", "parent-gh"),
        ("GITHUB_TOKEN", "parent-github"),
        ("API_SECRET", "parent-api"),
        ("MY_COOL_PASSWORD", "parent-pw"),
        ("AWS_SECRET_ACCESS_KEY", "parent-aws"),
        ("SSH_CREDENTIALS", "parent-cred"),
        ("PATH", "/usr/bin"),
        ("HOME", "/home/u"),
    ] {
        base.insert(name.to_string(), value.to_string());
    }
    let mut door = broker();
    let grant = door.begin(2, "build", T0, T60).expect("the run scopes");

    let env = sanitize_environment(&base, &grant);
    // Only the scoped set is injected — under the namespaced pair.
    assert_eq!(
        env.get("SPIRAL_CRED_REPO_READ").map(String::as_str),
        Some("read-token")
    );
    assert!(
        !env.contains_key("SPIRAL_CRED_REPO_PUSH")
            && !env.contains_key("SPIRAL_CRED_API_WRITE"),
        "only the scoped set is injected"
    );
    // Every credential-bearing parent variable is gone; the ordinary
    // ones ride.
    assert!(!env.contains_key("GH_TOKEN"));
    assert!(!env.contains_key("GITHUB_TOKEN"));
    assert!(!env.contains_key("API_SECRET"));
    assert!(env.contains_key("PATH"));
    let leaked = env
        .keys()
        .filter(|name| is_credential_env_name(name) && !name.starts_with("SPIRAL_CRED_"))
        .count();
    assert_eq!(leaked, 0, "no credential-bearing name survives the strip");
}

/// An empty scope injects nothing and strips everything: the child
/// runs credential-free, never with the parent's global token.
#[test]
fn a_scope_without_a_push_grant_injects_neither_push_nor_a_global_token() {
    let mut base = BTreeMap::new();
    base.insert("GITHUB_TOKEN".to_string(), "parent-github".to_string());
    let mut door = broker();
    let grant = door.begin(4, "build", T0, T60).expect("the run scopes");

    let env = sanitize_environment(&base, &grant);
    assert!(!env.contains_key("GITHUB_TOKEN"));
    for (name, _value) in grant.env_pairs() {
        assert!(env.contains_key(&name), "{name} is granted");
    }
    let granteds: Vec<String> = grant.env_pairs().into_iter().map(|(n, _)| n).collect();
    assert_eq!(granteds, vec!["SPIRAL_CRED_REPO_READ".to_string()]);
}

// --------------------------------------- step 4: git credential helper

/// The helper answers the declared credential over the protocol
/// (stdin/stdout shapes, nothing on a command line or in git config)
/// and refuses a push credential request in a read-only context.
#[test]
fn the_git_helper_answers_the_declared_credential_and_refuses_the_rest() {
    let mut door = broker();
    door.begin(5, "build", T0, T60)
        .expect("the read-only run scopes");

    let request = GitCredentialRequest::parse(
        "protocol=https\nhost=github.com\npath=owner/repo.git\ndoor=repo_read\n\n",
    );
    let answer = door
        .git_credential_fill(5, &request, T30)
        .expect("repo_read is in scope");
    assert_eq!(answer.password, "read-token");
    assert_eq!(
        render_git_credential_answer(&answer),
        "username=spiral\npassword=read-token\n\n"
    );

    // read-only scope, push request → refused, nothing dispensed.
    let push = GitCredentialRequest::parse("host=github.com\ndoor=repo_push\n");
    let err = door
        .git_credential_fill(5, &push, T30)
        .expect_err("push is not in the read-only scope");
    match &err {
        DoorError::NotInScope { run, credential } => {
            assert_eq!(*run, 5);
            assert_eq!(credential, "repo_push");
        }
        other => panic!("expected the NotInScope refusal, got {other:?}"),
    }
    assert!(!format!("{err}").contains("push-token"));

    // The host is checked too: a fill aimed outside the allowlist is
    // refused, even for an in-scope credential.
    let offhost = GitCredentialRequest::parse("host=evil.example.net\ndoor=repo_read\n");
    let err = door
        .git_credential_fill(5, &offhost, T30)
        .expect_err("the host is not allowed");
    assert!(matches!(err, DoorError::HostNotAllowed { .. }));

    // A request with no door attribute dispenses nothing.
    let bare = GitCredentialRequest::parse("protocol=https\nhost=github.com\n\n");
    let err = door
        .git_credential_fill(5, &bare, T30)
        .expect_err("no door attribute");
    assert!(matches!(err, DoorError::Request(_)));

    // The refusals are recorded; none of the records carries a value.
    let trail = door.audit();
    assert!(trail.iter().any(|r| r.run == 5
        && r.action == CredentialAction::Deny
        && r.reason == "host_not_allowed"));
    assert!(trail.iter().any(|r| r.run == 5
        && r.action == CredentialAction::Deny
        && r.reason == "credential_not_in_scope"));
    for record in trail {
        assert!(!format!("{record:?}").contains("token"));
    }
}

// ---------------------------------------------- step 5: redirect guard

/// A redirect outside the set's host allowlist is refused, the denial
/// is logged, and the credential headers are dropped so the bearer
/// token never crosses the host boundary.
#[test]
fn a_cross_host_redirect_drops_the_authorization_headers() {
    let mut door = broker();
    door.begin(9, "build", T0, T60).expect("the run scopes");

    // In-allowlist host (case folded): the credential may ride.
    assert!(door
        .redirect_allowed(9, CredentialId::RepoRead, "GitHub.com", T30)
        .expect("in-scope host"));
    // Outside the allowlist: refused — explicitly false, and logged.
    let allowed = door
        .redirect_allowed(9, CredentialId::RepoRead, "evil.example.net", T30)
        .expect("the window still covers the use");
    assert!(!allowed);
    assert!(door
        .audit()
        .iter()
        .any(|r| r.run == 9 && r.reason.contains("evil.example.net")));

    let headers = vec![
        ("authorization".to_string(), "Bearer read-token".to_string()),
        ("Cookie".to_string(), "session=1".to_string()),
        ("accept".to_string(), "application/json".to_string()),
    ];
    let (kept, dropped) = headers_after_redirect(&headers, false);
    assert_eq!(dropped, vec!["authorization", "Cookie"]);
    assert_eq!(
        kept,
        vec![("accept".to_string(), "application/json".to_string())]
    );

    // An allowed redirect changes nothing.
    let (kept, dropped) = headers_after_redirect(&headers, true);
    assert!(dropped.is_empty());
    assert_eq!(kept.len(), 3);
}

// ------------------------------------------- step 6: scope transitions

/// A transition re-evaluates the next phase's declared scope: the old
/// window ends at the transition instant and the push credential is
/// immediately unavailable.
#[test]
fn a_transition_to_the_narrower_scope_drops_the_push_credential_at_once() {
    let mut door = broker();
    door.begin(2, "release", T0, T60)
        .expect("the ship run scopes");
    door.lookup(2, CredentialId::RepoPush, T30)
        .expect("push is in the ship scope");

    let grant = door
        .transition(2, "build", T30, T60)
        .expect("narrowing succeeds");
    assert_eq!(grant.set, "agent_read");
    assert!(!grant.credentials.contains_key(&CredentialId::RepoPush));

    let err = door
        .lookup(2, CredentialId::RepoPush, T30)
        .expect_err("the push credential is gone");
    match &err {
        DoorError::NotInScope { run, credential } => {
            assert_eq!(*run, 2);
            assert_eq!(credential, "repo_push");
        }
        other => panic!("expected the NotInScope refusal, got {other:?}"),
    }
    door.lookup(2, CredentialId::RepoRead, T30)
        .expect("read survives the narrowing");

    // The transition's old half is a revoke with the transition named.
    assert!(door.audit().iter().any(|r| r.run == 2
        && r.action == CredentialAction::Revoke
        && r.reason == "transitioned_to:build"));
    assert!(door
        .audit()
        .iter()
        .any(|r| r.run == 2 && r.action == CredentialAction::Grant && r.set == "agent_read"));
}

/// A transition never broadens: re declaring a push-capable phase from
/// a read-only run is an explicit refusal, and the run's scope stays.
#[test]
fn a_transition_never_broadens() {
    let mut door = broker();
    door.begin(4, "build", T0, T60)
        .expect("the read-only run scopes");

    let err = door
        .transition(4, "release", T30, T60)
        .expect_err("the transition would broaden");
    match &err {
        DoorError::Broadened { run, credential } => {
            assert_eq!(*run, 4);
            assert_eq!(credential, "repo_push");
        }
        other => panic!("expected the Broadened refusal, got {other:?}"),
    }
    assert!(door
        .audit()
        .iter()
        .any(|r| r.run == 4 && r.reason == "scope_would_broaden"));
    // The scope is unchanged: the read credential still dispenses.
    door.lookup(4, CredentialId::RepoRead, T30)
        .expect("scope held");
}

// ----------------------------------------- step 7: fail-closed windows

/// A grant arriving after the window closed is the explicit typed
/// denial with the closed reason — not an empty credential, not a
/// default, not silence. Late children fail closed (issue #288).
#[test]
fn a_window_that_ended_denies_the_late_use() {
    let mut door = broker();
    door.begin(6, "build", T0, T30).expect("the run scopes");

    // Before the open — the explicit not-open verdict.
    door.begin(8, "build", T45, T60)
        .expect("the staged run scopes");
    let err = door
        .lookup(8, CredentialId::RepoRead, T0)
        .expect_err("the window has not opened");
    assert!(matches!(err, DoorError::NotOpen(8)));

    // At/after the end — the explicit closed verdict, with the reason.
    let err = door
        .grant(6, "agent_read", T45)
        .expect_err("the window has closed");
    assert!(matches!(
        err,
        DoorError::ScopeEnded {
            run: 6,
            why: "window_closed"
        }
    ));
    let err = door
        .lookup(6, CredentialId::RepoRead, T45)
        .expect_err("the window has closed");
    assert!(matches!(
        err,
        DoorError::ScopeEnded {
            run: 6,
            why: "window_closed"
        }
    ));

    // A run that never began is refused, not defaulted.
    let err = door
        .lookup(11, CredentialId::RepoRead, T30)
        .expect_err("no window at all");
    assert!(matches!(err, DoorError::NotGranted(11)));
}

/// A window whose ends are not usable RFC 3339 UTC instants (or whose
/// end precedes its start) is refused at the grant, not trusted.
#[test]
fn a_window_shape_that_is_not_an_instant_is_refused() {
    let mut door = broker();
    let err = door
        .begin(1, "build", "2026-12-17T09:00:00Z", "2026-12-17T09:01:00")
        .expect_err("the end has no zone");
    assert!(matches!(err, DoorError::WindowShape(_)));
    let err = door
        .begin(1, "build", T30, T0)
        .expect_err("the end precedes the start");
    assert!(matches!(err, DoorError::WindowShape(_)));

    // An unmapped run type is refused, never defaulted to a set.
    let err = door
        .begin(1, "deploy", T0, T60)
        .expect_err("no set is declared for deploy");
    assert!(matches!(err, DoorError::UnknownRunType(kind) if kind == "deploy"));
}

// ---------------------------------------- step 1: the factory schema

const INVARIANTS_OK: &str = "schema = 1\n[ceilings]\nretries_per_item = 5\nrun_minutes = 60\n\
     runs_per_hour = 10\nimprove_max_open = 5\n[frozen]\npaths = [\".github/workflows/**\", \
     \"factory/invariants.toml\"]\n";

/// A valid factory body with the given `[credential_scopes]` tail.
fn factory_text(credential_scopes: &str) -> String {
    format!(
        "schema = 1\ntrusted_authors = [\"a\"]\n[modes]\nverify = \"on\"\nrelease = \
         \"shadow\"\nrollback = \"shadow\"\nimprove = \"shadow\"\nintake = \"off\"\n\
         [promotion]\nafter = 5\n[budgets]\nretries_per_item = 3\nrun_minutes = 60\n\
         runs_per_hour = 10\n[models]\nchain = [\"m1\", \"m2\"]\n[release]\n\
         quiet_minutes = 60\n[watch]\nminutes = 10\n[improve]\nmax_open = 3\n\
         trial_items = 10\n[frozen]\npaths = [\".github/workflows/**\", \
         \"factory/invariants.toml\"]\n{credential_scopes}"
    )
}

/// The table parses, validates, and round-trips through the export
/// (issue #288 step 1).
#[test]
fn the_credential_scopes_table_parses_and_round_trips() {
    let text = factory_text(
        "[credential_scopes]\nruns = { build = \"repo_ro\" }\n\n\
         [credential_scopes.sets.repo_ro]\ncredentials = [\"repo_read\"]\n\
         hosts = [\"github.com\"]\n",
    );
    let factory = Factory::parse(&text).expect("the door table parses");
    assert_eq!(
        factory
            .credential_scopes
            .runs
            .get("build")
            .map(String::as_str),
        Some("repo_ro")
    );
    let invariants = Invariants::parse(INVARIANTS_OK).expect("the invariants parse");
    validate(&factory, &invariants).expect("the door table is valid");

    let exported = factory.to_toml().expect("the definition serialises");
    assert!(
        exported.contains("credential_scopes") && exported.contains("repo_ro"),
        "the export carries the door table: {exported:?}"
    );
    let reparsed = Factory::parse(&exported).expect("the export parses");
    assert_eq!(reparsed.credential_scopes, factory.credential_scopes);
}

/// A factory without the table is untouched: the field defaults, the
/// export carries no credential word at all, and the round trip holds.
#[test]
fn an_absent_door_leaves_the_definition_untouched() {
    let factory = Factory::parse(&factory_text("")).expect("parses");
    assert!(factory.credential_scopes.is_absent());
    let exported = factory.to_toml().expect("serialises");
    assert!(!exported.to_lowercase().contains("credential"));
    let reparsed = Factory::parse(&exported).expect("the export parses");
    assert_eq!(reparsed.credential_scopes, factory.credential_scopes);
}

/// The credential vocabulary is closed: an unknown identifier is a
/// parse-time refusal (issue #288 steps 1 and 9).
#[test]
fn an_unknown_credential_identifier_is_rejected_at_parse() {
    let text = factory_text(
        "[credential_scopes]\nruns = { build = \"repo_ro\" }\n\n\
         [credential_scopes.sets.repo_ro]\ncredentials = [\"db_admin\"]\n\
         hosts = [\"github.com\"]\n",
    );
    let err = Factory::parse(&text).expect_err("db_admin is outside the vocabulary");
    assert!(err.to_string().to_lowercase().contains("db_admin"), "{err}");
}

/// The parser rejects a factory whose `runs` value names a credential
/// set the section never defines (issue #288 step 9) — a string map,
/// so the refusal lands in `validate`, with the config path named.
#[test]
fn a_run_naming_an_undefined_set_is_a_configuration_error() {
    let text = factory_text("[credential_scopes]\nruns = { build = \"ghost\" }\n");
    let factory = Factory::parse(&text).expect("parses — the maps are strings until validate");
    let invariants = Invariants::parse(INVARIANTS_OK).expect("the invariants parse");
    let errors = validate(&factory, &invariants).expect_err("the ghost set is refused");
    let joined = errors.join("\n");
    assert!(
        joined.contains("ghost") && joined.contains("credential_scopes"),
        "{joined}"
    );
}

/// A set whose host list is empty (or repeats a host) grants nothing
/// useful and is refused with the config path named.
#[test]
fn a_set_that_can_travel_nowhere_is_refused() {
    let text = factory_text(
        "[credential_scopes]\nruns = { build = \"repo_ro\" }\n\n\
         [credential_scopes.sets.repo_ro]\ncredentials = [\"repo_read\"]\n\
         hosts = []\n",
    );
    let factory = Factory::parse(&text).expect("empty list parses");
    let invariants = Invariants::parse(INVARIANTS_OK).expect("the invariants parse");
    let errors = validate(&factory, &invariants).expect_err("hosts is empty");
    assert!(errors.join("\n").contains("hosts"), "{errors:?}");

    let text = factory_text(
        "[credential_scopes]\nruns = { build = \"repo_ro\" }\n\n\
         [credential_scopes.sets.repo_ro]\ncredentials = [\"repo_read\"]\n\
         hosts = [\"github.com\", \"github.com\"]\n",
    );
    let factory = Factory::parse(&text).expect("parses");
    let invariants = Invariants::parse(INVARIANTS_OK).expect("the invariants parse");
    let errors = validate(&factory, &invariants).expect_err("the host repeats");
    assert!(errors.join("\n").contains("repeats"), "{errors:?}");
}

// ------------------------------------------- step 8: the audit spans

/// Every decision renders as a valid v1 span carrying the run id, the
/// credential set name, the action and — for denials — the reason;
/// a grant carries no denial reason. (The at-rest half of this is the
/// spiral-store test; nothing here touches the disk either.)
#[test]
fn grants_and_denials_render_as_audit_spans_with_the_trace_fields() {
    let mut door = broker();
    door.begin(7, "release", T0, T60).expect("the run scopes");
    door.revoke(7, T30).expect("the revoke lands");
    let _ = door
        .grant(7, "agent_ship", T45)
        .expect_err("the run is revoked");

    let spans: Vec<Span> = door
        .audit()
        .iter()
        .map(|record| credential_span(record, "abcd1234abcd1234"))
        .collect();
    for span in &spans {
        span.validate().expect("each audit span validates");
    }
    let kinds: Vec<&str> = spans.iter().map(|s| s.kind.as_str()).collect();
    assert!(kinds.contains(&"credential_granted"), "{kinds:?}");
    assert!(kinds.contains(&"credential_revoked"), "{kinds:?}");
    assert!(kinds.contains(&"credential_denied"), "{kinds:?}");

    let denial = spans
        .iter()
        .find(|s| s.kind == "credential_denied")
        .expect("the denial span");
    assert_eq!(denial.run, Some(7));
    assert_eq!(denial.stage, Stage::Run);
    assert_eq!(
        denial.attrs.get("credential_set").and_then(|v| v.as_str()),
        Some("agent_ship")
    );
    assert_eq!(
        denial
            .attrs
            .get("credential_action")
            .and_then(|v| v.as_str()),
        Some("credential_denied")
    );
    assert_eq!(
        denial.attrs.get("denial_reason").and_then(|v| v.as_str()),
        Some("revoked")
    );

    let granted = spans
        .iter()
        .find(|s| s.kind == "credential_granted")
        .expect("the grant span");
    assert_eq!(granted.run, Some(7));
    assert_eq!(
        granted.attrs.get("credential_set").and_then(|v| v.as_str()),
        Some("agent_ship")
    );
    assert!(
        granted.attrs.get("denial_reason").is_none(),
        "a grant carries no denial reason"
    );
}
