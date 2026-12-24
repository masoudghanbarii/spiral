//! The credential door's audit spans at rest in the trace store
//! (issue #288 step 8): a grant and a denial are appended and read
//! back with the run id, the credential set name, the action and the
//! denial reason. Every span that touches the disk carries no secret
//! value — the door dispenses values through its in-memory calls and
//! records only names and reason words.

use spiral_core::credential_scopes::{
    credential_span, CredentialBroker, CredentialId, CredentialScopes, CredentialSet, DoorError,
    GitCredentialRequest,
};
use spiral_store::trace::{AppendStatus, TraceStore};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary store home, unique per construction (process id + counter),
/// removed on drop — even when the test body panics.
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> TempHome {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "spiral-credential-audit-test-{}-{}-{label}-{id}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0),
        ));
        TempHome { path }
    }

    fn store(&self) -> TraceStore {
        TraceStore::open(&self.path).expect("fresh store opens")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn scopes() -> CredentialScopes {
    let mut sets = BTreeMap::new();
    sets.insert(
        "agent_read".to_string(),
        CredentialSet {
            credentials: vec![CredentialId::RepoRead],
            hosts: vec!["github.com".to_string()],
        },
    );
    let mut runs = BTreeMap::new();
    runs.insert("build".to_string(), "agent_read".to_string());
    CredentialScopes { runs, sets }
}

/// Grant the run's scoped read credential at the window's open, then
/// attempt a push fill that is not in the scope — one grant record and
/// one denial record, appended as spans and read back.
#[test]
fn grant_and_denial_are_recorded_in_the_trace_store_with_their_fields() {
    let home = TempHome::new("grant-denial");
    let store = home.store();

    let mut door = CredentialBroker::new(scopes());
    door.hold("agent_read", CredentialId::RepoRead, "read-token")
        .expect("the vault holds the value in memory");
    let t0 = "2026-12-17T09:00:00Z";
    door.begin(7, "build", t0, "2026-12-17T09:01:00Z")
        .expect("the run's grant dispenses the scoped set");

    // A use outside the declared scope: the read-only run's helper is
    // asked for the push credential — refused, recorded.
    let request = GitCredentialRequest::parse("host=github.com\ndoor=repo_push\n");
    let err = door
        .git_credential_fill(7, &request, "2026-12-17T09:00:30Z")
        .expect_err("push is not in the read-only scope");
    assert!(matches!(err, DoorError::NotInScope { .. }));

    for record in door.audit() {
        let span = credential_span(record, "abcd1234abcd1234");
        assert_eq!(
            store.append(&span).expect("the audit span appends"),
            AppendStatus::Appended
        );
    }

    let spans = store.fleet_spans();
    let granted = spans
        .iter()
        .find(|s| s.kind == "credential_granted")
        .expect("the grant span is in the trace");
    assert_eq!(granted.run, Some(7));
    assert_eq!(
        granted.attrs.get("credential_set").and_then(|v| v.as_str()),
        Some("agent_read")
    );
    assert_eq!(
        granted
            .attrs
            .get("credential_action")
            .and_then(|v| v.as_str()),
        Some("credential_granted")
    );
    assert!(granted.attrs.get("denial_reason").is_none());

    let denied = spans
        .iter()
        .find(|s| s.kind == "credential_denied")
        .expect("the denial span is in the trace");
    assert_eq!(denied.run, Some(7));
    assert_eq!(
        denied.attrs.get("credential_set").and_then(|v| v.as_str()),
        Some("agent_read")
    );
    assert_eq!(
        denied
            .attrs
            .get("credential_action")
            .and_then(|v| v.as_str()),
        Some("credential_denied")
    );
    assert_eq!(
        denied.attrs.get("denial_reason").and_then(|v| v.as_str()),
        Some("credential_not_in_scope")
    );

    // Nothing a value ever showed up on the disk: the whole trace file
    // names sets and reasons only.
    let fleet_dir = home.path.join("traces").join("_fleet");
    let fleet_files: Vec<PathBuf> = std::fs::read_dir(fleet_dir)
        .expect("the fleet trace files exist")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    assert!(!fleet_files.is_empty());
    for file in fleet_files {
        let text = std::fs::read_to_string(&file).expect("the trace file reads");
        assert!(
            !text.contains("read-token"),
            "{} carries a credential value",
            file.display()
        );
    }
}
