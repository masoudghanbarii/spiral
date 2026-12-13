//! `spiral assignment` — the operator edge of the agent-assignment
//! rotation (issue #107): add, remove and reorder the rotation's
//! members, and read the state. Every mutation takes the row lock,
//! re-checks the snapshot's revision against the fresh state
//! (optimistic concurrency — two operators editing at once: one wins,
//! the other is refused with a clear message), validates at mutation
//! time (connected subscription, non-empty id and credential, no
//! duplicates, never an empty roster), and persists the state before
//! the command answers.
//!
//! The state lives under the spiral home's `assignment/` directory;
//! `--home <dir>` redirects it (the tests' and a relocated home's
//! mode). Exits 0 on success, 1 on I/O or a held row lock, 2 on usage
//! or validation errors.

use serde_json::json;
use spiral_core::assignment::{AgentMember, AssignmentError, RotationState};
use spiral_store::assignment_store::{AssignmentStore, AssignmentStoreError};
use spiral_store::trace::spiral_home;

/// The `spiral assignment` usage, printed on a bare or mistyped verb.
const ASSIGNMENT_USAGE: &str = "usage: spiral assignment add <agent-id> --credential <credential-id> [--home <dir>]\n       spiral assignment remove <agent-id> [--home <dir>]\n       spiral assignment reorder <agent-1> <agent-2> ... [--home <dir>]\n       spiral assignment show [--home <dir>]\n\nthe agent-assignment rotation (issue #107): add a member (its\nsubscription must be connected; the credential id is required and\nunique per member), remove one (the roster never empties — the last\nmember stays), reorder the whole roster (the order names every member\nexactly once), or show the state as one JSON line. The runner pins\nevery dequeued run to the rotation's next eligible agent, round-robin,\nand the run's credential lease rides that agent's credential. Exits 0\non success, 1 on I/O or a held row lock (busy is retryable), 2 on\nusage or validation failures\n";

/// The dispatch: `spiral assignment <verb> ...`.
pub fn run(argv: &[String]) -> i32 {
    match argv.first().map(String::as_str) {
        Some("add") => add_cmd(&argv[1..]),
        Some("remove") => remove_cmd(&argv[1..]),
        Some("reorder") => reorder_cmd(&argv[1..]),
        Some("show") => show_cmd(&argv[1..]),
        _ => {
            eprint!("{ASSIGNMENT_USAGE}");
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

fn positional(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        let consumes_value = argv[i] == "--home" || argv[i] == "--credential";
        if consumes_value {
            i += 2;
        } else {
            out.push(argv[i].clone());
            i += 1;
        }
    }
    out
}

/// The store from `--home` or the standard spiral home.
fn open_store(argv: &[String]) -> Result<AssignmentStore, i32> {
    let home = match take_flag(argv, "--home") {
        Some(dir) => std::path::PathBuf::from(dir),
        None => spiral_home(),
    };
    AssignmentStore::open(&home).map_err(|e| {
        eprintln!("spiral assignment: cannot open the store: {e}");
        1
    })
}

/// The store's current revision — the base a CLI mutation is cut
/// against: the snapshot this process just read, nothing older.
fn base_revision(store: &AssignmentStore) -> Result<u64, i32> {
    store.state().map(|state| state.revision()).map_err(|e| {
        eprintln!("spiral assignment: cannot read the rotation state: {e}");
        1
    })
}

fn fail(e: &AssignmentStoreError) -> i32 {
    eprintln!("spiral assignment: {e}");
    // A busy rotation is retryable, not broken: exit 1 signals the
    // caller (a script) to retry; validation errors are exit 2.
    1
}

fn refused(e: &AssignmentError) -> i32 {
    eprintln!("spiral assignment: {e}");
    2
}

fn add_cmd(argv: &[String]) -> i32 {
    let args = positional(argv);
    if args.len() != 1 {
        eprint!("{ASSIGNMENT_USAGE}");
        return 2;
    }
    let Some(credential) = take_flag(argv, "--credential") else {
        eprint!("{ASSIGNMENT_USAGE}");
        return 2;
    };
    let store = match open_store(argv) {
        Ok(store) => store,
        Err(code) => return code,
    };
    let expected = match base_revision(&store) {
        Ok(revision) => revision,
        Err(code) => return code,
    };
    match store.mutate(expected, |state| {
        state.add_member(AgentMember::connected(&args[0], &credential), expected)
    }) {
        Ok(()) => {
            println!("{}", json!({"added": args[0], "credential": credential}));
            0
        }
        Err(AssignmentStoreError::Assignment(e)) => refused(&e),
        Err(e) => fail(&e),
    }
}

fn remove_cmd(argv: &[String]) -> i32 {
    let args = positional(argv);
    if args.len() != 1 {
        eprint!("{ASSIGNMENT_USAGE}");
        return 2;
    }
    let store = match open_store(argv) {
        Ok(store) => store,
        Err(code) => return code,
    };
    let expected = match base_revision(&store) {
        Ok(revision) => revision,
        Err(code) => return code,
    };
    match store.mutate(expected, |state| state.remove_member(&args[0], expected)) {
        Ok(()) => {
            println!("{}", json!({"removed": args[0]}));
            0
        }
        Err(AssignmentStoreError::Assignment(e)) => refused(&e),
        Err(e) => fail(&e),
    }
}

fn reorder_cmd(argv: &[String]) -> i32 {
    let args = positional(argv);
    if args.is_empty() {
        eprint!("{ASSIGNMENT_USAGE}");
        return 2;
    }
    let store = match open_store(argv) {
        Ok(store) => store,
        Err(code) => return code,
    };
    let expected = match base_revision(&store) {
        Ok(revision) => revision,
        Err(code) => return code,
    };
    match store.mutate(expected, |state| state.reorder_members(&args, expected)) {
        Ok(()) => {
            println!("{}", json!({"order": args}));
            0
        }
        Err(AssignmentStoreError::Assignment(e)) => refused(&e),
        Err(e) => fail(&e),
    }
}

fn show_cmd(argv: &[String]) -> i32 {
    let store = match open_store(argv) {
        Ok(store) => store,
        Err(code) => return code,
    };
    match store.state() {
        Ok(state) => {
            println!("{}", state_json(&state));
            0
        }
        Err(e) => fail(&e),
    }
}

/// The state as one JSON line — the operator's view of the rotation.
pub(crate) fn state_json(state: &RotationState) -> serde_json::Value {
    let members = state
        .members()
        .iter()
        .map(|m| {
            json!({
                "agent_id": m.agent_id,
                "credential": m.credential,
                "subscription_connected": m.subscription_connected,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "members": members,
        "pointer": state.pointer,
        "revision": state.revision(),
        "reserved_turn": state.reserved.as_ref().map(|r| r.agent_id.clone()),
    })
}
