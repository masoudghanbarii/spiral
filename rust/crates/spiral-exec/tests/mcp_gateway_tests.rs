//! Regression tests at the MCP tool dispatch point (issue #4659).
//!
//! Each test exercises one known pitfall from the issue against the real
//! `McpGateway` + `SessionRegistry` + `TraceStore` stack, with an
//! in-memory fake upstream runtime (no network, no real credentials).

use serde_json::{json, Value};
use spiral_core::mcp_sessions::{
    CredentialRegistration, RefusalKind, SessionRecord, SessionRegistry, WalkBudget,
};
use spiral_core::span::{ItemRef, Span};
use spiral_exec::mcp_gateway::{
    CallHooks, McpGateway, McpRequest, McpResponse, McpUpstream, TeardownEvent, TeardownHooks,
};
use spiral_store::trace::TraceStore;
use std::sync::{Arc, Mutex};

const TS: &str = "2027-01-02T12:00:00Z";

#[derive(Default)]
struct FakeUpstream {
    calls: Mutex<Vec<(String, String, String)>>,
    removed: Mutex<Vec<String>>,
}

impl FakeUpstream {
    fn calls(&self) -> Vec<(String, String, String)> {
        self.calls.lock().unwrap().clone()
    }

    fn removed(&self) -> Vec<String> {
        self.removed.lock().unwrap().clone()
    }
}

impl McpUpstream for FakeUpstream {
    fn call_tool(
        &self,
        server_id: &str,
        credential_id: &str,
        tool: &str,
        _arguments: &Value,
    ) -> Result<Value, String> {
        self.calls.lock().unwrap().push((
            server_id.to_string(),
            credential_id.to_string(),
            tool.to_string(),
        ));
        Ok(json!({"ran": tool, "credential": credential_id}))
    }

    fn remove_server(&self, server_id: &str) {
        self.removed.lock().unwrap().push(server_id.to_string());
    }
}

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

struct Setup {
    registry: Arc<Mutex<SessionRegistry>>,
    upstream: Arc<FakeUpstream>,
}

fn setup_shared_dir() -> Setup {
    let registry = Arc::new(Mutex::new(SessionRegistry::new()));
    {
        let mut r = registry.lock().unwrap();
        r.session_created(session("A", None, 4659, "/shared/workdir"));
        r.session_created(session("B", None, 4700, "/shared/workdir"));
        r.register_credential(cred("A", "cred-a", "srv-a", &["tool_a"]))
            .unwrap();
        r.register_credential(cred("B", "cred-b", "srv-b", &["tool_b"]))
            .unwrap();
    }
    Setup {
        registry,
        upstream: Arc::new(FakeUpstream::default()),
    }
}

#[test]
fn siblings_in_shared_dir_cannot_invoke_each_other_but_both_discover_and_handshake() {
    let s = setup_shared_dir();
    let gw = McpGateway::new(s.registry.clone(), s.upstream.clone());

    // Both sessions — and even an unbound caller with no session id —
    // can complete a handshake and enumerate servers/tools.
    for sid in [None, Some("A"), Some("B")] {
        assert_eq!(
            gw.handle(
                McpRequest::Handshake {
                    method: "initialize".to_string(),
                    session_id: sid.map(str::to_string),
                },
                TS,
            ),
            McpResponse::HandshakeOk {
                method: "initialize".to_string()
            }
        );
        let disc = gw.handle(
            McpRequest::Discovery {
                method: "tools/list".to_string(),
                session_id: sid.map(str::to_string),
            },
            TS,
        );
        match disc {
            McpResponse::Servers { servers } => {
                let ids: Vec<&str> = servers.iter().map(|x| x.server_id.as_str()).collect();
                assert_eq!(ids, vec!["srv-a", "srv-b"]);
            }
            other => panic!("expected open server discovery, got {other:?}"),
        }
    }

    // Neither session's bound tool set includes the sibling's tool.
    {
        let r = s.registry.lock().unwrap();
        let budget = WalkBudget::default();
        let a_tools = r.callable_tools(Some("A"), &budget, &mut || 0);
        let b_tools = r.callable_tools(Some("B"), &budget, &mut || 0);
        assert_eq!(a_tools, vec!["tool_a".to_string()]);
        assert_eq!(b_tools, vec!["tool_b".to_string()]);
    }

    // Cross-invocation is refused; own invocation works with own credential.
    for (caller, tool) in [("B", "tool_a"), ("A", "tool_b")] {
        match gw.handle(McpRequest::call(Some(caller), tool), TS) {
            McpResponse::Refused { refusal } => {
                assert_eq!(refusal.kind, RefusalKind::ForeignSession);
            }
            other => panic!("expected ForeignSession refusal for {caller}, got {other:?}"),
        }
    }
    assert!(s.upstream.calls().is_empty());

    assert!(matches!(
        gw.handle(McpRequest::call(Some("A"), "tool_a"), TS),
        McpResponse::Executed { .. }
    ));
    assert!(matches!(
        gw.handle(McpRequest::call(Some("B"), "tool_b"), TS),
        McpResponse::Executed { .. }
    ));
    assert_eq!(
        s.upstream.calls(),
        vec![
            (
                "srv-a".to_string(),
                "cred-a".to_string(),
                "tool_a".to_string()
            ),
            (
                "srv-b".to_string(),
                "cred-b".to_string(),
                "tool_b".to_string()
            ),
        ]
    );
}

#[test]
fn batch_first_authorized_second_sibling_is_refused_as_a_whole() {
    let s = setup_shared_dir();
    let gw = McpGateway::new(s.registry.clone(), s.upstream.clone());

    // Typed batch: A's own tool first, B's tool second.
    let resp = gw.handle(
        McpRequest::Batch(vec![
            McpRequest::call(Some("A"), "tool_a"),
            McpRequest::call(Some("A"), "tool_b"),
        ]),
        TS,
    );
    match resp {
        McpResponse::BatchRefused { refusals } => {
            assert_eq!(refusals.len(), 1);
            assert_eq!(refusals[0].tool.as_deref(), Some("tool_b"));
            assert_eq!(refusals[0].kind, RefusalKind::ForeignSession);
        }
        other => panic!("expected whole-batch refusal, got {other:?}"),
    }
    assert!(
        s.upstream.calls().is_empty(),
        "element 1 must NOT execute when element 2 fails"
    );

    // JSON-RPC batch over the wire: envelope session A, element 2
    // carries sibling session B explicitly.
    let wire = json!([
        {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "tool_a"}},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "tool_a", "session_id": "B"}}
    ]);
    let wire_resp = gw.handle_json(Some("A"), &wire, TS);
    assert!(matches!(wire_resp, McpResponse::BatchRefused { .. }));
    assert!(s.upstream.calls().is_empty());

    // JSON-RPC mixed batch: handshake + discovery + authorized call
    // still all pass, proving discovery is not locked down.
    let ok_wire = json!([
        {"jsonrpc": "2.0", "id": 1, "method": "initialize"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "tool_a"}}
    ]);
    match gw.handle_json(Some("A"), &ok_wire, TS) {
        McpResponse::Batch { responses } => assert_eq!(responses.len(), 3),
        other => panic!("expected mixed open+authorized batch to run, got {other:?}"),
    }
    assert_eq!(s.upstream.calls().len(), 1);

    // Batch elements all report their own refusal when several fail.
    let multi_bad = gw.handle(
        McpRequest::Batch(vec![
            McpRequest::call(Some("A"), "tool_b"),
            McpRequest::call(None, "tool_a"),
            McpRequest::call(Some("ghost"), "tool_a"),
        ]),
        TS,
    );
    match multi_bad {
        McpResponse::BatchRefused { refusals } => {
            let kinds: Vec<RefusalKind> = refusals.iter().map(|r| r.kind).collect();
            assert_eq!(
                kinds,
                vec![
                    RefusalKind::ForeignSession,
                    RefusalKind::MissingSessionId,
                    RefusalKind::UnknownSession,
                ]
            );
        }
        other => panic!("expected multi refusal, got {other:?}"),
    }
}

#[test]
fn pre_creation_descendant_and_cyclic_chain_at_dispatch_fail_closed() {
    let upstream = Arc::new(FakeUpstream::default());
    let fresh = Arc::new(Mutex::new(SessionRegistry::new()));
    {
        let mut r = fresh.lock().unwrap();
        r.session_created(session("A", None, 4659, "/shared/workdir"));
        r.register_credential(cred("A", "cred-a", "srv-a", &["tool_a"]))
            .unwrap();
    }
    let gw = McpGateway::new(fresh.clone(), upstream.clone());

    // Descendant calls before its creation event has been processed.
    match gw.handle(McpRequest::call(Some("child"), "tool_a"), TS) {
        McpResponse::Refused { refusal } => {
            assert_eq!(refusal.kind, RefusalKind::UnknownSession);
        }
        other => panic!("pre-creation call must fail closed, got {other:?}"),
    }

    // Creation event arrives with parent link: now admitted.
    fresh
        .lock()
        .unwrap()
        .session_created(session("child", Some("A"), 4800, "/shared/workdir"));
    assert!(matches!(
        gw.handle(McpRequest::call(Some("child"), "tool_a"), TS),
        McpResponse::Executed { .. }
    ));

    // Cyclic parent chain on a bounded gateway budget terminates.
    fresh
        .lock()
        .unwrap()
        .set_parent("A", Some("child".to_string()));
    let gw_cyc = McpGateway::new(fresh.clone(), upstream).with_budget(WalkBudget {
        max_depth: 100,
        timeout_ms: 500,
    });
    match gw_cyc.handle(McpRequest::call(Some("child"), "tool_a"), TS) {
        McpResponse::Refused { refusal } => {
            assert_eq!(refusal.kind, RefusalKind::ParentCycle);
        }
        other => panic!("cycle must be refused, got {other:?}"),
    }
}

#[test]
fn parent_depth_bound_at_dispatch_refuses_instead_of_stalling() {
    let registry = Arc::new(Mutex::new(SessionRegistry::new()));
    {
        let mut r = registry.lock().unwrap();
        r.session_created(session("owner", None, 1, "/d"));
        r.register_credential(cred("owner", "cred-o", "srv-o", &["tool_o"]))
            .unwrap();
        let mut parent = "owner".to_string();
        for i in 0..20 {
            let id = format!("n{i}");
            r.session_created(session(&id, Some(&parent), 10 + i, "/d"));
            parent = id;
        }
    }
    let upstream = Arc::new(FakeUpstream::default());
    let gw = McpGateway::new(registry, upstream).with_budget(WalkBudget {
        max_depth: 5,
        timeout_ms: 500,
    });
    match gw.handle(McpRequest::call(Some("n19"), "tool_o"), TS) {
        McpResponse::Refused { refusal } => assert_eq!(refusal.kind, RefusalKind::AncestryTooDeep),
        other => panic!("expected depth bound refusal, got {other:?}"),
    }
}

#[test]
fn stale_revocation_and_delayed_teardown_leave_newer_binding_intact() {
    let registry = Arc::new(Mutex::new(SessionRegistry::new()));
    let (t1, t2) = {
        let mut r = registry.lock().unwrap();
        r.session_created(session("A", None, 1, "/d"));
        r.session_created(session("B", None, 2, "/d"));
        let t1 = r
            .register_credential(cred("A", "cred-x", "srv-x", &["tool_x"]))
            .unwrap();
        let t2 = r
            .register_credential(cred("B", "cred-x", "srv-x", &["tool_x"]))
            .unwrap();
        (t1, t2)
    };

    let upstream = Arc::new(FakeUpstream::default());
    let gw = McpGateway::new(registry.clone(), upstream.clone());

    // Delayed unload/finalizer from A's old registration arrives.
    let summary = gw.teardown_server("srv-x", &[t1.clone()]);
    assert_eq!(summary.revoked, 0);
    assert_eq!(summary.stale, 1);
    assert!(
        upstream.removed().is_empty(),
        "stale teardown must not remove the newer server runtime"
    );

    // Newer owner B still invokes its credential's tool.
    assert!(matches!(
        gw.handle(McpRequest::call(Some("B"), "tool_x"), TS),
        McpResponse::Executed { .. }
    ));
    assert_eq!(upstream.calls().len(), 1);

    // Current token still tears down properly.
    let summary2 = gw.teardown_server("srv-x", &[t2]);
    assert_eq!(summary2.revoked, 1);
    assert_eq!(summary2.stale, 0);
    assert_eq!(upstream.removed(), vec!["srv-x".to_string()]);
    assert!(matches!(
        gw.handle(McpRequest::call(Some("B"), "tool_x"), TS),
        McpResponse::Refused { .. }
    ));
}

#[test]
fn admission_is_closed_before_server_removal_and_in_flight_call_is_refused() {
    // Part A: observe state inside the window after admission closes
    // but before servers are removed.
    let s = setup_shared_dir();
    let gw = Arc::new(McpGateway::new(s.registry.clone(), s.upstream.clone()));
    let ta = s
        .registry
        .lock()
        .unwrap()
        .register_credential(cred("A", "cred-a2", "srv-a2", &["tool_a2"]))
        .unwrap();

    let gw_for_hook = gw.clone();
    let saw_closed_while_present = Arc::new(Mutex::new(false));
    let flag = saw_closed_while_present.clone();
    let refusal_inside = Arc::new(Mutex::new(None));
    let refusal_slot = refusal_inside.clone();
    let hook = move || {
        let admitting = gw_for_hook.is_admitting("srv-a2");
        let still_present = gw_for_hook
            .registry()
            .lock()
            .unwrap()
            .tool_binding("tool_a2")
            .is_some();
        *flag.lock().unwrap() = !admitting && still_present;
        // A call arriving during the teardown window (before removal).
        let resp = gw_for_hook.handle(McpRequest::call(Some("A"), "tool_a2"), TS);
        *refusal_slot.lock().unwrap() = Some(resp);
    };
    let hooks = TeardownHooks {
        on_admission_closed: Some(&hook),
    };
    gw.teardown_server_with_hooks("srv-a2", &[ta], &hooks);

    assert!(*saw_closed_while_present.lock().unwrap());
    match refusal_inside.lock().unwrap().take().unwrap() {
        McpResponse::Refused { refusal } => {
            assert_eq!(refusal.kind, RefusalKind::AdmissionClosed)
        }
        other => panic!("call during teardown must be refused AdmissionClosed, got {other:?}"),
    }

    // Event log proves admission closed strictly before server removal.
    let events = gw.teardown_events();
    let closed_idx = events
        .iter()
        .position(
            |e| matches!(e, TeardownEvent::AdmissionClosed { server_id } if server_id == "srv-a2"),
        )
        .expect("admission closed event");
    let removed_idx = events
        .iter()
        .position(|e| matches!(e, TeardownEvent::ServersRemoved { server_id, .. } if server_id == "srv-a2"))
        .expect("servers removed event");
    assert!(closed_idx < removed_idx);

    // Part B: a genuinely in-flight call (admitted & authorized, paused
    // before upstream dispatch) is refused when teardown begins.
    let s2 = setup_shared_dir();
    let gw2 = Arc::new(McpGateway::new(s2.registry.clone(), s2.upstream.clone()));
    let tb = s2
        .registry
        .lock()
        .unwrap()
        .register_credential(cred("A", "cred-b2", "srv-b2", &["tool_b2"]))
        .unwrap();
    let gw_for_inflight = gw2.clone();
    let inflight_hook = move || {
        gw_for_inflight.teardown_server("srv-b2", &[tb.clone()]);
    };
    let call_hooks = CallHooks {
        after_admit: Some(&inflight_hook),
    };
    let resp = gw2.handle_with_hooks(McpRequest::call(Some("A"), "tool_b2"), TS, &call_hooks);
    match resp {
        McpResponse::Refused { refusal } => {
            assert_eq!(refusal.kind, RefusalKind::AdmissionClosed);
            assert_eq!(refusal.credential_id.as_deref(), Some("cred-b2"));
            assert_eq!(refusal.owner_session.as_deref(), Some("A"));
            assert_eq!(refusal.item, Some(item(4659)));
        }
        other => panic!("in-flight call during teardown must be refused, got {other:?}"),
    }
    assert!(
        s2.upstream.calls().is_empty(),
        "in-flight call must not reach upstream after teardown begins"
    );
}

#[test]
fn calls_with_no_session_identifier_are_refused() {
    let s = setup_shared_dir();
    let gw = McpGateway::new(s.registry.clone(), s.upstream.clone());

    for sid in [None, Some(""), Some("  ")] {
        match gw.handle(McpRequest::call(sid, "tool_a"), TS) {
            McpResponse::Refused { refusal } => {
                assert_eq!(refusal.kind, RefusalKind::MissingSessionId);
                assert_ne!(refusal.kind, RefusalKind::ForeignSession);
                assert_ne!(refusal.kind, RefusalKind::UnknownSession);
            }
            other => panic!("missing session id must be refused, got {other:?}"),
        }
    }
    assert!(s.upstream.calls().is_empty());
    assert_eq!(gw.refusals().len(), 3);
    for rec in gw.refusals() {
        assert!(rec.log_line.contains("reason=missing_session_id"));
    }
}

#[test]
fn refusals_are_logged_and_traced_against_attempting_work_item() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(TraceStore::open(tmp.path()).unwrap());
    let reader = TraceStore::open(tmp.path()).unwrap();

    let s = setup_shared_dir();
    let gw = McpGateway::new(s.registry.clone(), s.upstream.clone()).with_trace_store(store);

    // B (work item #4700) attempts A's credential (owner work item #4659).
    let r1 = gw.handle(McpRequest::call(Some("B"), "tool_a"), TS);
    assert!(r1.is_refused());

    // Unknown session attempt on a known tool (no caller item known).
    let r2 = gw.handle(McpRequest::call(Some("ghost"), "tool_a"), TS);
    assert!(r2.is_refused());

    // Missing session attempt.
    let r3 = gw.handle(McpRequest::call(None, "tool_a"), TS);
    assert!(r3.is_refused());

    assert_eq!(s.upstream.calls().len(), 0);

    // Trace store records each refusal against the attempting work item.
    let b_spans: Vec<Span> = reader
        .read_item(&item(4700))
        .spans
        .into_iter()
        .filter(|sp| sp.kind == "mcp_tool_refused")
        .collect();
    assert_eq!(b_spans.len(), 1);
    assert_eq!(b_spans[0].item, Some(item(4700)));
    assert_eq!(
        b_spans[0].attrs.get("reason").and_then(Value::as_str),
        Some("foreign_session")
    );
    assert_eq!(
        b_spans[0]
            .attrs
            .get("credential_id")
            .and_then(Value::as_str),
        Some("cred-a")
    );
    assert_eq!(
        b_spans[0]
            .attrs
            .get("owner_session")
            .and_then(Value::as_str),
        Some("A")
    );
    assert_eq!(
        b_spans[0].attrs.get("session_id").and_then(Value::as_str),
        Some("B")
    );

    // Owner's own item trace has NO refusal misattributed to it.
    let a_refusals = reader
        .read_item(&item(4659))
        .spans
        .into_iter()
        .filter(|sp| sp.kind == "mcp_tool_refused")
        .count();
    assert_eq!(a_refusals, 0);

    // Logs carry enough detail to attribute the attempt to session,
    // credential owner, credential id, tool and work item.
    let logs = gw.refusals();
    assert_eq!(logs.len(), 3);
    let line = &logs[0].log_line;
    for needle in [
        "reason=foreign_session",
        "session=B",
        "owner=A",
        "credential=cred-a",
        "tool=tool_a",
        "item=acme/spiral#4700",
        "workdir=/shared/workdir",
    ] {
        assert!(line.contains(needle), "log line missing {needle}: {line}");
    }
}

#[test]
fn mcp_call_authorize_in_session_binds_server_credential_directly() {
    let mut registry = SessionRegistry::new();
    registry.session_created(session("A", None, 4659, "/shared/workdir"));
    registry.session_created(session("B", None, 4700, "/shared/workdir"));
    registry.session_created(session("A-child", Some("A"), 4660, "/shared/workdir"));
    // Credential registered under the vault key name `mcp-docs` with no
    // explicit tool-name index: credential-level check still covers it.
    registry
        .register_credential(CredentialRegistration {
            credential_id: spiral_exec::mcp::key_name("docs"),
            server_id: "docs".to_string(),
            owner_session: "A".to_string(),
            tools: Vec::new(),
        })
        .unwrap();

    let server = spiral_exec::mcp::Server {
        command: Vec::new(),
        url: Some("https://mcp.example.com/mcp".to_string()),
        key_env: None,
    };
    let input = json!({"q": "rust"});
    let stop = || false;
    let call = spiral_exec::mcp::Call {
        server: ("docs", &server),
        dir: std::path::Path::new("/shared/workdir"),
        tool: "search",
        input: &input,
        stop: &stop,
    };
    let budget = WalkBudget::default();
    let mut now = || 0u64;

    assert!(call
        .authorize_in_session(&registry, Some("A"), &budget, &mut now)
        .is_ok());
    assert!(call
        .authorize_in_session(&registry, Some("A-child"), &budget, &mut now)
        .is_ok());

    let sibling = call
        .authorize_in_session(&registry, Some("B"), &budget, &mut now)
        .expect_err("sibling refused");
    assert_eq!(sibling.kind, RefusalKind::ForeignSession);
    assert_eq!(sibling.credential_id.as_deref(), Some("mcp-docs"));

    let missing = call
        .authorize_in_session(&registry, None, &budget, &mut now)
        .expect_err("missing session refused");
    assert_eq!(missing.kind, RefusalKind::MissingSessionId);
}
