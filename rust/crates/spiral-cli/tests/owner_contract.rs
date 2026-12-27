//! `spiral owner` end-to-end (issue #126): the operator verbs against
//! the real binary over a temp home - add, show, remove; a duplicate
//! email or id and a non-email address are validation refusals (exit
//! 2); the directory document is owner-only. No test touches the
//! network.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

/// A unique temp home per test.
fn temp_home(label: &str) -> PathBuf {
    let id = N.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "spiral-owner-cli-{}-{label}-{id}",
        std::process::id() as u64 + id * 1_000_000,
    ));
    // The system uses process ids again: an old run may have left this one.
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Run `spiral owner <args>` with `SPIRAL_HOME`/`HOME` at `home`.
fn spiral(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spiral"))
        .args(["owner"].iter().chain(args.iter()))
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
fn the_verbs_manage_the_account_directory_end_to_end() {
    let home = temp_home("verbs");
    std::fs::create_dir_all(&home).expect("the home shape");

    // A fresh directory shows the empty listing: no owner resolves.
    let show = spiral(&home, &["show"]);
    let shown = stdout_json(&show);
    assert_eq!(shown["accounts"], json!([]));

    // Add with the defaults: the email is the key, the id is the
    // opaque number, the name defaults to the email's local part.
    let added = spiral(&home, &["add", "who@example.com", "--id", "42"]);
    assert_eq!(added.status.code(), Some(0));
    assert_eq!(stdout_json(&added)["added"], json!("who@example.com"));

    // Show reads it back with the defaults spelled out.
    let shown = stdout_json(&spiral(&home, &["show"]));
    assert_eq!(
        shown["accounts"],
        json!([
            {
                "id": 42,
                "email": "who@example.com",
                "display_name": "who",
                "account_type": "human",
                "member_status": "active",
                "connection": "connected"
            }
        ])
    );

    // The flags spell the non-default shape: a bot service account.
    let bot = spiral(
        &home,
        &[
            "add",
            "bot@example.com",
            "--id",
            "7",
            "--name",
            "The Bot",
            "--type",
            "bot",
            "--status",
            "active",
            "--disconnected",
        ],
    );
    assert_eq!(bot.status.code(), Some(0));
    let shown = stdout_json(&spiral(&home, &["show"]));
    let accounts = shown
        .get("accounts")
        .and_then(Value::as_array)
        .expect("an accounts array");
    assert_eq!(accounts.len(), 2, "both accounts listed");
    assert!(
        accounts
            .iter()
            .any(|a| a["email"] == json!("bot@example.com")
                && a["account_type"] == json!("bot")
                && a["display_name"] == json!("The Bot")
                && a["connection"] == json!("disconnected")),
        "the bot is spelled as entered: {accounts:?}"
    );

    // Remove takes the account out by email; an unknown one is a
    // validation refusal (exit 2, nothing named to remove).
    let removed = spiral(&home, &["remove", "bot@example.com"]);
    assert_eq!(removed.status.code(), Some(0));
    assert_eq!(stdout_json(&removed)["removed"], json!("bot@example.com"));
    let absent = spiral(&home, &["remove", "bot@example.com"]);
    assert_eq!(absent.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&absent.stderr).contains("no account carries"),
        "the removal is refused by name: {:?}",
        String::from_utf8_lossy(&absent.stderr)
    );
    let shown = stdout_json(&spiral(&home, &["show"]));
    assert_eq!(
        shown["accounts"]
            .as_array()
            .expect("an accounts array")
            .iter()
            .filter(|a| a["email"] == json!("bot@example.com"))
            .count(),
        0,
        "the removed account is gone"
    );
}

#[test]
fn a_duplicate_email_or_id_is_refused() {
    let home = temp_home("dupes");
    std::fs::create_dir_all(&home).expect("the home shape");
    spiral(&home, &["add", "who@example.com", "--id", "1"]);

    let same_email = spiral(&home, &["add", "who@example.com", "--id", "2"]);
    assert_eq!(same_email.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&same_email.stderr).contains("already in the account directory"),
        "{:?}",
        String::from_utf8_lossy(&same_email.stderr)
    );

    let same_id = spiral(&home, &["add", "other@example.com", "--id", "1"]);
    assert_eq!(same_id.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&same_id.stderr).contains("the id 1 is already"),
        "{:?}",
        String::from_utf8_lossy(&same_id.stderr)
    );

    // Nothing extra was written by either refusal.
    let shown = stdout_json(&spiral(&home, &["show"]));
    assert_eq!(
        shown["accounts"]
            .as_array()
            .expect("an accounts array")
            .len(),
        1
    );
}

#[test]
fn the_add_refusals_spell_what_they_refuse() {
    let home = temp_home("refusals");
    std::fs::create_dir_all(&home).expect("the home shape");

    // A non-email address: the opaque-id spelling names the pitfall.
    let opaque = spiral(&home, &["add", "424242", "--id", "9"]);
    assert_eq!(opaque.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&opaque.stderr);
    assert!(
        stderr.contains("is not an email address") && stderr.contains("use an email address"),
        "{stderr:?}"
    );
    // A bare email-shaped word is refused too.
    let shapeless = spiral(&home, &["add", "who@example", "--id", "9"]);
    assert_eq!(shapeless.status.code(), Some(2));

    // The id is required, and a non-number one is refused.
    let missing_id = spiral(&home, &["add", "who@example.com"]);
    assert_eq!(missing_id.status.code(), Some(2));
    let bad_id = spiral(&home, &["add", "who@example.com", "--id", "soon"]);
    assert_eq!(bad_id.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bad_id.stderr).contains("is not a non-negative number"),
        "{:?}",
        String::from_utf8_lossy(&bad_id.stderr)
    );

    // The type and status vocabularies are the directory's.
    let bad_type = spiral(
        &home,
        &["add", "who@example.com", "--id", "9", "--type", "ai"],
    );
    assert_eq!(bad_type.status.code(), Some(2));
    let bad_status = spiral(
        &home,
        &["add", "who@example.com", "--id", "9", "--status", "paused"],
    );
    assert_eq!(bad_status.status.code(), Some(2));

    // Unknown verbs and a missing one print the usage exit 2.
    let no_args = spiral(&home, &[]);
    assert_eq!(no_args.status.code(), Some(2));
    let unknown = spiral(&home, &["rename"]);
    assert_eq!(unknown.status.code(), Some(2));

    // Nothing was written by any refusal.
    let shown = stdout_json(&spiral(&home, &["show"]));
    assert_eq!(shown["accounts"], json!([]));
}
