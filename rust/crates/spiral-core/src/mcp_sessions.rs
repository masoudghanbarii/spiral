//! spiral_core::mcp_sessions — session-tree binding for MCP tool
//! credentials (issue #4659).
//!
//! Each session belongs to a tree through its explicit parent link from
//! its `session_created` event. A credential binding names the owning
//! session and the tools that credential serves. A tool call is
//! authorized only when the credential's owning session appears on the
//! calling session's upward ancestry path (the owner itself or any
//! descendant in its tree). Shared working directories never confer
//! authority: visibility/discovery is shared, invocation is not.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). Callers pass monotonic milliseconds via `now_ms` so
//! wall-clock timeouts are enforced in production and deterministic in
//! tests.

use crate::span::ItemRef;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// One session in a session tree, created by an explicit creation event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub parent: Option<String>,
    pub working_dir: String,
    pub item: ItemRef,
    pub run: Option<u64>,
}

/// Request to bind an MCP credential (and the tools it serves) to an
/// owning session. The secret itself is never stored here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialRegistration {
    pub credential_id: String,
    pub server_id: String,
    pub owner_session: String,
    pub tools: Vec<String>,
}

/// The live binding of a credential to its owning session. `binding_id`
/// is a monotonic generation identity and `seq` the registration order
/// number; both increase monotonically across re-registrations and are
/// never reused after revocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialBinding {
    pub credential_id: String,
    pub server_id: String,
    pub owner_session: String,
    pub binding_id: u64,
    pub seq: u64,
    pub tools: Vec<String>,
}

/// Handle returned by registration; presented later to revoke/unload.
/// Teardown compares this identity against the live binding before
/// removing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingToken {
    pub credential_id: String,
    pub binding_id: u64,
    pub seq: u64,
}

/// Outcome of a revocation attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevokeOutcome {
    /// The live binding matched `binding_id` and was removed.
    Revoked,
    /// Nothing was removed: no binding exists, or a newer binding has
    /// since been registered (stale teardown).
    Stale,
}

/// Why registration failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryError {
    /// The credential owner has no processed creation event. Requiring
    /// a registered owner guarantees an owner on an ancestry path is
    /// always a known session.
    UnknownOwnerSession(String),
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RegistryError::UnknownOwnerSession(id) => write!(
                f,
                "cannot register credential: owner session '{id}' is not registered"
            ),
        }
    }
}

impl std::error::Error for RegistryError {}

/// Bounds on an upward parent-chain walk: both a hop cap and a
/// wall-clock timeout (enforced via the caller's `now_ms` clock).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkBudget {
    pub max_depth: usize,
    pub timeout_ms: u64,
}

impl Default for WalkBudget {
    fn default() -> Self {
        Self {
            max_depth: 64,
            timeout_ms: 250,
        }
    }
}

/// Why a parent walk refused to produce an ancestry path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalkError {
    Cycle(String),
    Timeout,
    DepthExceeded,
}

/// Distinct refusal reasons for tool invocation (issue #4659 handoff
/// step 2 and known pitfalls). Stable snake_case strings appear in span
/// attributes and logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalKind {
    MissingSessionId,
    UnknownSession,
    ForeignSession,
    UnknownTool,
    UnknownCredential,
    ParentCycle,
    ResolutionTimeout,
    AncestryTooDeep,
    AdmissionClosed,
}

impl RefusalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RefusalKind::MissingSessionId => "missing_session_id",
            RefusalKind::UnknownSession => "unknown_session",
            RefusalKind::ForeignSession => "foreign_session",
            RefusalKind::UnknownTool => "unknown_tool",
            RefusalKind::UnknownCredential => "unknown_credential",
            RefusalKind::ParentCycle => "parent_cycle",
            RefusalKind::ResolutionTimeout => "resolution_timeout",
            RefusalKind::AncestryTooDeep => "ancestry_too_deep",
            RefusalKind::AdmissionClosed => "admission_closed",
        }
    }
}

impl std::fmt::Display for RefusalKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One refused tool invocation, attributable to the attempting session's
/// work item (`item`). Never carries tool arguments or credential
/// secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRefusal {
    pub kind: RefusalKind,
    pub detail: String,
    pub session_id: Option<String>,
    pub owner_session: Option<String>,
    pub credential_id: Option<String>,
    pub tool: Option<String>,
    pub server_id: Option<String>,
    pub item: Option<ItemRef>,
    pub run: Option<u64>,
    pub working_dir: Option<String>,
}

/// A tool call that passed session-tree authorization. Carries the
/// credential *id* the runtime should use, never the secret itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedCall {
    pub caller_session: String,
    pub owner_session: String,
    pub credential_id: String,
    pub binding_id: u64,
    pub server_id: String,
    pub tool: String,
    pub item: ItemRef,
    pub run: Option<u64>,
    pub working_dir: String,
}

/// One element of a tool-call request or batch.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallSpec {
    pub session_id: Option<String>,
    pub tool: String,
    pub arguments: serde_json::Value,
}

impl ToolCallSpec {
    pub fn new(session_id: Option<&str>, tool: &str) -> Self {
        Self {
            session_id: session_id.map(str::to_string),
            tool: tool.to_string(),
            arguments: serde_json::Value::Null,
        }
    }
}

/// Summary of a discovered MCP server (discovery/handshake surface).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSummary {
    pub server_id: String,
    pub tools: Vec<String>,
}

/// In-memory registry of session parent links and credential ownership.
#[derive(Debug, Default)]
pub struct SessionRegistry {
    sessions: HashMap<String, SessionRecord>,
    bindings: HashMap<String, CredentialBinding>,
    tool_to_credential: HashMap<String, String>,
    next_binding_id: u64,
    next_seq: u64,
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Explicit session creation event. Recording the parent link here
    /// (not inferring it from working directory or spawn time) is what
    /// closes the pre-creation window. A repeated/corrective creation
    /// event updates the session's link deliberately (tests use this to
    /// model malformed/cyclic links).
    pub fn session_created(&mut self, record: SessionRecord) {
        self.sessions.insert(record.id.clone(), record);
    }

    /// Directly set or repair a session's parent link (e.g. a parent
    /// link event that arrived after creation, or corrupt state).
    pub fn set_parent(&mut self, session_id: &str, parent: Option<String>) -> bool {
        match self.sessions.get_mut(session_id) {
            Some(rec) => {
                rec.parent = parent;
                true
            }
            None => false,
        }
    }

    pub fn session(&self, session_id: &str) -> Option<&SessionRecord> {
        self.sessions.get(session_id)
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// Register (or re-register) a credential to an owning session and
    /// its tools. Returns an ordered [`BindingToken`] identifying this
    /// exact generation of the binding.
    pub fn register_credential(
        &mut self,
        reg: CredentialRegistration,
    ) -> Result<BindingToken, RegistryError> {
        if !self.sessions.contains_key(&reg.owner_session) {
            return Err(RegistryError::UnknownOwnerSession(reg.owner_session));
        }
        // Ordered monotonic counters start at 1 and never reuse a token.
        let binding_id = self.next_binding_id.saturating_add(1);
        self.next_binding_id = binding_id;
        let seq = self.next_seq.saturating_add(1);
        self.next_seq = seq;

        if let Some(old) = self.bindings.get(&reg.credential_id) {
            for tool in &old.tools {
                if self.tool_to_credential.get(tool) == Some(&reg.credential_id) {
                    self.tool_to_credential.remove(tool);
                }
            }
        }
        for tool in &reg.tools {
            self.tool_to_credential
                .insert(tool.clone(), reg.credential_id.clone());
        }
        self.bindings.insert(
            reg.credential_id.clone(),
            CredentialBinding {
                credential_id: reg.credential_id.clone(),
                server_id: reg.server_id,
                owner_session: reg.owner_session,
                binding_id,
                seq,
                tools: reg.tools,
            },
        );
        Ok(BindingToken {
            credential_id: reg.credential_id,
            binding_id,
            seq,
        })
    }

    /// Ordered, identity-checked revocation. Removes the binding only if
    /// it is still the exact generation `token` names; a delayed
    /// revocation for an older binding never touches a newer one.
    pub fn revoke_credential(&mut self, token: &BindingToken) -> RevokeOutcome {
        let matches = self
            .bindings
            .get(&token.credential_id)
            .is_some_and(|b| b.binding_id == token.binding_id && b.seq <= token.seq);
        if !matches {
            return RevokeOutcome::Stale;
        }
        if let Some(binding) = self.bindings.remove(&token.credential_id) {
            for tool in &binding.tools {
                if self.tool_to_credential.get(tool) == Some(&token.credential_id) {
                    self.tool_to_credential.remove(tool);
                }
            }
        }
        RevokeOutcome::Revoked
    }

    pub fn binding_for_credential(&self, credential_id: &str) -> Option<&CredentialBinding> {
        self.bindings.get(credential_id)
    }

    pub fn tool_binding(&self, tool: &str) -> Option<&CredentialBinding> {
        let cred = self.tool_to_credential.get(tool)?;
        self.bindings.get(cred)
    }

    /// All currently bound servers for open discovery (`tools/list` /
    /// `servers/list`), ordered by `server_id`.
    pub fn servers(&self) -> Vec<ServerSummary> {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for binding in self.bindings.values() {
            map.entry(binding.server_id.clone())
                .or_default()
                .extend(binding.tools.iter().cloned());
        }
        let mut out: Vec<ServerSummary> = map
            .into_iter()
            .map(|(server_id, mut tools)| {
                tools.sort();
                tools.dedup();
                ServerSummary { server_id, tools }
            })
            .collect();
        out.sort_by(|a, b| a.server_id.cmp(&b.server_id));
        out
    }

    /// Walk from `session_id` up to the root of its tree (`path[0]` is
    /// the caller). Bounded by `budget.max_depth`, `budget.timeout_ms`
    /// and cycle detection. A parent link pointing at a session whose
    /// own creation event has not been processed stops the walk at that
    /// unknown node (links through unknown nodes are never followed).
    pub fn ancestry(
        &self,
        session_id: &str,
        budget: &WalkBudget,
        now_ms: &mut dyn FnMut() -> u64,
    ) -> Result<Vec<String>, WalkError> {
        let start = now_ms();
        let mut path = Vec::new();
        let mut seen = HashSet::new();
        let mut current = session_id.to_string();
        loop {
            if now_ms().saturating_sub(start) > budget.timeout_ms {
                return Err(WalkError::Timeout);
            }
            if !seen.insert(current.clone()) {
                return Err(WalkError::Cycle(current));
            }
            path.push(current.clone());
            if path.len() > budget.max_depth {
                return Err(WalkError::DepthExceeded);
            }
            match self.sessions.get(&current) {
                Some(rec) => match &rec.parent {
                    Some(parent) => current = parent.clone(),
                    None => return Ok(path),
                },
                None => return Ok(path),
            }
        }
    }

    /// Build a refusal enriched with best-effort caller and binding
    /// context (never secrets, never arguments).
    pub fn make_refusal(
        &self,
        kind: RefusalKind,
        detail: String,
        session_id: Option<&str>,
        tool: Option<&str>,
    ) -> ToolRefusal {
        let caller = session_id.and_then(|id| self.sessions.get(id));
        let binding = tool.and_then(|t| self.tool_binding(t));
        ToolRefusal {
            kind,
            detail,
            session_id: session_id.map(str::to_string),
            owner_session: binding.map(|b| b.owner_session.clone()),
            credential_id: binding.map(|b| b.credential_id.clone()),
            tool: tool.map(str::to_string),
            server_id: binding.map(|b| b.server_id.clone()),
            item: caller.map(|c| c.item.clone()),
            run: caller.and_then(|c| c.run),
            working_dir: caller.map(|c| c.working_dir.clone()),
        }
    }

    /// Authorize one tool invocation against the owning session tree.
    /// Full ancestry is resolved (and checked for cycles/timeouts)
    /// before ownership is compared, so a cycle is never skipped even
    /// if the owner appeared earlier on the path.
    pub fn authorize(
        &self,
        session_id: Option<&str>,
        tool: &str,
        budget: &WalkBudget,
        now_ms: &mut dyn FnMut() -> u64,
    ) -> Result<AuthorizedCall, ToolRefusal> {
        let clean_session = session_id.map(str::trim).filter(|s| !s.is_empty());
        let Some(caller_id) = clean_session else {
            return Err(self.make_refusal(
                RefusalKind::MissingSessionId,
                "tool invocation requires a session identifier".to_string(),
                None,
                Some(tool),
            ));
        };
        let Some(credential_id) = self.tool_to_credential.get(tool).cloned() else {
            return Err(self.make_refusal(
                RefusalKind::UnknownTool,
                format!("no registered credential binding for tool '{tool}'"),
                Some(caller_id),
                Some(tool),
            ));
        };
        self.authorize_credential(session_id, &credential_id, Some(tool), budget, now_ms)
    }

    /// Authorize a call against a specific credential id directly (used
    /// by `mcp::Call` where the server credential key `mcp-<server>` is
    /// known without pre-mapping individual tool names). Works for
    /// credentials registered with any or no explicit tool list.
    pub fn authorize_credential(
        &self,
        session_id: Option<&str>,
        credential_id: &str,
        tool: Option<&str>,
        budget: &WalkBudget,
        now_ms: &mut dyn FnMut() -> u64,
    ) -> Result<AuthorizedCall, ToolRefusal> {
        let clean_session = session_id.map(str::trim).filter(|s| !s.is_empty());
        let Some(caller_id) = clean_session else {
            let mut r = self.make_refusal(
                RefusalKind::MissingSessionId,
                "tool invocation requires a session identifier".to_string(),
                None,
                tool,
            );
            r.credential_id = Some(credential_id.to_string());
            return Err(r);
        };
        let Some(binding) = self.bindings.get(credential_id) else {
            return Err(self.make_refusal(
                RefusalKind::UnknownCredential,
                format!("no registered binding for credential '{credential_id}'"),
                Some(caller_id),
                tool,
            ));
        };
        if !self.sessions.contains_key(caller_id) {
            // Deliberate fail-closed pre-creation policy (issue #4659):
            // a descendant calling before its creation event has been
            // processed has no parent link here, so it is refused as an
            // unknown session — never allowed by directory or default.
            let mut r = self.make_refusal(
                RefusalKind::UnknownSession,
                format!(
                    "session '{caller_id}' has no processed creation event (fail-closed pre-creation policy)"
                ),
                Some(caller_id),
                tool,
            );
            r.credential_id = Some(credential_id.to_string());
            r.owner_session = Some(binding.owner_session.clone());
            r.server_id = Some(binding.server_id.clone());
            return Err(r);
        }
        let finish_refusal = |kind: RefusalKind, detail: String| {
            let mut r = self.make_refusal(kind, detail, Some(caller_id), tool);
            r.credential_id = Some(credential_id.to_string());
            r.owner_session = Some(binding.owner_session.clone());
            r.server_id = Some(binding.server_id.clone());
            r
        };
        let path = match self.ancestry(caller_id, budget, now_ms) {
            Ok(path) => path,
            Err(err) => {
                let (kind, detail) = match err {
                    WalkError::Cycle(node) => (
                        RefusalKind::ParentCycle,
                        format!("cycle detected in parent chain at session '{node}'"),
                    ),
                    WalkError::Timeout => (
                        RefusalKind::ResolutionTimeout,
                        format!(
                            "parent resolution exceeded {} ms timeout",
                            budget.timeout_ms
                        ),
                    ),
                    WalkError::DepthExceeded => (
                        RefusalKind::AncestryTooDeep,
                        format!("parent chain exceeded max depth {}", budget.max_depth),
                    ),
                };
                return Err(finish_refusal(kind, detail));
            }
        };
        if !path.iter().any(|s| s == &binding.owner_session) {
            return Err(finish_refusal(
                RefusalKind::ForeignSession,
                format!(
                    "session '{caller_id}' is outside owning session '{}' tree",
                    binding.owner_session
                ),
            ));
        }
        let caller = &self.sessions[caller_id];
        Ok(AuthorizedCall {
            caller_session: caller_id.to_string(),
            owner_session: binding.owner_session.clone(),
            credential_id: binding.credential_id.clone(),
            binding_id: binding.binding_id,
            server_id: binding.server_id.clone(),
            tool: tool.unwrap_or(credential_id).to_string(),
            item: caller.item.clone(),
            run: caller.run,
            working_dir: caller.working_dir.clone(),
        })
    }

    /// Authorize every element of a batch individually, collecting all
    /// refusals. Returns `Err` if *any* element is unauthorized so the
    /// caller can refuse the batch as a whole without executing a
    /// single element.
    pub fn authorize_batch(
        &self,
        calls: &[ToolCallSpec],
        budget: &WalkBudget,
        now_ms: &mut dyn FnMut() -> u64,
    ) -> Result<Vec<AuthorizedCall>, Vec<ToolRefusal>> {
        let mut allowed = Vec::with_capacity(calls.len());
        let mut refusals = Vec::new();
        for call in calls {
            match self.authorize(call.session_id.as_deref(), &call.tool, budget, now_ms) {
                Ok(authorized) => allowed.push(authorized),
                Err(refusal) => refusals.push(refusal),
            }
        }
        if refusals.is_empty() {
            Ok(allowed)
        } else {
            Err(refusals)
        }
    }

    /// Tools the given session's tree is actually permitted to invoke.
    /// Discovery (`servers()`) stays open, while a session's bound tool
    /// set excludes sibling-owned credentials.
    pub fn callable_tools(
        &self,
        session_id: Option<&str>,
        budget: &WalkBudget,
        now_ms: &mut dyn FnMut() -> u64,
    ) -> Vec<String> {
        let Some(id) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        if !self.sessions.contains_key(id) {
            return Vec::new();
        }
        let Ok(path) = self.ancestry(id, budget, now_ms) else {
            return Vec::new();
        };
        let mut out: Vec<String> = self
            .tool_to_credential
            .iter()
            .filter_map(|(tool, cred)| {
                let binding = self.bindings.get(cred)?;
                if path.iter().any(|s| s == &binding.owner_session) {
                    Some(tool.clone())
                } else {
                    None
                }
            })
            .collect();
        out.sort();
        out
    }
}
