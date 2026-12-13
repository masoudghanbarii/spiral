//! `spiral owner` — the operator edge of the account directory (issue
//! #126): add, remove and show the accounts the factory's `owner`
//! resolution validates against. Every account is one member of the
//! directory with its opaque numeric id (the account system's, carried
//! but never surfaced), the email the factory speaks (the portable
//! spelling — never a bare id), the display name, and the three
//! conditions resolution checks: account type (only a human may own
//! work), membership status (active) and subscription connection
//! (connected).
//!
//! The directory lives under the spiral home's `owner_directory/`;
//! `--home <dir>` redirects it (the tests' and a relocated home's mode).
//! Every mutation takes the row lock and persists atomically; a
//! duplicate email or id is refused with a named message. Exits 0 on
//! success, 1 on I/O or a held row lock, 2 on usage or validation
//! failures.

use serde_json::json;
use spiral_core::owners::{
    is_email, Account, AccountDirectory, AccountType, Connection, MemberStatus,
};
use spiral_store::owner_directory::{OwnerDirectory, OwnerStoreError};

/// The `spiral owner` usage, printed on a bare or mistyped verb.
const OWNER_USAGE: &str =
    "usage: spiral owner add <email> --id <opaque-id> [--name <display-name>] \
[--type human|bot|service] [--status active|inactive] [--disconnected] [--home <dir>]
       spiral owner remove <email> [--home <dir>]
       spiral owner show [--home <dir>]

the account directory (issue #126): the accounts the target `owner`
resolution validates against — one row per account, keyed by its email
(the portable spelling the factory serialises; an opaque internal id is
never accepted as an owner). `add` records one account (a duplicate
email or id is refused), with the account's type (default human; only
a human may own work), its membership (default active) and its
subscription connection (default connected; --disconnected records it
unconnected), `remove` takes one out by email, `show` prints the
directory as one JSON line. The directory is the resolution's only
fact source: an email absent here resolves as unknown, and a target
whose owner does not resolve is refused at intake with the named
reason. Exits 0 on success, 1 on I/O or a held row lock (busy is
retryable), 2 on usage or validation failures

";

/// Run one `owner` verb; returns the process exit code.
pub fn run(argv: &[String]) -> i32 {
    match argv.first().map(String::as_str) {
        Some("add") => add_cmd(&argv[1..]),
        Some("remove") => remove_cmd(&argv[1..]),
        Some("show") => show_cmd(&argv[1..]),
        _ => {
            eprint!("{OWNER_USAGE}");
            2
        }
    }
}

/// Pull `--flag <value>` out of argv, removing both.
fn take_flag(argv: &[String], flag: &str) -> Option<String> {
    argv.iter()
        .position(|a| a == flag)
        .and_then(|i| argv.get(i + 1).cloned())
}

/// Pull a boolean switch (`--connected` / `--disconnected`) out.
fn has_switch(argv: &[String], switch: &str) -> bool {
    argv.iter().any(|a| a == switch)
}

/// The positionals — every token that is neither a known value-flag nor
/// its value nor a boolean switch.
fn positional(argv: &[String]) -> Vec<String> {
    let value_flags = ["--home", "--id", "--name", "--type", "--status"];
    let switches = ["--disconnected"];
    let mut out = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        if value_flags.contains(&argv[i].as_str()) {
            i += 2;
        } else if switches.contains(&argv[i].as_str()) {
            i += 1;
        } else {
            out.push(argv[i].clone());
            i += 1;
        }
    }
    out
}

/// An unrecognized flag lands in the positionals (the assignment CLI's
/// rule): the arity check then refuses with the usage.
///
/// The store from `--home` or the standard spiral home.
fn open_store(argv: &[String]) -> Result<OwnerDirectory, i32> {
    let home = match take_flag(argv, "--home") {
        Some(dir) => std::path::PathBuf::from(dir),
        None => spiral_store::trace::spiral_home(),
    };
    OwnerDirectory::open(&home).map_err(|e| {
        eprintln!("spiral owner: cannot open the account directory: {e}");
        1
    })
}

/// The store's error: I/O and a held row lock are retryable (1), a
/// refused shape or duplicate is a validation failure (2).
fn fail(e: &OwnerStoreError) -> i32 {
    eprintln!("spiral owner: {e}");
    match e {
        OwnerStoreError::Refused(_) => 2,
        _ => 1,
    }
}

/// A validation refusal: the message and exit 2.
fn refused(message: &str) -> i32 {
    eprintln!("spiral owner: {message}");
    2
}

fn add_cmd(argv: &[String]) -> i32 {
    let args = positional(argv);
    if args.len() != 1 {
        eprint!("{OWNER_USAGE}");
        return 2;
    }
    let email = args[0].clone();
    if !is_email(&email) {
        return refused(&format!(
            "{email:?} is not an email address; use an email address (the form person@example.com)"
        ));
    }
    let Some(id_text) = take_flag(argv, "--id") else {
        eprint!("{OWNER_USAGE}");
        return 2;
    };
    let Ok(id) = id_text.parse::<u64>() else {
        return refused(&format!("--id {id_text:?} is not a non-negative number"));
    };
    let account_type = match take_flag(argv, "--type").as_deref() {
        None => AccountType::Human,
        Some(kind) => match AccountType::from_name(kind) {
            Some(kind) => kind,
            None => return refused("--type is one of human/bot/service"),
        },
    };
    let member_status = match take_flag(argv, "--status").as_deref() {
        None => MemberStatus::Active,
        Some(status) => match MemberStatus::from_name(status) {
            Some(status) => status,
            None => return refused("--status is one of active/inactive"),
        },
    };
    let connection = if has_switch(argv, "--disconnected") {
        Connection::Disconnected
    } else {
        Connection::Connected
    };
    let display_name = match take_flag(argv, "--name") {
        Some(name) => name,
        None => {
            // The email's local part, the natural human short form.
            email.split('@').next().unwrap_or(&email).to_string()
        }
    };
    let store = match open_store(argv) {
        Ok(store) => store,
        Err(code) => return code,
    };
    let account = Account {
        id,
        email: email.clone(),
        display_name,
        account_type,
        member_status,
        connection,
    };
    match store.add(account) {
        Ok(()) => {
            println!("{}", json!({ "added": email, "id": id }));
            0
        }
        Err(e) => fail(&e),
    }
}

fn remove_cmd(argv: &[String]) -> i32 {
    let args = positional(argv);
    if args.len() != 1 {
        eprint!("{OWNER_USAGE}");
        return 2;
    }
    let email = args[0].clone();
    let store = match open_store(argv) {
        Ok(store) => store,
        Err(code) => return code,
    };
    match store.remove(&email) {
        Ok(true) => {
            println!("{}", json!({ "removed": email }));
            0
        }
        Ok(false) => refused(&format!(
            "no account carries the email {email:?}; nothing was removed"
        )),
        Err(e) => fail(&e),
    }
}

fn show_cmd(argv: &[String]) -> i32 {
    let store = match open_store(argv) {
        Ok(store) => store,
        Err(code) => return code,
    };
    match store.accounts() {
        Ok(accounts) => match AccountDirectory::build(accounts) {
            Ok(directory) => {
                println!("{}", json!({ "accounts": directory.accounts() }));
                0
            }
            Err(message) => refused(&message),
        },
        Err(e) => fail(&e),
    }
}
