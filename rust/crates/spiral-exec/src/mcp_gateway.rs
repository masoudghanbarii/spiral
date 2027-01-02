//! spiral_exec::mcp_gateway — session-bound MCP tool dispatch (issue
//! #4659).
//!
//! Sits at the tool dispatch point between callers and an MCP runtime
//! ([`McpUpstream`]). Handshake and discovery (`initialize`, `ping`,
//! `tools/list`, …) stay open to any caller, with or without a session
//! identifier. Only tool invocation (`tools/call`) is gated by
//! [`SessionRegistry::authorize`] — per element for batches — and every
//! call lacking a session identifier is refused.
//!
//! Teardown stops admission *before* removing servers or bindings, and
//! revocation compares binding identity so a delayed teardown never
//! removes a newer binding of the same credential. Every refusal is
//! written to stderr logs and the refusal log, and appended to the
//! trace store as an `mcp_tool_refused` span against the attempting
//! session's work item. Credential secrets never enter this module.

use serde_json::{json, Value};
use spiral_core::mcp_sessions::{
    BindingToken, RefusalKind, ServerSummary, SessionRegistry, ToolCallSpec, ToolRefusal,
    WalkBudget,
};
use spiral_core::span::{span_id, Stage};
use spiral_store::trace::TraceStore;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The MCP runtime that actually holds credentials and runs tools.
/// Implementations resolve `credential_id` internally so the secret is
/// never passed through or logged by the gateway.
pub trait McpUpstream: Send + Sync {
    fn call_tool(
        &self,
        server_id: &str,
        credential_id: &str,
        tool: &str,
        arguments: &Value,
    ) -> Result<Value, String>;

    /// Remove a server from the runtime. Called only *after* admission
    /// has been closed and stale-safe binding revocation has run.
    fn remove_server(&self, _server_id: &str) {}
}

/// Handshake methods are open to every caller (even without a session).
pub fn is_handshake_method(method: &str) -> bool {
    method == "initialize" || method == "ping" || method.starts_with("notifications/")
}

/// One MCP-facing request arriving at the dispatch point.
#[derive(Debug, Clone, PartialEq)]
pub enum McpRequest {
    Handshake {
        method: String,
        session_id: Option<String>,
    },
    Discovery {
        method: String,
        session_id: Option<String>,
    },
    Call(ToolCallSpec),
    Batch(Vec<McpRequest>),
}

impl McpRequest {
    pub fn call(session_id: Option<&str>, tool: &str) -> Self {
        Self::Call(ToolCallSpec::new(session_id, tool))
    }
}

/// Parse a JSON-RPC MCP message (`tools/call`, `initialize`,
/// `tools/list`, or a JSON array batch). A batch element's own
/// `params.session_id` (or `params._meta.session_id`) overrides the
/// envelope `session_id` when present; otherwise the element inherits
/// the envelope's session.
pub fn parse_json_request(envelope_session: Option<&str>, value: &Value) -> McpRequest {
    if let Some(arr) = value.as_array() {
        return McpRequest::Batch(
            arr.iter()
                .map(|el| parse_json_request(envelope_session, el))
                .collect(),
        );
    }
    let method = value
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if method == "tools/call" {
        let params = value.get("params");
        let session_id = params
            .and_then(|p| p.get("session_id"))
            .and_then(Value::as_str)
            .or_else(|| {
                params
                    .and_then(|p| p.get("_meta"))
                    .and_then(|m| m.get("session_id"))
                    .and_then(Value::as_str)
            })
            .or(envelope_session)
            .map(str::to_string);
        let tool = params
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let arguments = params
            .and_then(|p| p.get("arguments"))
            .cloned()
            .unwrap_or(Value::Null);
        return McpRequest::Call(ToolCallSpec {
            session_id,
            tool,
            arguments,
        });
    }
    if is_handshake_method(&method) {
        McpRequest::Handshake {
            method,
            session_id: envelope_session.map(str::to_string),
        }
    } else {
        // Non-invocation methods stay on the open discovery path so
        // clients can enumerate servers/tools before holding a binding.
        McpRequest::Discovery {
            method,
            session_id: envelope_session.map(str::to_string),
        }
    }
}

/// Outcome returned by the gateway.
#[derive(Debug, Clone, PartialEq)]
pub enum McpResponse {
    HandshakeOk {
        method: String,
    },
    Servers {
        servers: Vec<ServerSummary>,
    },
    Executed {
        result: Value,
    },
    UpstreamError {
        error: String,
    },
    Refused {
        refusal: ToolRefusal,
    },
    /// The entire batch was refused as a whole; no element ran.
    BatchRefused {
        refusals: Vec<ToolRefusal>,
    },
    /// All elements passed authorization and ran (each entry is that
    /// element's response, including per-element refusals caused by a
    /// teardown that started mid-batch).
    Batch {
        responses: Vec<McpResponse>,
    },
}

impl McpResponse {
    pub fn is_refused(&self) -> bool {
        matches!(self, Self::Refused { .. } | Self::BatchRefused { .. })
    }

    pub fn to_json(&self) -> Value {
        match self {
            McpResponse::HandshakeOk { method } => json!({"status": "ok", "method": method}),
            McpResponse::Servers { servers } => {
                let list: Vec<Value> = servers
                    .iter()
                    .map(|s| json!({"server_id": s.server_id, "tools": s.tools}))
                    .collect();
                json!({"status": "ok", "servers": list})
            }
            McpResponse::Executed { result } => json!({"status": "ok", "result": result}),
            McpResponse::UpstreamError { error } => json!({"status": "error", "error": error}),
            McpResponse::Refused { refusal } => json!({
                "status": "refused",
                "reason": refusal.kind.as_str(),
                "detail": refusal.detail.as_str(),
                "tool": refusal.tool.as_deref(),
            }),
            McpResponse::BatchRefused { refusals } => {
                let list: Vec<Value> = refusals
                    .iter()
                    .map(|r| {
                        json!({
                            "tool": r.tool.as_deref(),
                            "reason": r.kind.as_str(),
                            "detail": r.detail.as_str(),
                        })
                    })
                    .collect();
                json!({"status": "batch_refused", "refusals": list})
            }
            McpResponse::Batch { responses } => {
                json!({"status": "ok", "responses": responses.iter().map(Self::to_json).collect::<Vec<_>>()})
            }
        }
    }
}

/// A logged refusal record (also persisted to stderr).
#[derive(Debug, Clone, PartialEq)]
pub struct RefusalRecord {
    pub ts: String,
    pub batch: bool,
    pub refusal: ToolRefusal,
    pub log_line: String,
}

/// Ordered teardown event log (observable ordering proof).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeardownEvent {
    AdmissionClosed {
        server_id: String,
    },
    /// A stale teardown revoked nothing and restored admission for the
    /// surviving newer binding on the same server id.
    AdmissionRestored {
        server_id: String,
    },
    ServersRemoved {
        server_id: String,
        revoked: usize,
        stale: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeardownSummary {
    pub server_id: String,
    pub revoked: usize,
    pub stale: usize,
}

/// Observation hooks for `teardown_server_with_hooks`.
#[derive(Default)]
pub struct TeardownHooks<'a> {
    /// Invoked after admission has closed and before any binding or
    /// server is removed.
    pub on_admission_closed: Option<&'a dyn Fn()>,
}

/// Observation hooks for `handle_with_hooks`.
#[derive(Default)]
pub struct CallHooks<'a> {
    /// Invoked while a call is in flight — after it was authorized and
    /// admitted, before the pre-dispatch admission re-check and
    /// upstream call.
    pub after_admit: Option<&'a dyn Fn()>,
}

#[derive(Default)]
struct GateState {
    admitting: bool,
    closed_servers: HashSet<String>,
    events: Vec<TeardownEvent>,
}

/// Session-bound MCP dispatch gateway. Thread-safe: share via `Arc`.
pub struct McpGateway {
    registry: Arc<Mutex<SessionRegistry>>,
    upstream: Arc<dyn McpUpstream>,
    trace: Option<Arc<TraceStore>>,
    budget: WalkBudget,
    gate: Mutex<GateState>,
    refusal_log: Mutex<Vec<RefusalRecord>>,
    refusal_seq: AtomicU64,
}

impl McpGateway {
    pub fn new(registry: Arc<Mutex<SessionRegistry>>, upstream: Arc<dyn McpUpstream>) -> Self {
        Self {
            registry,
            upstream,
            trace: None,
            budget: WalkBudget::default(),
            gate: Mutex::new(GateState {
                admitting: true,
                ..GateState::default()
            }),
            refusal_log: Mutex::new(Vec::new()),
            refusal_seq: AtomicU64::new(0),
        }
    }

    pub fn with_trace_store(mut self, store: Arc<TraceStore>) -> Self {
        self.trace = Some(store);
        self
    }

    pub fn with_budget(mut self, budget: WalkBudget) -> Self {
        self.budget = budget;
        self
    }

    pub fn registry(&self) -> &Arc<Mutex<SessionRegistry>> {
        &self.registry
    }

    /// Global admission switch (finalizer shutdown stops admitting all
    /// tool invocations before removing servers).
    pub fn close_admission(&self) {
        lock(&self.gate).admitting = false;
    }

    pub fn is_admitting(&self, server_id: &str) -> bool {
        let gate = lock(&self.gate);
        gate.admitting && !gate.closed_servers.contains(server_id)
    }

    pub fn teardown_events(&self) -> Vec<TeardownEvent> {
        lock(&self.gate).events.clone()
    }

    pub fn refusals(&self) -> Vec<RefusalRecord> {
        lock(&self.refusal_log).clone()
    }

    fn check_admission(&self, server_id: &str) -> bool {
        self.is_admitting(server_id)
    }

    pub fn handle(&self, req: McpRequest, ts: &str) -> McpResponse {
        self.handle_with_hooks(req, ts, &CallHooks::default())
    }

    /// JSON-RPC entry point for MCP transports. Discovery and
    /// handshake elements pass open; `tools/call` elements are checked
    /// individually and any refusal refuses the whole batch.
    pub fn handle_json(&self, session_id: Option<&str>, body: &Value, ts: &str) -> McpResponse {
        let req = parse_json_request(session_id, body);
        self.handle(req, ts)
    }

    pub fn handle_with_hooks(
        &self,
        req: McpRequest,
        ts: &str,
        hooks: &CallHooks<'_>,
    ) -> McpResponse {
        match req {
            McpRequest::Handshake { method, .. } => McpResponse::HandshakeOk { method },
            McpRequest::Discovery { .. } => {
                let servers = lock(&self.registry).servers();
                McpResponse::Servers { servers }
            }
            McpRequest::Call(spec) => self.execute_call(&spec, ts, hooks.after_admit),
            McpRequest::Batch(items) => self.execute_batch(&items, ts, hooks),
        }
    }

    fn execute_batch(&self, items: &[McpRequest], ts: &str, hooks: &CallHooks<'_>) -> McpResponse {
        let mut specs = Vec::new();
        collect_call_specs(items, &mut specs);
        let specs_owned: Vec<ToolCallSpec> = specs.into_iter().cloned().collect();
        let start = Instant::now();
        let mut now_ms = || start.elapsed().as_millis() as u64;
        let decision =
            lock(&self.registry).authorize_batch(&specs_owned, &self.budget, &mut now_ms);
        if let Err(refusals) = decision {
            // Refuse the whole batch atomically: not one element is
            // dispatched to upstream, even elements that passed.
            for refusal in &refusals {
                self.record_refusal(refusal.clone(), true, ts);
            }
            return McpResponse::BatchRefused { refusals };
        }
        let responses = items
            .iter()
            .map(|item| self.handle_with_hooks(item.clone(), ts, hooks))
            .collect();
        McpResponse::Batch { responses }
    }

    fn execute_call(
        &self,
        spec: &ToolCallSpec,
        ts: &str,
        after_admit: Option<&dyn Fn()>,
    ) -> McpResponse {
        // 1. Admission gate (before doing work): teardown may already
        //    have closed admission for this server.
        let server_hint = lock(&self.registry)
            .tool_binding(&spec.tool)
            .map(|b| b.server_id.clone());
        let admitted = match &server_hint {
            Some(sid) => self.check_admission(sid),
            None => lock(&self.gate).admitting,
        };
        if !admitted {
            let refusal = self.admission_refusal(
                spec.session_id.as_deref(),
                &spec.tool,
                server_hint.as_deref(),
                None,
            );
            self.record_refusal(refusal.clone(), false, ts);
            return McpResponse::Refused { refusal };
        }

        // 2. Session-tree authorization against the owning credential.
        let start = Instant::now();
        let mut now_ms = || start.elapsed().as_millis() as u64;
        let authorized = {
            let reg = lock(&self.registry);
            reg.authorize(
                spec.session_id.as_deref(),
                &spec.tool,
                &self.budget,
                &mut now_ms,
            )
        };
        let authorized = match authorized {
            Ok(a) => a,
            Err(refusal) => {
                self.record_refusal(refusal.clone(), false, ts);
                return McpResponse::Refused { refusal };
            }
        };

        // 3. In-flight point between admission and upstream dispatch.
        if let Some(hook) = after_admit {
            hook();
        }

        // 4. Re-check admission immediately before dispatch so a call
        //    that was in flight when teardown began cannot slip through
        //    to a server whose admission has been closed.
        if !self.check_admission(&authorized.server_id) {
            let refusal = self.admission_refusal(
                Some(&authorized.caller_session),
                &authorized.tool,
                Some(&authorized.server_id),
                Some((&authorized.credential_id, &authorized.owner_session)),
            );
            self.record_refusal(refusal.clone(), false, ts);
            return McpResponse::Refused { refusal };
        }

        // 5. Dispatch with the credential *reference*; the upstream
        //    runtime resolves the secret internally.
        match self.upstream.call_tool(
            &authorized.server_id,
            &authorized.credential_id,
            &authorized.tool,
            &spec.arguments,
        ) {
            Ok(result) => McpResponse::Executed { result },
            Err(error) => McpResponse::UpstreamError { error },
        }
    }

    fn admission_refusal(
        &self,
        session_id: Option<&str>,
        tool: &str,
        server_id: Option<&str>,
        binding_fallback: Option<(&str, &str)>,
    ) -> ToolRefusal {
        let mut refusal = lock(&self.registry).make_refusal(
            RefusalKind::AdmissionClosed,
            match server_id {
                Some(sid) => {
                    format!("admission is closed for server '{sid}' (teardown in progress)")
                }
                None => "admission is closed (teardown in progress)".to_string(),
            },
            session_id,
            Some(tool),
        );
        if refusal.server_id.is_none() {
            refusal.server_id = server_id.map(str::to_string);
        }
        if let Some((cred, owner)) = binding_fallback {
            if refusal.credential_id.is_none() {
                refusal.credential_id = Some(cred.to_string());
            }
            if refusal.owner_session.is_none() {
                refusal.owner_session = Some(owner.to_string());
            }
        }
        refusal
    }

    fn record_refusal(&self, refusal: ToolRefusal, batch: bool, ts: &str) {
        let item_text = refusal
            .item
            .as_ref()
            .map(|i| format!("{}/{}#{}", i.owner, i.repo, i.issue))
            .unwrap_or_else(|| "none".to_string());
        let log_line = format!(
            "mcp_tool_refused reason={} batch={} session={} owner={} credential={} tool={} server={} item={} workdir={} detail={}",
            refusal.kind.as_str(),
            batch,
            opt_str(&refusal.session_id),
            opt_str(&refusal.owner_session),
            opt_str(&refusal.credential_id),
            opt_str(&refusal.tool),
            opt_str(&refusal.server_id),
            item_text,
            opt_str(&refusal.working_dir),
            refusal.detail,
        );
        eprintln!("{log_line}");
        let record = RefusalRecord {
            ts: ts.to_string(),
            batch,
            refusal: refusal.clone(),
            log_line: log_line.clone(),
        };
        lock(&self.refusal_log).push(record);

        if let Some(store) = &self.trace {
            let seq = self.refusal_seq.fetch_add(1, Ordering::Relaxed);
            let key = format!(
                "mcp_tool_refused:{ts}:{seq}:{}:{}",
                refusal.session_id.as_deref().unwrap_or("-"),
                refusal.credential_id.as_deref().unwrap_or("-"),
            );
            let attrs = json!({
                "reason": refusal.kind.as_str(),
                "batch": batch,
                "decision": "refused",
                "session_id": &refusal.session_id,
                "owner_session": &refusal.owner_session,
                "credential_id": &refusal.credential_id,
                "tool": &refusal.tool,
                "server_id": &refusal.server_id,
                "working_dir": &refusal.working_dir,
                "detail": &refusal.detail,
            });
            let attrs_map = match attrs {
                Value::Object(m) => m,
                _ => serde_json::Map::new(),
            };
            let span = spiral_core::span::Span::new(
                span_id("runtime", &key),
                ts.to_string(),
                refusal.item.clone(),
                refusal.run,
                Stage::Run,
                "mcp_tool_refused",
                "runtime",
                "000000000000",
                attrs_map,
            );
            if let Err(e) = store.append(&span) {
                eprintln!("spiral mcp-gateway: trace store append failed: {e}");
            }
        }
    }

    /// Finalizer teardown for one server: **stop admitting first, then
    /// remove**. Only bindings matching the supplied `BindingToken`
    /// identities are revoked, so a server that has since been
    /// re-registered with newer tokens survives an old finalizer.
    pub fn teardown_server(&self, server_id: &str, tokens: &[BindingToken]) -> TeardownSummary {
        self.teardown_server_with_hooks(server_id, tokens, &TeardownHooks::default())
    }

    pub fn teardown_server_with_hooks(
        &self,
        server_id: &str,
        tokens: &[BindingToken],
        hooks: &TeardownHooks<'_>,
    ) -> TeardownSummary {
        // Step 1: close admission before touching any server or binding.
        let was_already_closed = {
            let mut gate = lock(&self.gate);
            let inserted = gate.closed_servers.insert(server_id.to_string());
            gate.events.push(TeardownEvent::AdmissionClosed {
                server_id: server_id.to_string(),
            });
            !inserted
        };

        // Step 2: observation point — admission is already closed, no
        // server or binding has been removed yet.
        if let Some(hook) = hooks.on_admission_closed {
            hook();
        }

        // Step 3: remove bindings with binding-identity comparison.
        let (mut revoked, mut stale) = (0usize, 0usize);
        {
            let mut reg = lock(&self.registry);
            for token in tokens {
                match reg.revoke_credential(token) {
                    spiral_core::mcp_sessions::RevokeOutcome::Revoked => revoked += 1,
                    spiral_core::mcp_sessions::RevokeOutcome::Stale => stale += 1,
                }
            }
        }

        // Step 4: remove runtime server(s), now that admission is closed.
        // Skip runtime removal when every token was stale (a newer
        // binding of this server generation owns the runtime now).
        if revoked > 0 {
            self.upstream.remove_server(server_id);
        }

        {
            let mut gate = lock(&self.gate);
            if revoked == 0 && !was_already_closed {
                // Stale teardown removed nothing: restore admission for
                // the surviving newer binding on this server id.
                gate.closed_servers.remove(server_id);
                gate.events.push(TeardownEvent::AdmissionRestored {
                    server_id: server_id.to_string(),
                });
            }
        }

        {
            let mut gate = lock(&self.gate);
            gate.events.push(TeardownEvent::ServersRemoved {
                server_id: server_id.to_string(),
                revoked,
                stale,
            });
        }
        TeardownSummary {
            server_id: server_id.to_string(),
            revoked,
            stale,
        }
    }
}

fn opt_str(s: &Option<String>) -> &str {
    s.as_deref().unwrap_or("-")
}

fn collect_call_specs<'a>(items: &'a [McpRequest], out: &mut Vec<&'a ToolCallSpec>) {
    for item in items {
        match item {
            McpRequest::Call(spec) => out.push(spec),
            McpRequest::Batch(inner) => collect_call_specs(inner, out),
            McpRequest::Handshake { .. } | McpRequest::Discovery { .. } => {}
        }
    }
}
