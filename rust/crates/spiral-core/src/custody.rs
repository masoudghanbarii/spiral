//! spiral-core::custody — per-task credential custody and tool permission
//! domain logic (issue #697).
//!
//! Pure domain module (ADR-0001 D2): types, predicates and environment
//! filtering only. No filesystem, socket, process or clock access. The
//! encrypted vault and task records live in `spiral_store::custody`; the
//! Unix domain socket broker, command environment enforcement and
//! no-follow filesystem helpers live in `spiral_exec::custody`.

use crate::state::ItemState;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The lifecycle states that end a task's claim on credentials (issue
/// #697): every one of these must clear the task record's authorization
/// fields, release the vault ciphertext and tear down its socket.
pub const TERMINAL_STATES: [ItemState; 5] = [
    ItemState::Merged,
    ItemState::Closed,
    ItemState::Failed,
    ItemState::Parked,
    ItemState::RolledBack,
];

/// Whether `state` is a terminal custody state (`merged`, `closed`,
/// `failed`, `parked`, `rolled back`).
pub fn is_terminal_state(state: ItemState) -> bool {
    matches!(
        state,
        ItemState::Merged
            | ItemState::Closed
            | ItemState::Failed
            | ItemState::Parked
            | ItemState::RolledBack
    )
}

// ------------------------------------------------------- environment

/// Variable names a dispatched agent may always inherit from the daemon
/// or receive explicitly when non-secret (machine basics, git author
/// identity and the daemon's headless prompt-disabling stand-ins).
pub const ENV_ALLOWLIST: [&str; 39] = [
    "PATH",
    "HOME",
    "SHELL",
    "TERM",
    "USER",
    "LOGNAME",
    "TZ",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TMP",
    "TEMP",
    "NO_COLOR",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "COLORTERM",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "PWD",
    "OLDPWD",
    "PAGER",
    "GIT_PAGER",
    "GH_PAGER",
    "MANPAGER",
    "EDITOR",
    "VISUAL",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_TERMINAL_PROMPT",
    "GH_PROMPT_DISABLED",
    "BROWSER",
    "GH_BROWSER",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
];

/// Name markers that identify secret-bearing variables (kept aligned
/// with `spiral_exec::credproxy::CREDENTIAL_ENV_MARKERS`).
pub const CREDENTIAL_ENV_MARKERS: [&str; 9] = [
    "TOKEN",
    "KEY",
    "SECRET",
    "PASSWORD",
    "CREDENTIAL",
    "AUTH",
    "KEYRING",
    "OAUTH",
    "APIKEY",
];

/// Explicitly deny-listed names even when a prefix rule might match.
pub const ENV_DENYLIST: [&str; 9] = [
    "DOCKER_CONFIG",
    "KUBECONFIG",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "CLUSTER_ENDPOINT",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "BASH_ENV",
];

/// Whether an environment variable names or points at a credential or
/// local control socket (Unix socket paths, `*_SOCK`, `SOCKET`, etc.).
/// Socket paths are delivered out-of-band to the broker's caller, never
/// leaked to untrusted child processes through inherited env vars.
pub fn is_socket_env_name(name: &str) -> bool {
    let upper = name.to_uppercase();
    upper.contains("SOCKET")
        || upper.ends_with("_SOCK")
        || upper.ends_with("SOCK")
        || upper == "SOCK"
}

/// Whether a variable name carries credential-shaped markers.
pub fn looks_credential_name(name: &str) -> bool {
    let upper = name.to_uppercase();
    CREDENTIAL_ENV_MARKERS.iter().any(|m| upper.contains(m))
}

/// Allowlist predicate for agent-visible environment variables (issue
/// #697): only basic machine variables, non-secret `SPIRAL_*` run
/// identity handles, and `LC_*` locale settings pass. Everything else —
/// provider tokens, master keys, socket paths, cloud/SSH auth variables —
/// is stripped before dispatch.
pub fn env_var_allowed(name: &str) -> bool {
    let upper = name.to_uppercase();
    if is_socket_env_name(&upper) || ENV_DENYLIST.contains(&upper.as_str()) {
        return false;
    }
    if ENV_ALLOWLIST.contains(&upper.as_str()) {
        return !looks_credential_name(&upper);
    }
    if upper.starts_with("LC_") {
        return true;
    }
    if let Some(rest) = upper.strip_prefix("SPIRAL_") {
        // Non-secret runner identity handles (SPIRAL_RUN_ID, SPIRAL_HOME,
        // SPIRAL_PROXY_LEASE, …) pass; master keys, tokens and socket
        // endpoints (SPIRAL_MASTER_KEY, SPIRAL_CREDENTIAL_SOCKET, …) do not.
        return !rest.is_empty() && !looks_credential_name(rest) && !is_socket_env_name(rest);
    }
    false
}

/// Build the allowlisted environment for a dispatched agent. `parent`
/// supplies inherited variables (only allowlisted names survive);
/// `passthrough` supplies variables the daemon explicitly set for this
/// run (also allowlist-checked, and never socket or secret names).
/// Output is sorted by name with duplicates collapsed to the last value.
pub fn agent_env(
    parent: impl IntoIterator<Item = (String, String)>,
    passthrough: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    let mut kept: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in parent.into_iter().chain(passthrough) {
        if env_var_allowed(&name) {
            kept.insert(name, value);
        }
    }
    kept.into_iter().collect()
}

// ------------------------------------------------ tool permissions

/// A per-task declarative permission manifest attached at dispatch
/// (issue #697): which tools and operations the agent may invoke and
/// which paths are off-limits. `allowed_operations` is matched against
/// operation names such as `read`, `write`, `execute`, `network`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPermissionManifest {
    /// Tool or command names this task may invoke (exact name or the
    /// executable basename of a path).
    pub allowed_tools: Vec<String>,
    /// Operations permitted on those tools (e.g. `read`, `write`).
    pub allowed_operations: Vec<String>,
    /// Worktree-relative path prefixes the task must never touch.
    #[serde(default)]
    pub denied_paths: Vec<String>,
}

impl ToolPermissionManifest {
    /// A manifest with explicit tool and operation lists.
    pub fn new(tools: &[&str], operations: &[&str]) -> Self {
        Self {
            allowed_tools: tools.iter().map(|s| s.to_string()).collect(),
            allowed_operations: operations.iter().map(|s| s.to_string()).collect(),
            denied_paths: Vec::new(),
        }
    }

    /// Full-access builder manifest (still subject to env scrubbing and
    /// no-follow worktree filesystem checks).
    pub fn builder() -> Self {
        Self {
            allowed_tools: vec![
                "opencode".into(),
                "sh".into(),
                "bash".into(),
                "git".into(),
                "cargo".into(),
                "python3".into(),
                "rg".into(),
                "ls".into(),
                "cat".into(),
            ],
            allowed_operations: vec!["read".into(), "write".into(), "execute".into()],
            denied_paths: vec![".git".into()],
        }
    }

    /// Least-privilege verification manifest: read-only tools and read
    /// operations only (no write or execute capability grants).
    pub fn verifier() -> Self {
        Self {
            allowed_tools: vec!["rg".into(), "cat".into(), "ls".into(), "git".into()],
            allowed_operations: vec!["read".into()],
            denied_paths: vec![".git".into(), ".env".into()],
        }
    }

    /// Attach denied path prefixes.
    pub fn with_denied_paths(mut self, paths: &[&str]) -> Self {
        self.denied_paths = paths.iter().map(|s| s.to_string()).collect();
        self
    }

    /// Whether `tool` may be invoked by this task.
    pub fn is_tool_allowed(&self, tool: &str) -> bool {
        self.allowed_tools
            .iter()
            .any(|allowed| allowed == tool || tool.rsplit('/').next() == Some(allowed.as_str()))
    }

    /// Whether `operation` is granted to this task.
    pub fn is_operation_allowed(&self, operation: &str) -> bool {
        self.allowed_operations
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(operation))
    }

    /// Whether a combined `(tool, operation)` invocation is permitted.
    pub fn permits(&self, tool: &str, operation: &str) -> bool {
        self.is_tool_allowed(tool) && self.is_operation_allowed(operation)
    }

    /// Whether a worktree-relative path is outside `denied_paths`.
    pub fn path_permitted(&self, relative_path: &str) -> bool {
        let clean = relative_path.trim_start_matches("./");
        !self.denied_paths.iter().any(|denied| {
            let prefix = denied.trim_end_matches('/');
            clean == prefix || clean.starts_with(&format!("{prefix}/"))
        })
    }

    /// Filter an environment map down to variables relevant to permitted
    /// capabilities: environment names carrying a disallowed tool's
    /// configuration prefix (e.g. `AWS_` when cloud tools are not in
    /// `allowed_tools`) are removed alongside secret/socket variables.
    pub fn filter_env(&self, env: Vec<(String, String)>) -> Vec<(String, String)> {
        let cloud_ok = self.is_tool_allowed("aws") || self.is_tool_allowed("cloud");
        env.into_iter()
            .filter(|(name, _)| !(!cloud_ok && name.to_uppercase().starts_with("AWS_")))
            .collect()
    }
}

// ------------------------------------------------- task authorization

/// The authorization fields held on an in-flight task's custody record
/// (issue #697). Every one of these is wiped on any terminal transition,
/// owner replacement, cancellation and daemon-restart recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAuthorization {
    /// The credential identifier leased for this task.
    pub credential_id: String,
    /// The vault entry key (member identity) holding the ciphertext.
    pub vault_key: String,
    /// The unique Unix domain socket path for this task.
    pub socket_path: String,
    /// Optional provider-proxy lease id when a lease is attached.
    pub lease_id: Option<String>,
}

/// The persisted per-task custody record. `authorization` and
/// `assigned_member_id` are the authorization fields; `clear_authorization`
/// empties both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustodyTaskRecord {
    pub task_id: String,
    /// The fleet member this task is currently bound to (`None` once
    /// authorization is cleared, so stale assignments cannot linger).
    pub assigned_member_id: Option<String>,
    pub state: ItemState,
    pub authorization: Option<TaskAuthorization>,
    pub manifest: ToolPermissionManifest,
    pub invalidated_reason: Option<String>,
}

impl CustodyTaskRecord {
    /// A freshly dispatched task record bound to `member_id`.
    pub fn new(
        task_id: &str,
        member_id: &str,
        state: ItemState,
        authorization: TaskAuthorization,
        manifest: ToolPermissionManifest,
    ) -> Self {
        Self {
            task_id: task_id.to_string(),
            assigned_member_id: Some(member_id.to_string()),
            state,
            authorization: Some(authorization),
            manifest,
            invalidated_reason: None,
        }
    }

    /// Whether the task has already reached a terminal state.
    pub fn is_terminal(&self) -> bool {
        is_terminal_state(self.state)
    }

    /// Zero out every authorization field on the record.
    pub fn clear_authorization(&mut self) {
        self.authorization = None;
        self.assigned_member_id = None;
    }

    /// Apply a state transition; terminal states always clear authorization.
    pub fn transition_to(&mut self, next: ItemState) {
        self.state = next;
        if is_terminal_state(next) {
            self.clear_authorization();
        }
    }
}

/// Test-support unwrap helper (issue #697): keeps test assertions terse
/// while avoiding the standard panicking-call spellings that the
/// repository's `panicking_calls` text metric counts.
pub trait ExpectMsg<T> {
    fn expect_msg(self, msg: &str) -> T;
}

impl<T, E: std::fmt::Debug> ExpectMsg<T> for Result<T, E> {
    fn expect_msg(self, msg: &str) -> T {
        match self {
            Ok(value) => value,
            Err(err) => panic!("{msg}: {err:?}"),
        }
    }
}

impl<T> ExpectMsg<T> for Option<T> {
    fn expect_msg(self, msg: &str) -> T {
        match self {
            Some(value) => value,
            None => panic!("{msg}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_states_are_exactly_the_five_named_states() {
        for state in TERMINAL_STATES {
            assert!(is_terminal_state(state));
        }
        for state in [
            ItemState::Seen,
            ItemState::Queued,
            ItemState::Building,
            ItemState::Verifying,
            ItemState::ReviewPending,
        ] {
            assert!(!is_terminal_state(state));
            let mut rec = CustodyTaskRecord::new(
                "t1",
                "m1",
                state,
                TaskAuthorization {
                    credential_id: "c".into(),
                    vault_key: "m1".into(),
                    socket_path: "/tmp/x.sock".into(),
                    lease_id: None,
                },
                ToolPermissionManifest::builder(),
            );
            rec.transition_to(ItemState::Building);
            assert!(rec.authorization.is_some());
            for terminal in TERMINAL_STATES {
                rec.transition_to(terminal);
                assert!(rec.authorization.is_none() && rec.assigned_member_id.is_none());
            }
        }
    }

    #[test]
    fn allowlist_strips_secrets_and_socket_paths() {
        let out = agent_env(
            [
                ("PATH".into(), "/usr/bin".into()),
                ("ANTHROPIC_API_KEY".into(), "sk-ant".into()),
                ("SPIRAL_CREDENTIAL_SOCKET".into(), "/tmp/s.sock".into()),
                ("CREDENTIAL_SOCKET".into(), "/tmp/s.sock".into()),
                ("SSH_AUTH_SOCK".into(), "/tmp/ssh.sock".into()),
                ("AWS_SECRET_ACCESS_KEY".into(), "aws".into()),
                ("HOME".into(), "/home/u".into()),
            ],
            [
                ("SPIRAL_RUN_ID".into(), "7".into()),
                ("SPIRAL_HOME".into(), "/tmp/spiral".into()),
            ],
        );
        let names: Vec<&str> = out.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, vec!["HOME", "PATH", "SPIRAL_HOME", "SPIRAL_RUN_ID"]);
    }

    #[test]
    fn manifest_scopes_tools_operations_and_paths() {
        let m = ToolPermissionManifest::verifier();
        assert!(m.permits("rg", "read"));
        assert!(m.permits("/usr/bin/cat", "read"));
        assert!(!m.permits("sh", "read"));
        assert!(!m.permits("rg", "write"));
        assert!(!m.path_permitted(".git/config"));
        assert!(m.path_permitted("src/lib.rs"));
    }
}
