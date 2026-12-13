//! `spiral automation` — the CLI edge of the declarative automation
//! lifecycle (issue #101): `validate`, `plan`, `apply` under a plan
//! token, `show`, batched credential validation and rotation, ownership
//! reversal, and the api-side refresh and view sync.
//!
//! The store does the I/O; this module parses argv, prints one JSON
//! line per outcome and exits with a status: 0 success, 1 an I/O or
//! busy failure, 2 a usage/validation failure, 3 a fold the engine
//! refused (stale token, revision conflict, unconfirmed deletion) or a
//! view sync that would drop an unrepresentable graph change.

use serde_json::json;
use spiral_core::automation::{
    read_document_with_report, validate, ApplyError, AutomationDoc, BindingSpec,
};
use spiral_store::automation_store::{AutomationStore, StoreError};
use spiral_store::trace::spiral_home;

/// The `spiral automation` usage, printed on a bare or mistyped verb.
const AUTOMATION_USAGE: &str = "usage: spiral automation validate <file>\n       spiral automation plan <file>\n       spiral automation apply <file> --token <token>\n       spiral automation show\n       spiral automation credentials-validate <ref>...\n       spiral automation credentials-rotate <id> --fingerprint <fingerprint>\n       spiral automation reverse-owner <name>\n       spiral automation refresh <file>\n       spiral automation sync-views <view> <automation>...\n\nthe declarative automation lifecycle (issue #101): validate a YAML\ndocument, plan and apply it under a plan token (apply re-derives the\ntoken, so any drift between plan and apply is refused), show the live\nstate, batch-validate or rotate credentials, reverse an ownership\nmigration, merge freshly-discovered bindings (a refresh never touches\na pinned binding), or fold an api-side view sync; exits 0 on success,\n1 on I/O or a held row lock, 2 on usage or validation failures, 3 on\na refused fold\n";

/// The dispatch: `spiral automation <verb> ...`.
pub fn run(argv: &[String]) -> i32 {
    match argv.first().map(String::as_str) {
        Some("validate") => validate_cmd(&argv[1..]),
        Some("plan") => plan_cmd(&argv[1..]),
        Some("apply") => apply_cmd(&argv[1..]),
        Some("show") => match show_cmd() {
            Ok(()) => 0,
            Err(error) => fail(&error, 1),
        },
        Some("credentials-validate") => credentials_validate_cmd(&argv[1..]),
        Some("credentials-rotate") => credentials_rotate_cmd(&argv[1..]),
        Some("reverse-owner") => reverse_owner_cmd(&argv[1..]),
        Some("refresh") => refresh_cmd(&argv[1..]),
        Some("sync-views") => sync_views_cmd(&argv[1..]),
        _ => {
            eprint!("{AUTOMATION_USAGE}");
            2
        }
    }
}

fn open_store() -> Result<AutomationStore, String> {
    AutomationStore::open(spiral_home())
        .map_err(|error| format!("cannot open the automation store: {error}"))
}

/// Read, parse and validate an automation YAML document, surfacing the
/// parse-side migrations on stderr: legacy node names and the
/// deduplication of identical automations (issue #101).
fn read_doc(path: &str) -> Result<AutomationDoc, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("cannot read {path}: {error}"))?;
    let (doc, report) = read_document_with_report(&text)
        .map_err(|error| format!("cannot parse {path}: {error}"))?;
    validate(&doc).map_err(|error| format!("{path}: {error}"))?;
    for (legacy, current) in &report.migrated_nodes {
        eprintln!("migrated legacy node name `{legacy}` to `{current}`");
    }
    for name in &report.deduplicated {
        eprintln!("deduplicated automation `{name}` (identical in more than one view)");
    }
    Ok(doc)
}

/// Print a failure with the status it maps to.
fn fail(error: &str, status: i32) -> i32 {
    eprintln!("spiral automation: {error}");
    status
}

/// The exit status a store error maps to: a refused fold is 3, a
/// validation problem 2, I/O and a held lock 1.
fn status_of(error: &StoreError) -> i32 {
    match error {
        StoreError::Apply(
            ApplyError::Stale(_) | ApplyError::Conflict { .. } | ApplyError::NotExecutable(_),
        )
        | StoreError::Sync(_) => 3,
        StoreError::Apply(ApplyError::Invalid(_))
        | StoreError::UnknownCredentials(_)
        | StoreError::UnknownCredential(_) => 2,
        StoreError::Busy(_) | StoreError::Io(_) => 1,
    }
}

fn refused(error: StoreError) -> i32 {
    let status = status_of(&error);
    fail(&error.to_string(), status)
}

/// `spiral automation validate <file>`: the parse and validation gates,
/// with nothing planned or applied.
fn validate_cmd(argv: &[String]) -> i32 {
    let Some(path) = argv.first() else {
        eprint!("{AUTOMATION_USAGE}");
        return 2;
    };
    let doc = match read_doc(path) {
        Ok(doc) => doc,
        Err(error) => return fail(&error, 2),
    };
    println!(
        "{}",
        json!({
            "ok": true,
            "automations": doc.automations.len(),
            "delete_confirm": doc.delete_confirm.len(),
        })
    );
    0
}

/// `spiral automation plan <file>`: the structured plan, one JSON line,
/// with the token `apply` requires.
fn plan_cmd(argv: &[String]) -> i32 {
    let Some(path) = argv.first() else {
        eprint!("{AUTOMATION_USAGE}");
        return 2;
    };
    let doc = match read_doc(path) {
        Ok(doc) => doc,
        Err(error) => return fail(&error, 2),
    };
    let store = match open_store() {
        Ok(store) => store,
        Err(error) => return fail(&error, 1),
    };
    match store.plan(&doc) {
        Ok(plan) => match serde_json::to_string(&plan) {
            Ok(line) => {
                println!("{line}");
                0
            }
            Err(error) => fail(&format!("cannot serialize the plan: {error}"), 1),
        },
        Err(error) => refused(error),
    }
}

/// `spiral automation apply <file> --token <token>`: the fold under the
/// row lock, then the monitor diff provisioning must realize. Exit 3
/// when the fold refuses the token or the document.
fn apply_cmd(argv: &[String]) -> i32 {
    let Some(path) = argv.first() else {
        eprint!("{AUTOMATION_USAGE}");
        return 2;
    };
    let Some(token) = flag_value(argv, "--token") else {
        return fail(
            "apply needs --token <token> (spiral automation plan prints it)",
            2,
        );
    };
    let doc = match read_doc(path) {
        Ok(doc) => doc,
        Err(error) => return fail(&error, 2),
    };
    let store = match open_store() {
        Ok(store) => store,
        Err(error) => return fail(&error, 1),
    };
    match store.apply(&token, &doc) {
        Ok(outcome) => {
            println!(
                "{}",
                json!({
                    "applied": true,
                    "base_revision": outcome.revision,
                    "revision": store_state_revision(&store),
                    "actions": outcome.plan.actions.len(),
                    "monitors": {
                        "install": outcome.monitors.install,
                        "retire": outcome.monitors.retire,
                    },
                })
            );
            0
        }
        Err(error) => refused(error),
    }
}

fn store_state_revision(store: &AutomationStore) -> u64 {
    store.state().map(|state| state.revision).unwrap_or(0)
}

/// The value of a `--flag <value>` pair in an argument list.
fn flag_value(argv: &[String], key: &str) -> Option<String> {
    argv.iter()
        .position(|arg| arg == key)
        .and_then(|index| argv.get(index + 1).cloned())
}

/// `spiral automation show`: the live state, pretty JSON.
fn show_cmd() -> Result<(), String> {
    let store = open_store()?;
    let state = store.state().map_err(|error| error.to_string())?;
    let line = serde_json::to_string_pretty(&state)
        .map_err(|error| format!("cannot serialize the state: {error}"))?;
    println!("{line}");
    Ok(())
}

/// `spiral automation credentials-validate <ref>...`: the index is read
/// exactly once no matter how many refs arrive (issue #101); the count
/// of index reads is printed with the verdict.
fn credentials_validate_cmd(argv: &[String]) -> i32 {
    if argv.is_empty() {
        eprint!("{AUTOMATION_USAGE}");
        return 2;
    }
    let refs: Vec<String> = argv.to_vec();
    let store = match open_store() {
        Ok(store) => store,
        Err(error) => return fail(&error, 1),
    };
    let mut queries = 0;
    match store.validate_credentials(&refs, &mut queries) {
        Ok(validated) => {
            println!(
                "{}",
                json!({ "valid": true, "refs": validated, "queries": queries })
            );
            0
        }
        Err(error) => refused(error),
    }
}

/// `spiral automation credentials-rotate <id> --fingerprint <f>`:
/// rewrite the index entry and bump the credential epoch — never the
/// revision, so in-flight plans stay valid (issue #101). The CLI owns
/// the clock.
fn credentials_rotate_cmd(argv: &[String]) -> i32 {
    let Some(id) = argv.first() else {
        eprint!("{AUTOMATION_USAGE}");
        return 2;
    };
    let Some(fingerprint) = flag_value(argv, "--fingerprint") else {
        return fail("credentials-rotate needs --fingerprint <fingerprint>", 2);
    };
    let store = match open_store() {
        Ok(store) => store,
        Err(error) => return fail(&error, 1),
    };
    match store.rotate_credentials(id, &fingerprint, unix_now() as f64) {
        Ok(entry) => {
            println!(
                "{}",
                json!({ "id": entry.id, "fingerprint": entry.fingerprint })
            );
            0
        }
        Err(error) => refused(error),
    }
}

/// The CLI is the edge and the only clock owner (ADR-0001 D2).
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// `spiral automation reverse-owner <name>`: the previous owner comes
/// back by data, not by hand (issue #101).
fn reverse_owner_cmd(argv: &[String]) -> i32 {
    let Some(name) = argv.first() else {
        eprint!("{AUTOMATION_USAGE}");
        return 2;
    };
    let store = match open_store() {
        Ok(store) => store,
        Err(error) => return fail(&error, 1),
    };
    match store.reverse_ownership(name) {
        Ok(state) => {
            println!(
                "{}",
                json!({ "reversed": true, "automation": name, "revision": state.revision })
            );
            0
        }
        Err(error) => refused(error),
    }
}

/// `spiral automation refresh <file>`: merge freshly-discovered
/// bindings from a JSON file of
/// `{"name": ..., "target": ..., "pinned": ..., "role": ...}` items —
/// a pinned binding survives untouched (issue #101).
fn refresh_cmd(argv: &[String]) -> i32 {
    let Some(path) = argv.first() else {
        eprint!("{AUTOMATION_USAGE}");
        return 2;
    };
    let discovered = match read_discovered(path) {
        Ok(discovered) => discovered,
        Err(error) => return fail(&error, 2),
    };
    let store = match open_store() {
        Ok(store) => store,
        Err(error) => return fail(&error, 1),
    };
    match store.refresh(&discovered) {
        Ok(state) => {
            println!(
                "{}",
                json!({ "refreshed": true, "revision": state.revision })
            );
            0
        }
        Err(error) => refused(error),
    }
}

/// Parse the discovered-bindings file: roles default, pins default
/// off, and every problem is a loud refusal rather than a guess.
fn read_discovered(path: &str) -> Result<Vec<(String, BindingSpec)>, String> {
    let text =
        std::fs::read_to_string(path).map_err(|error| format!("cannot read {path}: {error}"))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| format!("{path}: {error}"))?;
    if !value.is_array() {
        return Err(format!("{path} must hold a list of bindings"));
    }
    let mut discovered = Vec::new();
    for item in value.as_array().unwrap_or(&Vec::new()) {
        let binding = BindingSpec {
            target: item
                .get("target")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            pinned: item
                .get("pinned")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            role: item
                .get("role")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("primary")
                .to_string(),
        };
        if binding.target.is_empty() {
            return Err(format!("{path}: a binding has no target"));
        }
        let name = item
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("{path}: a binding has no automation name"))?;
        discovered.push((name.to_string(), binding));
    }
    Ok(discovered)
}

/// `spiral automation sync-views <view> <automation>...`: fold one
/// api-side view assignment under the row lock. A change the YAML
/// schema cannot express is exit 3, never a silent drop (issue #101).
fn sync_views_cmd(argv: &[String]) -> i32 {
    let Some(view) = argv.first() else {
        eprint!("{AUTOMATION_USAGE}");
        return 2;
    };
    let targets: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
    let store = match open_store() {
        Ok(store) => store,
        Err(error) => return fail(&error, 1),
    };
    match store.sync_views(&[(view.as_str(), &targets)]) {
        Ok(state) => {
            println!(
                "{}",
                json!({ "synced": true, "view": view, "revision": state.revision })
            );
            0
        }
        Err(error) => refused(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exit statuses: a refused fold 3, a validation problem 2,
    /// I/O and a held lock 1.
    #[test]
    fn statuses_map_to_contracted_codes() {
        assert_eq!(
            status_of(&StoreError::Apply(ApplyError::Stale("r".into()))),
            3
        );
        assert_eq!(
            status_of(&StoreError::Apply(ApplyError::Conflict { at_revision: 1 })),
            3
        );
        assert_eq!(
            status_of(&StoreError::Apply(ApplyError::NotExecutable("r".into()))),
            3
        );
        assert_eq!(
            status_of(&StoreError::Apply(ApplyError::Invalid("r".into()))),
            2
        );
        assert_eq!(
            status_of(&StoreError::UnknownCredentials(vec!["a".into()])),
            2
        );
        assert_eq!(status_of(&StoreError::UnknownCredential("a".into())), 2);
        assert_eq!(status_of(&StoreError::Busy("held".into())), 1);
        assert_eq!(status_of(&StoreError::Io("gone".into())), 1);
    }

    /// Bare or unknown verbs print usage and exit 2; apply without its
    /// token is a usage failure, not a run.
    #[test]
    fn usage_gates_refuse_quietly() {
        assert_eq!(run(&[]), 2);
        assert_eq!(run(&["nope".to_string()]), 2);
        assert_eq!(validate_cmd(&[]), 2);
        assert_eq!(plan_cmd(&[]), 2);
        assert_eq!(apply_cmd(&[]), 2);
        assert_eq!(
            apply_cmd(&["f".to_string(), "--other".to_string()]),
            2,
            "apply without --token is a usage failure"
        );
        assert_eq!(credentials_validate_cmd(&[]), 2);
        assert_eq!(credentials_rotate_cmd(&[]), 2);
        assert_eq!(reverse_owner_cmd(&[]), 2);
        assert_eq!(refresh_cmd(&[]), 2);
        assert_eq!(sync_views_cmd(&[]), 2);
        assert_eq!(
            flag_value(
                &["x".to_string(), "--token".to_string(), "t".to_string()],
                "--token"
            )
            .as_deref(),
            Some("t")
        );
        assert_eq!(flag_value(&["x".to_string()], "--token"), None);
    }

    /// A missing, malformed, or invalid document is exit 2 with the
    /// reason on stderr, for validate and plan alike.
    #[test]
    fn unreadable_documents_exit_2() {
        let ghost = std::env::temp_dir()
            .join(format!("spiral-cli-ghost-{}", std::process::id()))
            .with_extension("yaml");
        let path = ghost.to_str().expect("utf8").to_string();
        assert_eq!(validate_cmd(std::slice::from_ref(&path)), 2);
        assert_eq!(plan_cmd(std::slice::from_ref(&path)), 2);

        // Malformed YAML: a parse error is a usage failure.
        std::fs::write(&ghost, "automations: [-\n").expect("write");
        assert_eq!(validate_cmd(std::slice::from_ref(&path)), 2);

        // Two automations with one name: the validation gate refuses.
        std::fs::write(
            &ghost,
            "automations:\n  - name: a\n    kind: sweep\n    owner: x\n  - name: a\n    kind: sweep\n    owner: y\n",
        )
        .expect("write");
        assert_eq!(
            validate_cmd(std::slice::from_ref(&path)),
            2,
            "a duplicate automation name is a validation failure"
        );
        std::fs::remove_file(&ghost).ok();
    }

    /// The discovered-bindings file: roles default, pins default off,
    /// and every malformed entry is refused with a reason.
    #[test]
    fn discovered_files_parse_tolerantly() {
        let dir = std::env::temp_dir().join(format!("spiral-cli-found-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("bindings.json");
        std::fs::write(
            &file,
            r#"[{"name":"a","target":"repo:o/r"},{"name":"b","target":"canvas:c1","pinned":true,"role":"watcher"}]"#,
        )
        .expect("write");
        let discovered = read_discovered(file.to_str().expect("utf8")).expect("the file parses");
        assert_eq!(discovered.len(), 2);
        assert!(!discovered[0].1.pinned, "pins default off");
        assert_eq!(discovered[1].1.role, "watcher");
        let missing_target = dir.join("no-target.json");
        std::fs::write(&missing_target, r#"[{"name":"a"}]"#).expect("write");
        assert!(read_discovered(missing_target.to_str().expect("utf8")).is_err());
        let absent = dir.join("absent.json");
        assert!(read_discovered(absent.to_str().expect("utf8")).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
