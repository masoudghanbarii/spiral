//! `spiral assignment` end-to-end (issue #107): the operator verbs
//! against the real binary over a temp home - show, add, reorder,
//! remove; validation refusals exit 2; a held rotation lock exits 1
//! (the retryable class); the state document is owner-only. No test
//! touches the network.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp home per test.
fn temp_home(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-assignment-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Run `spiral assignment <args>` with `SPIRAL_HOME`/`HOME` at `home`.
fn spiral(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["assignment"].iter().chain(args.iter()))
        .env("SPIRAL_HOME", home)
        .env("HOME", home)
        .env_remove("ISSUE_AGENT_DIR")
        .output()
        .expect("spiral binary runs")
}

/// The stdout JSON (one line) of a call.
fn stdout_json(out: &Output) -> Value {
    assert!(out.status.success(), "the call failed: {:?}", out);
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    serde_json::from_str(&text).expect("one JSON line on stdout")
}

#[test]
fn the_verbs_manage_the_rotation_end_to_end() {
    let home = temp_home("verbs");
    for dir in [home.join("assignment"), home.join("run-logs")] {
        std::fs::create_dir_all(&dir).expect("the home shape");
    }

    // A fresh store shows the empty rotation: unconfigured = the
    // runner's no-op posture.
    let show = spiral(&home, &["show"]);
    let state = stdout_json(&show);
    assert_eq!(state["members"], json!([]));
    assert_eq!(state["revision"], json!(0));
    assert_eq!(state["reserved_turn"], json!(null));

    // Two connected members join. The CLI always adds connected (the
    // vocabulary of this edge; a disconnected member is refused at the
    // pure layer for callers that carry the flag).
    let added = spiral(&home, &["add", "agent-a", "--credential", "cred-a"]);
    assert_eq!(stdout_json(&added)["added"], json!("agent-a"));
    spiral(&home, &["add", "agent-b", "--credential", "cred-b"]);

    // A duplicate is a validation refusal: exit 2, message on stderr,
    // revision untouched.
    let duplicate = spiral(&home, &["add", "agent-a", "--credential", "cred-a2"]);
    assert_eq!(duplicate.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already in the rotation"));

    // A reorder flips the roster: exit 0, then the order reads back.
    let reordered = spiral(&home, &["reorder", "agent-b", "agent-a"]);
    assert_eq!(
        stdout_json(&reordered)["order"],
        json!(["agent-b", "agent-a"])
    );

    let state = stdout_json(&spiral(&home, &["show"]));
    assert_eq!(
        state["members"],
        json!([
            {"agent_id": "agent-b", "credential": "cred-b", "subscription_connected": true},
            {"agent_id": "agent-a", "credential": "cred-a", "subscription_connected": true},
        ])
    );
    // add + add + reorder = revision 3 (dispatches never bump it, and
    // the failed duplicate didn't either).
    assert_eq!(state["revision"], json!(3));

    // Removing works; the last member stays (the roster never empties).
    assert!(spiral(&home, &["remove", "agent-a"]).status.success());
    assert_eq!(
        stdout_json(&spiral(&home, &["show"]))["members"][0]["agent_id"],
        json!("agent-b")
    );
    let last = spiral(&home, &["remove", "agent-b"]);
    assert_eq!(last.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&last.stderr).contains("must not be empty"));

    // The state document is owner-only on disk (ADR-0001 D12).
    let meta = std::fs::metadata(home.join("assignment/rotation.json")).expect("the document");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }
}

#[test]
fn validation_errors_exit_two_without_altering_the_roster() {
    let home = temp_home("refusals");
    std::fs::create_dir_all(home.join("assignment")).expect("the home shape");
    spiral(&home, &["add", "agent-a", "--credential", "cred-a"]);

    // An unknown member, a partial reorder, a repeated name, an empty
    // reorder - all exit 2 with the roster as it was.
    let cases: Vec<Vec<&str>> = vec![
        vec!["remove", "nobody"],
        vec!["reorder", "agent-a", "ghost"],
        vec!["reorder", "agent-a", "agent-a"],
        vec!["reorder"],
    ];
    for case in &cases {
        let out = spiral(&home, case);
        assert_eq!(
            out.status.code(),
            Some(2),
            "`{:?}` must exit 2, got {:?} (stderr {})",
            case,
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let state = stdout_json(&spiral(&home, &["show"]));
    assert_eq!(state["members"].as_array().map(Vec::len), Some(1));
    assert_eq!(state["revision"], json!(1), "refused mutations never bump");
}

#[test]
fn usage_and_unknown_verbs_exit_two_with_the_usage_text() {
    let home = temp_home("usage");

    let bare = spiral(&home, &[]);
    assert_eq!(bare.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bare.stderr).starts_with("usage: spiral assignment"));

    let unknown = spiral(&home, &["promote"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown.stderr).starts_with("usage: spiral assignment"));
}

#[test]
fn a_held_rotation_lock_exits_one_the_retryable_class() {
    let home = temp_home("busy");
    std::fs::create_dir_all(home.join("assignment")).expect("the home shape");
    spiral(&home, &["add", "agent-a", "--credential", "cred-a"]);

    // The TEST process holds the flock in another process's world -
    // the lock file's fd is kernel-held, exactly what a concurrent
    // daemon or CLI does. The subprocess answers Busy at once (it
    // never blocks) with exit 1, the retryable class.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false) // the lock file's content and length never matter
        .open(home.join("assignment/lock"))
        .expect("the lock file");
    lock.try_lock().expect("the test holds the flock");

    let busy = spiral(&home, &["add", "agent-b", "--credential", "cred-b"]);
    assert_eq!(
        busy.status.code(),
        Some(1),
        "busy is exit 1 (retryable), stderr {}",
        String::from_utf8_lossy(&busy.stderr)
    );
    assert!(String::from_utf8_lossy(&busy.stderr).contains("busy"));

    // The holder releases: the same mutation goes through.
    drop(lock);
    assert!(spiral(&home, &["add", "agent-b", "--credential", "cred-b"])
        .status
        .success());
}
