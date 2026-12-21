//! spiral_core::workspace_scope — workspace-scoped run isolation and
//! per-run provenance (issue #146). Every agent run acquires a unique
//! scope before execution; the scope bounds the run's side effects, a
//! retry after a focused fix allocates a FRESH scope (the failed attempt's
//! scope is torn down first — prior state cannot re-trigger side
//! effects), and sibling scopes are never touched.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The runner/dispatch edges (spiral-exec/cli) own the
//! actual artifact removal.

use crate::span::ItemRef;
use serde::{Deserialize, Serialize};

/// The per-run workspace lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScopeState {
    Active,
    TornDown,
}

/// One run's workspace scope (issue #146, handoff step 1): the unique id,
/// the run it belongs to, the creation instant, the lifecycle state and —
/// for retry containment — the parent run the retry follows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceScope {
    /// `scope/run-<run>-<slot>` — unique per acquisition.
    pub id: String,
    /// The run the scope was acquired for.
    pub run: u64,
    /// The item the run drives.
    pub item: ItemRef,
    /// The creation ts (RFC 3339 UTC).
    pub created_ts: String,
    pub state: ScopeState,
    /// The parent run this scope follows when the run is a retry —
    /// traceability for the fresh-scope rule (handoff step 3).
    pub parent_run: Option<u64>,
    /// Per-run provenance (issue #146, handoff step 4): which model was
    /// intended (the chain's head), which actually executed (a fallback
    /// entry when the chain moved), and why the fallback happened.
    pub model_intended: Option<String>,
    pub model_executed: Option<String>,
    pub fallback_reason: Option<String>,
    /// The acting principal (user identity) that owns this scope
    /// (issue #1818). `None` for scopes predating the field; those
    /// read as unattributed. When present, only this principal may
    /// access the scope's workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The per-user workspace root directory (issue #1818). Set when
    /// per-user filesystem isolation is enabled; the scope's worktree
    /// must live under this root. `None` for shared-host-mode scopes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
}

/// A principal's identity and workspace root, bundled to keep
/// [`ScopeRegistry::acquire_for_principal`] within argument-count limits
/// (issue #1818).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrincipalOwner {
    /// The stable principal id (never a display name).
    pub principal: String,
    /// The per-user workspace root directory.
    pub workspace_root: String,
}

/// The in-memory registry the sweep/executor edges hold. Keyed by scope id
/// so sibling scopes are addressed only through their own id — a failed
/// teardown of one scope cannot reach another's (the sibling-isolation
/// contract, handoff step 2).
#[derive(Debug, Default)]
pub struct ScopeRegistry {
    scopes: std::collections::BTreeMap<String, WorkspaceScope>,
    /// The next slot per run counter — id uniqueness under parallel runs.
    next_slot: u64,
}

impl ScopeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires a fresh scope for `run`: unique id, Active state. A retry
    /// (`parent_run` set) demands the cited parent's scope ALREADY torn
    /// down — prior state fully contained before the new scope is created
    /// (handoff step 3); an unterminated parent scope refuses the retry.
    pub fn acquire(
        &mut self,
        item: &ItemRef,
        run: u64,
        created_ts: &str,
        model_intended: Option<&str>,
        parent_run: Option<u64>,
    ) -> Result<&WorkspaceScope, String> {
        if let Some(parent) = parent_run {
            for scope in self.scopes.values() {
                if scope.run == parent && scope.state == ScopeState::Active {
                    return Err(format!(
                        "retry refused: parent run {parent} still holds an active scope ({})",
                        scope.id
                    ));
                }
            }
        }
        self.next_slot += 1;
        let id = format!("scope/run-{run}-{}", self.next_slot);
        let scope = WorkspaceScope {
            id: id.clone(),
            run,
            item: item.clone(),
            created_ts: created_ts.to_string(),
            state: ScopeState::Active,
            parent_run,
            model_intended: model_intended.map(str::to_string),
            model_executed: None,
            fallback_reason: None,
            principal: None,
            workspace_root: None,
        };
        self.scopes.insert(id.clone(), scope);
        Ok(&self.scopes[&id])
    }

    /// Records which model actually executed the scope (the fallback
    /// chain's applied entry) and why it differs from the intended one
    /// (handoff step 4). `None` reason = the intended model ran as-is.
    pub fn record_execution(
        &mut self,
        scope_id: &str,
        model_executed: &str,
        fallback_reason: Option<&str>,
    ) -> Result<(), String> {
        let Some(scope) = self.scopes.get_mut(scope_id) else {
            return Err(format!("unknown scope {scope_id}"));
        };
        scope.model_executed = Some(model_executed.to_string());
        scope.fallback_reason = fallback_reason.map(str::to_string);
        Ok(())
    }

    /// Tears ONE scope down (handoff step 2): bounded to its own id —
    /// sibling scopes are never touched. The scope's state flips to
    /// `TornDown` (a torn-down scope cannot acquire work again). A missing
    /// id is an error (the caller learns the teardown was a no-op).
    pub fn teardown(&mut self, scope_id: &str) -> Result<(), String> {
        let Some(scope) = self.scopes.get_mut(scope_id) else {
            return Err(format!("unknown scope {scope_id}"));
        };
        scope.state = ScopeState::TornDown;
        Ok(())
    }

    /// The scope snapshot.
    pub fn get(&self, scope_id: &str) -> Option<&WorkspaceScope> {
        self.scopes.get(scope_id)
    }

    /// Acquires a fresh scope for `run` under a per-user principal
    /// (issue #1818). The scope is bound to `principal` and confined to
    /// `workspace_root`. A retry follows the same parent-run rules as
    /// [`acquire`](ScopeRegistry::acquire).
    pub fn acquire_for_principal(
        &mut self,
        item: &ItemRef,
        run: u64,
        created_ts: &str,
        model_intended: Option<&str>,
        parent_run: Option<u64>,
        owner: &PrincipalOwner,
    ) -> Result<&WorkspaceScope, String> {
        if let Some(parent) = parent_run {
            for scope in self.scopes.values() {
                if scope.run == parent && scope.state == ScopeState::Active {
                    return Err(format!(
                        "retry refused: parent run {parent} still holds an active scope ({})",
                        scope.id
                    ));
                }
            }
        }
        self.next_slot += 1;
        let id = format!("scope/run-{run}-{}", self.next_slot);
        let scope = WorkspaceScope {
            id: id.clone(),
            run,
            item: item.clone(),
            created_ts: created_ts.to_string(),
            state: ScopeState::Active,
            parent_run,
            model_intended: model_intended.map(str::to_string),
            model_executed: None,
            fallback_reason: None,
            principal: Some(owner.principal.clone()),
            workspace_root: Some(owner.workspace_root.clone()),
        };
        self.scopes.insert(id.clone(), scope);
        Ok(&self.scopes[&id])
    }

    /// Checks whether `scope_id` belongs to `principal`. Returns `Ok(())`
    /// when the scope's principal matches or when the scope has no
    /// principal (legacy/unattributed scope). Returns `Err` when the
    /// scope belongs to a different principal (issue #1818 isolation
    /// boundary).
    pub fn check_principal(&self, scope_id: &str, principal: &str) -> Result<(), String> {
        let scope = self
            .scopes
            .get(scope_id)
            .ok_or_else(|| format!("unknown scope {scope_id}"))?;
        match &scope.principal {
            Some(owner) if owner != principal => Err(format!(
                "scope {scope_id} belongs to principal {owner:?}, not {principal:?}"
            )),
            _ => Ok(()),
        }
    }

    /// Lists all scope ids belonging to `principal`.
    pub fn scopes_for_principal(&self, principal: &str) -> Vec<&str> {
        self.scopes
            .values()
            .filter(|s| s.principal.as_deref() == Some(principal))
            .map(|s| s.id.as_str())
            .collect()
    }
}
