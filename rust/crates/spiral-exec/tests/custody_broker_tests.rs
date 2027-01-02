//! End-to-end custody regressions (issue #697): scoped Unix socket broker
//! with per-release ownership/health re-checks, environment allowlist on
//! spawned processes, tool permission manifests, owner replacement
//! invalidation, terminal cleanup, cancellation/restart socket teardown
//! and symlink-safe worktree filesystem access.

use spiral_core::assignment::AgentMember;
use spiral_core::custody::ExpectMsg;
use spiral_core::custody::{
    is_terminal_state, CustodyTaskRecord, TaskAuthorization, ToolPermissionManifest,
};
use spiral_core::state::ItemState;
use spiral_exec::custody::{
    open_worktree_file, prepare_scoped_command, read_worktree_file, request_credential,
    request_credential_raw, scrub_command_env, write_worktree_file, CustodyBroker, CustodyError,
};
use spiral_store::assignment_store::AssignmentStore;
use spiral_store::custody::CredentialVault;
use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

struct Harness {
    rotation: Arc<AssignmentStore>,
    vault: Arc<CredentialVault>,
    broker: CustodyBroker,
    socket_root: PathBuf,
    // Dropped last so broker sockets are torn down while socket_root exists.
    _tmp: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("sc7")
            .tempdir()
            .expect_msg("temp dir");
        let rotation = Arc::new(
            AssignmentStore::open_dir(&tmp.path().join("rotation"))
                .expect_msg("assignment store opens"),
        );
        let rev = rotation.state().expect_msg("unwrap").revision();
        rotation
            .mutate(rev, |s| {
                s.add_member(AgentMember::connected("member-a", "cred-a"), s.revision)
            })
            .expect_msg("add member-a");
        let rev = rotation.state().expect_msg("unwrap").revision();
        rotation
            .mutate(rev, |s| {
                s.add_member(AgentMember::connected("member-b", "cred-b"), s.revision)
            })
            .expect_msg("add member-b");

        let vault =
            Arc::new(CredentialVault::open(&tmp.path().join("vault")).expect_msg("vault opens"));
        let socket_root = tmp.path().join("socks");
        let broker = CustodyBroker::new(
            vault.clone(),
            &tmp.path().join("tasks"),
            &socket_root,
            rotation.clone(),
        )
        .expect_msg("broker starts");

        Self {
            rotation,
            vault,
            broker,
            socket_root,
            _tmp: tmp,
        }
    }

    fn set_member_state(&self, member_id: &str, connected: bool) {
        let rev = self.rotation.state().expect_msg("unwrap").revision();
        self.rotation
            .mutate(rev, |s| {
                if let Some(m) = s.members.iter_mut().find(|m| m.agent_id == member_id) {
                    m.subscription_connected = connected;
                }
                Ok(())
            })
            .expect_msg("mutate member connection state");
    }
}

#[test]
fn broker_releases_over_socket_until_member_deprovisioned_or_disconnected() {
    let h = Harness::new();
    h.broker
        .store_member_credential("member-a", "cred-a", "secret-token-a")
        .expect_msg("unwrap");

    let disp = h
        .broker
        .dispatch_task("task-1", "member-a", ToolPermissionManifest::builder())
        .expect_msg("dispatch binds socket");
    assert!(disp.socket_path.exists(), "per-task socket created");

    // Initial socket release works.
    let got =
        request_credential(&disp.socket_path, Some("task-1")).expect_msg("credential released");
    assert_eq!(got, "secret-token-a");

    // A request claiming to be another task over this socket is refused.
    assert!(matches!(
        request_credential(&disp.socket_path, Some("task-other")),
        Err(CustodyError::Denied(_))
    ));

    // Connection health re-check at release point (member still present,
    // subscription disconnected): refused without any terminal transition.
    h.set_member_state("member-a", false);
    let raw =
        request_credential_raw(&disp.socket_path, Some("task-1")).expect_msg("broker responds");
    assert_eq!(raw["ok"], serde_json::json!(false));
    assert!(matches!(
        request_credential(&disp.socket_path, None),
        Err(CustodyError::Denied(_))
    ));
    h.set_member_state("member-a", true);
    assert!(request_credential(&disp.socket_path, None).is_ok());

    // Deprovision (remove) the member from the rotation WITHOUT touching
    // the task record first: the next socket release must still be denied
    // because the broker re-checks ownership at every release.
    let rev = h.rotation.state().expect_msg("unwrap").revision();
    h.rotation
        .mutate(rev, |s| s.remove_member("member-a", s.revision))
        .expect_msg("remove member-a");
    assert!(matches!(
        request_credential(&disp.socket_path, Some("task-1")),
        Err(CustodyError::Denied(_))
    ));
}

#[test]
fn broker_rejects_replacement_member_with_different_credential_ownership() {
    let h = Harness::new();
    h.broker
        .store_member_credential("member-a", "cred-a", "secret-token-a")
        .expect_msg("unwrap");
    let disp = h
        .broker
        .dispatch_task("task-own", "member-a", ToolPermissionManifest::builder())
        .expect_msg("unwrap");
    assert!(request_credential(&disp.socket_path, None).is_ok());

    // Replace member-a's bound credential under the same agent_id (owner
    // rotation): member exists and is connected, but no longer owns the
    // credential the task was bound to.
    let rev = h.rotation.state().expect_msg("unwrap").revision();
    h.rotation
        .mutate(rev, |s| {
            if let Some(m) = s.members.iter_mut().find(|m| m.agent_id == "member-a") {
                m.credential = "cred-replacement".to_string();
            }
            Ok(())
        })
        .expect_msg("unwrap");

    assert!(matches!(
        request_credential(&disp.socket_path, None),
        Err(CustodyError::Denied(_))
    ));
}

#[test]
fn owner_replacement_invalidates_all_bound_tasks_clears_ciphertext_and_sockets() {
    let h = Harness::new();
    h.broker
        .store_member_credential("member-a", "cred-a", "secret-a")
        .expect_msg("unwrap");
    h.broker
        .store_member_credential("member-b", "cred-b", "secret-b")
        .expect_msg("unwrap");

    let a1 = h
        .broker
        .dispatch_task("task-a1", "member-a", ToolPermissionManifest::builder())
        .expect_msg("unwrap");
    // Additional pre-existing in-flight runs pinned to member-a (e.g.
    // admitted before exclusive custody claims or on parallel turns).
    for extra in ["task-a2", "task-a3"] {
        h.broker
            .tasks()
            .put_task(&CustodyTaskRecord::new(
                extra,
                "member-a",
                ItemState::Verifying,
                TaskAuthorization {
                    credential_id: "cred-a".into(),
                    vault_key: "member-a".into(),
                    socket_path: h
                        .broker
                        .socket_path_for(extra)
                        .to_string_lossy()
                        .into_owned(),
                    lease_id: None,
                },
                ToolPermissionManifest::builder(),
            ))
            .expect_msg("unwrap");
    }
    let b1 = h
        .broker
        .dispatch_task("task-b1", "member-b", ToolPermissionManifest::builder())
        .expect_msg("unwrap");
    assert!(h.vault.has_ciphertext("member-a"));

    // Replace member-a in the rotation roster and notify custody.
    let rev = h.rotation.state().expect_msg("unwrap").revision();
    h.rotation
        .mutate(rev, |s| {
            s.remove_member("member-a", s.revision)?;
            s.add_member(AgentMember::connected("member-a", "cred-a-v2"), s.revision)
        })
        .expect_msg("replace member-a in rotation");

    let invalidated = h
        .broker
        .on_owner_replaced("member-a")
        .expect_msg("invalidate owner");
    assert_eq!(
        invalidated.len(),
        3,
        "all three in-flight tasks bound to a invalidated"
    );
    assert!(!invalidated.contains(&"task-b1".to_string()));

    for task_id in ["task-a1", "task-a2", "task-a3"] {
        let rec = h
            .broker
            .tasks()
            .get_task(task_id)
            .expect_msg("unwrap")
            .expect_msg("unwrap");
        assert_eq!(
            rec.state,
            ItemState::Failed,
            "{task_id} failed on owner replacement"
        );
        assert!(rec.authorization.is_none(), "{task_id} auth fields cleared");
        assert!(
            rec.assigned_member_id.is_none(),
            "{task_id} stale member cleared"
        );
    }

    // No ciphertext remains for the replaced member, its sockets are gone,
    // and member-b is completely untouched.
    assert!(
        !h.vault.has_ciphertext("member-a"),
        "no member-a ciphertext remains"
    );
    assert_eq!(h.vault.ciphertext_for("member-a"), Some(String::new()));
    assert!(!a1.socket_path.exists(), "member-a socket torn down");
    assert!(!h.broker.socket_path_for("task-a2").exists());
    assert!(h.vault.has_ciphertext("member-b"));
    assert!(
        b1.socket_path.exists(),
        "unrelated member's socket untouched"
    );
    assert!(request_credential(&b1.socket_path, None).is_ok());
}

#[test]
fn concurrent_dispatch_of_same_member_admits_exactly_one() {
    let h = Harness::new();
    h.broker
        .store_member_credential("member-a", "cred-a", "secret-a")
        .expect_msg("unwrap");
    let broker = &h.broker;
    let (a, b) = std::thread::scope(|scope| {
        let one = scope.spawn(move || {
            broker.dispatch_task("task-race-1", "member-a", ToolPermissionManifest::builder())
        });
        let two = scope.spawn(move || {
            broker.dispatch_task("task-race-2", "member-a", ToolPermissionManifest::builder())
        });
        (
            one.join().expect_msg("unwrap"),
            two.join().expect_msg("unwrap"),
        )
    });
    assert!(
        (a.is_ok()) ^ (b.is_ok()),
        "exactly one concurrent dispatch succeeds, got {a:?} / {b:?}"
    );
}

#[test]
fn dispatched_agent_environment_has_no_socket_path_or_secret() {
    let h = Harness::new();
    h.broker
        .store_member_credential("member-a", "cred-a", "leak-me-secret")
        .expect_msg("unwrap");
    let disp = h
        .broker
        .dispatch_task("task-env", "member-a", ToolPermissionManifest::builder())
        .expect_msg("unwrap");
    let socket_str = disp.socket_path.to_string_lossy().into_owned();

    // Spawn a real child process through the dispatch environment scrubber
    // with explicit poisoned variables set on the Command (simulating
    // inherited daemon state) and inspect the child's actual environment.
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "env"])
        .env("SPIRAL_CREDENTIAL_SOCKET", &socket_str)
        .env("CREDENTIAL_SOCKET", &socket_str)
        .env("SSH_AUTH_SOCK", &socket_str)
        .env("ANTHROPIC_API_KEY", "sk-ant-leak")
        .env("OWNER_SUBSCRIPTION_TOKEN", "leak-me-secret")
        .env("SPIRAL_MASTER_KEY", "master-key-leak")
        .env("MY_RANDOM_SECRET", "custom-secret-leak")
        .env("SPIRAL_RUN_ID", "4242");
    scrub_command_env(&mut cmd);
    let out = cmd.output().expect_msg("run child env");
    assert!(out.status.success());
    let child_env = String::from_utf8_lossy(&out.stdout).to_string();
    let vars: Vec<(String, String)> = child_env
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

    assert!(
        vars.iter().any(|(k, _)| k == "PATH"),
        "allowlist keeps PATH"
    );
    assert!(vars
        .iter()
        .any(|(k, v)| k == "SPIRAL_RUN_ID" && v == "4242"));
    for (name, value) in &vars {
        let upper = name.to_uppercase();
        for marker in [
            "TOKEN",
            "KEY",
            "SECRET",
            "PASSWORD",
            "CREDENTIAL",
            "OAUTH",
            "SOCKET",
        ] {
            assert!(
                !upper.contains(marker),
                "credential-shaped var leaked: {name}"
            );
        }
        assert!(!value.contains(&socket_str), "socket path leaked in {name}");
        assert!(!value.contains("leak-me-secret"), "secret leaked in {name}");
        assert!(!value.contains("sk-ant-leak"), "api key leaked in {name}");
    }

    // Manifest enforcement + env filtering on scoped command preparation.
    let manifest = ToolPermissionManifest::verifier();
    assert!(prepare_scoped_command("sh", &["-c", "true"], Path::new("/tmp"), &manifest).is_err());

    let builder_manifest = ToolPermissionManifest::builder();
    let worktree = h.socket_root.parent().expect_msg("unwrap").join("wt");
    fs::create_dir_all(&worktree).expect_msg("unwrap");
    let mut scoped = prepare_scoped_command("sh", &["-c", "env"], &worktree, &builder_manifest)
        .expect_msg("allowed shell command builds under builder manifest");
    scoped.env("AWS_SECRET_ACCESS_KEY", "aws-leak");
    // Explicit AWS var is filtered both by credential marker and by
    // non-cloud manifest scope when applied via manifest.filter_env.
    let filtered = builder_manifest.filter_env(vec![("AWS_FOO".into(), "1".into())]);
    assert!(
        filtered.is_empty(),
        "AWS vars filtered when aws tool not permitted"
    );
    let out = scoped.output().expect_msg("run scoped command");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("SPIRAL_CREDENTIAL_SOCKET"));
    assert!(!stdout.contains(&socket_str));
}

#[test]
fn pilot_config_cache_through_broker_parses_once_over_many_releases() {
    let h = Harness::new();
    let cfg_path = h
        .socket_root
        .parent()
        .expect_msg("unwrap")
        .join("pilot.json");
    fs::write(&cfg_path, r#"{"env":{"REGION":"us-east-1"}}"#).expect_msg("unwrap");
    let cache = Arc::new(spiral_store::custody::PilotConfigCache::new(&cfg_path));
    h.broker.set_config_cache(cache.clone());

    h.broker
        .store_member_credential("member-a", "cred-a", "secret-a")
        .expect_msg("unwrap");
    let disp = h
        .broker
        .dispatch_task("task-cache", "member-a", ToolPermissionManifest::builder())
        .expect_msg("unwrap");
    for _ in 0..200 {
        assert_eq!(
            request_credential(&disp.socket_path, None).expect_msg("unwrap"),
            "secret-a"
        );
    }
    assert!(cache.parse_count() <= 1, "config parsed at most once");
}

#[test]
fn all_terminal_states_clear_task_auth_vault_ciphertext_and_socket() {
    let h = Harness::new();
    let states = [
        ("merged", ItemState::Merged),
        ("closed", ItemState::Closed),
        ("failed", ItemState::Failed),
        ("parked", ItemState::Parked),
        ("rolled_back", ItemState::RolledBack),
    ];
    for (label, state) in states {
        assert!(is_terminal_state(state));
        h.broker
            .store_member_credential("member-a", "cred-a", "secret-for-terminal-test")
            .expect_msg("unwrap");
        let task_id = format!("task-{label}");
        let disp = h
            .broker
            .dispatch_task(&task_id, "member-a", ToolPermissionManifest::builder())
            .expect_msg("unwrap");
        assert!(disp.socket_path.exists());
        assert!(request_credential(&disp.socket_path, None).is_ok());

        let rec = h
            .broker
            .transition_task(&task_id, state)
            .expect_msg("terminal transition");
        assert_eq!(rec.state, state);
        assert!(rec.authorization.is_none(), "{label}: auth fields cleared");
        assert!(rec.assigned_member_id.is_none());

        let persisted = h
            .broker
            .tasks()
            .get_task(&task_id)
            .expect_msg("unwrap")
            .expect_msg("unwrap");
        assert!(persisted.authorization.is_none());
        assert!(persisted.assigned_member_id.is_none());
        assert!(!disp.socket_path.exists(), "{label}: socket file removed");
        assert!(
            !h.vault.has_ciphertext("member-a"),
            "{label}: vault ciphertext cleared"
        );
    }
}

#[test]
fn non_terminal_transition_preserves_authorization_until_terminal() {
    let h = Harness::new();
    h.broker
        .store_member_credential("member-a", "cred-a", "secret-a")
        .expect_msg("unwrap");
    let disp = h
        .broker
        .dispatch_task("task-live", "member-a", ToolPermissionManifest::builder())
        .expect_msg("unwrap");
    let rec = h
        .broker
        .transition_task("task-live", ItemState::Verifying)
        .expect_msg("unwrap");
    assert!(rec.authorization.is_some());
    assert!(disp.socket_path.exists());
    assert!(request_credential(&disp.socket_path, None).is_ok());
}

#[test]
fn symlink_attacks_and_traversal_cannot_escape_worktree() {
    let tmp = tempfile::tempdir().expect_msg("unwrap");
    let worktree = tmp.path().join("worktree");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&worktree).expect_msg("unwrap");
    fs::create_dir_all(&outside).expect_msg("unwrap");
    fs::create_dir_all(worktree.join("src")).expect_msg("unwrap");

    let outside_file = outside.join("secret.txt");
    fs::write(&outside_file, b"original-outside-content").expect_msg("unwrap");

    // Symlink file inside worktree -> outside file.
    symlink(&outside_file, worktree.join("evil-link.txt")).expect_msg("unwrap");
    assert!(write_worktree_file(&worktree, Path::new("evil-link.txt"), b"pwned").is_err());
    assert_eq!(
        fs::read(&outside_file).expect_msg("unwrap"),
        b"original-outside-content"
    );
    assert!(open_worktree_file(&worktree, Path::new("evil-link.txt"), false, false).is_err());
    assert!(read_worktree_file(&worktree, Path::new("evil-link.txt")).is_err());

    // Symlink directory inside worktree -> outside directory.
    symlink(&outside, worktree.join("escape-dir")).expect_msg("unwrap");
    assert!(write_worktree_file(&worktree, Path::new("escape-dir/new.txt"), b"pwned").is_err());
    assert!(!outside.join("new.txt").exists());

    // Relative traversal with `..` and absolute paths are rejected.
    assert!(
        write_worktree_file(&worktree, Path::new("../outside/traversed.txt"), b"pwned").is_err()
    );
    assert!(!outside.join("traversed.txt").exists());
    assert!(write_worktree_file(&worktree, &outside_file, b"pwned").is_err());

    // Legitimate regular file operations still work inside the worktree.
    write_worktree_file(&worktree, Path::new("src/main.rs"), b"fn main() {}\n")
        .expect_msg("unwrap");
    assert_eq!(
        read_worktree_file(&worktree, Path::new("src/main.rs")).expect_msg("unwrap"),
        b"fn main() {}\n"
    );
}

#[test]
fn cancellation_and_crash_recovery_guarantee_socket_teardown() {
    let h = Harness::new();
    h.broker
        .store_member_credential("member-a", "cred-a", "secret-a")
        .expect_msg("unwrap");
    let disp = h
        .broker
        .dispatch_task("task-cancel", "member-a", ToolPermissionManifest::builder())
        .expect_msg("unwrap");
    assert!(disp.socket_path.exists());

    // Mid-run cancellation removes the socket file, clears ciphertext
    // and marks the task failed with empty authorization fields.
    h.broker
        .cancel_task("task-cancel", "operator cancelled")
        .expect_msg("unwrap");
    assert!(!disp.socket_path.exists(), "socket removed on cancellation");
    let rec = h
        .broker
        .tasks()
        .get_task("task-cancel")
        .expect_msg("unwrap")
        .expect_msg("unwrap");
    assert_eq!(rec.state, ItemState::Failed);
    assert!(rec.authorization.is_none());
    assert!(!h.vault.has_ciphertext("member-a"));

    // Simulate a crashed daemon's leftovers: an unlinked-from-registry
    // socket file plus an orphaned non-terminal task record on disk.
    let orphan_sock = h.socket_root.join("leftover-from-crash.sock");
    let orphan_listener = UnixListener::bind(&orphan_sock).expect_msg("unwrap");
    drop(orphan_listener);
    assert!(orphan_sock.exists());

    h.broker
        .store_member_credential("member-a", "cred-a", "secret-a")
        .expect_msg("unwrap");
    h.broker
        .tasks()
        .put_task(&CustodyTaskRecord::new(
            "task-crash-orphan",
            "member-a",
            ItemState::Building,
            TaskAuthorization {
                credential_id: "cred-a".into(),
                vault_key: "member-a".into(),
                socket_path: orphan_sock.to_string_lossy().into_owned(),
                lease_id: None,
            },
            ToolPermissionManifest::builder(),
        ))
        .expect_msg("unwrap");

    // Also a live task on member-b to verify manager Drop cleanup.
    h.broker
        .store_member_credential("member-b", "cred-b", "secret-b")
        .expect_msg("unwrap");
    let b_disp = h
        .broker
        .dispatch_task("task-live-b", "member-b", ToolPermissionManifest::builder())
        .expect_msg("unwrap");
    assert!(b_disp.socket_path.exists());

    let removed = h
        .broker
        .recover_after_restart()
        .expect_msg("crash recovery sweep");
    assert!(!orphan_sock.exists(), "orphan socket file removed");
    assert!(removed.iter().any(|p| p == &orphan_sock));

    // Crash recovery treats non-terminal records with no live in-process
    // worker as crashed runs: task-live-b is a live worker so it survives,
    // while a record-only task is cancelled.
    h.broker
        .tasks()
        .put_task(&CustodyTaskRecord::new(
            "task-stale-record",
            "member-b",
            ItemState::Building,
            TaskAuthorization {
                credential_id: "cred-b".into(),
                vault_key: "member-b".into(),
                socket_path: h
                    .socket_root
                    .join("stale-unbound.sock")
                    .to_string_lossy()
                    .into_owned(),
                lease_id: None,
            },
            ToolPermissionManifest::builder(),
        ))
        .expect_msg("unwrap");
    h.broker.recover_after_restart().expect_msg("unwrap");
    let stale = h
        .broker
        .tasks()
        .get_task("task-stale-record")
        .expect_msg("unwrap")
        .expect_msg("unwrap");
    assert_eq!(stale.state, ItemState::Failed);
    assert!(stale.authorization.is_none());

    // Dropping the broker tears down every live socket it still owns.
    let b_socket = b_disp.socket_path.clone();
    drop(h);
    assert!(!b_socket.exists(), "broker Drop tears down live sockets");
}
