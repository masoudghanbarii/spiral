//! `spiral worktree` — the command surface for guarded worktree teardown
//! (issue #3546).
//!
//! Both subcommands share the exact same guard as the desktop monitoring
//! UI and `WorktreeRemover` in `spiral-exec`:
//! - `spiral worktree inspect --path <dir>` runs the local-only pre-removal
//!   inspection (parent status + explicit traversal of every submodule,
//!   including submodules configured with `ignore = all`) and prints one
//!   JSON report. Exit 0 when verifiably clean, 1 when dirty or unknown.
//! - `spiral worktree remove --path <dir> [--confirm-token <token>]`
//!   removes a worktree only after the guard approves:
//!   - verifiably clean worktrees delete immediately (forced removal
//!     happens only after the clean inspection, so clean worktrees with
//!     checked-out submodules still delete);
//!   - dirty worktrees refuse with exit 1 and a JSON confirmation payload
//!     listing every affected path and its change kind unless
//!     `--confirm-token` matches a fresh inspection of that exact loss
//!     report;
//!   - an unknown inspection (failed or timed-out status read, in the
//!     parent or any submodule) refuses with exit 1 and an explicit
//!     warning that cleanliness could not be established — never a silent
//!     proceed. Only an explicit matching confirmation token overrides it.
//!
//! Exit codes: 0 success, 1 blocked/failed/dirty report, 2 usage error.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

use spiral_core::worktree_guard::{InspectionState, WorktreeConfirmation, WorktreeInspection};
use spiral_exec::worktree_guard::{DeleteWorktreeError, DeleteWorktreeRequest, WorktreeRemover};

pub const USAGE: &str = "usage: spiral worktree inspect --path <dir>\n       spiral worktree remove --path <dir> [--confirm-token <token>]\n\ninspects a worktree before teardown (parent status, staged/unstaged/untracked files,\nand explicit traversal of submodules even when configured ignore=all; local git\nonly, never waits on remote refreshes) and guards its removal: clean worktrees\ndelete, dirty or unknown worktrees refuse with a JSON report listing each lost\npath and change kind (or the unknown-cleanliness warning) until --confirm-token\nmatches the fresh report's confirm_token. Exits 0 on clean/removed, 1 on\nblocked/failed or dirty/unknown inspection, 2 on usage error\n";

pub fn run(argv: &[String]) -> i32 {
    let (code, body) = run_json(argv);
    let text = serde_json::to_string(&body).unwrap_or_else(|_| "{\"ok\":false}".into());
    if code == 2 {
        eprintln!("{text}");
    } else {
        println!("{text}");
    }
    code
}

fn flag_value(argv: &[String], name: &str) -> Result<Option<String>, String> {
    let mut found = None;
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == name {
            let value = argv
                .get(i + 1)
                .filter(|v| !v.starts_with("--"))
                .ok_or_else(|| format!("{name} requires a value"))?;
            found = Some(value.clone());
            i += 2;
            continue;
        }
        if let Some(rest) = arg.strip_prefix(&format!("{name}=")) {
            found = Some(rest.to_string());
            i += 1;
            continue;
        }
        if arg.starts_with("--") {
            return Err(format!("unknown flag {arg}"));
        }
        i += 1;
    }
    Ok(found)
}

fn confirm_token_of(argv: &[String]) -> Result<Option<String>, String> {
    flag_value(argv, "--confirm-token")
}

fn parse_path(argv: &[String]) -> Result<PathBuf, String> {
    flag_value(argv, "--path")?
        .map(PathBuf::from)
        .ok_or_else(|| "--path <dir> is required".to_string())
}

fn changes_json(changes: &[spiral_core::worktree_guard::LostChange]) -> Vec<Value> {
    changes
        .iter()
        .map(|c| {
            json!({
                "path": c.path.display().to_string(),
                "kind": c.kind.as_str(),
                "submodule": c.submodule.as_ref().map(|s| s.display().to_string()),
                "description": c.description(),
            })
        })
        .collect()
}

fn inspection_body(worktree: &Path, inspection: &WorktreeInspection) -> Value {
    json!({
        "capability": "worktree_cleanup.v1",
        "ok": inspection.is_clean(),
        "path": worktree.display().to_string(),
        "state": inspection.state.as_str(),
        "clean": inspection.is_clean(),
        "changes": changes_json(&inspection.changes),
        "submodules": inspection.submodules.iter().map(|s| s.display().to_string()).collect::<Vec<_>>(),
        "warnings": inspection.warnings,
        "confirm_token": inspection.confirm_token(worktree),
        "confirmation": if inspection.state == InspectionState::Clean {
            Value::Null
        } else {
            confirmation_json(&WorktreeConfirmation::from_inspection(worktree, inspection))
        },
    })
}

fn confirmation_json(conf: &WorktreeConfirmation) -> Value {
    json!({
        "worktree": conf.worktree.display().to_string(),
        "state": conf.state.as_str(),
        "title": conf.title,
        "warning": conf.warning,
        "changes": changes_json(&conf.changes),
        "lines": conf.lines(),
        "submodules": conf.submodules.iter().map(|s| s.display().to_string()).collect::<Vec<_>>(),
        "confirm_token": conf.confirm_token,
    })
}

/// In-process entry returning `(exit_code, json_body)` so tests and other
/// callers can inspect the structured report without capturing stdout.
pub fn run_json(argv: &[String]) -> (i32, Value) {
    let Some(subcommand) = argv.first().map(String::as_str) else {
        return (2, json!({"ok": false, "error": "usage", "message": USAGE}));
    };
    match subcommand {
        "inspect" => {
            let path = match parse_path(&argv[1..]) {
                Ok(path) => path,
                Err(message) => {
                    return (
                        2,
                        json!({"ok": false, "error": "usage", "message": format!("{message}\n{USAGE}")}),
                    )
                }
            };
            let inspection = spiral_exec::worktree_guard::inspect_worktree(&path);
            let code = if inspection.is_clean() { 0 } else { 1 };
            (code, inspection_body(&path, &inspection))
        }
        "remove" => {
            let path = match parse_path(&argv[1..]) {
                Ok(path) => path,
                Err(message) => {
                    return (
                        2,
                        json!({"ok": false, "error": "usage", "message": format!("{message}\n{USAGE}")}),
                    )
                }
            };
            let confirm_token = match confirm_token_of(&argv[1..]) {
                Ok(token) => token,
                Err(message) => {
                    return (
                        2,
                        json!({"ok": false, "error": "usage", "message": format!("{message}\n{USAGE}")}),
                    )
                }
            };
            let existed = path.exists();
            let request =
                DeleteWorktreeRequest::unguarded(&path).with_optional_confirm_token(confirm_token);
            match WorktreeRemover::default().delete(&request) {
                Ok(()) => (
                    0,
                    json!({
                        "capability": "worktree_cleanup.v1",
                        "ok": true,
                        "removed": existed,
                        "already_gone": !existed,
                        "path": path.display().to_string(),
                    }),
                ),
                Err(err @ DeleteWorktreeError::Blocked(_)) => {
                    let conf = err.confirmation().expect("Blocked carries confirmation");
                    let state = conf.state;
                    let mut body = confirmation_json(conf);
                    body["capability"] = json!("worktree_cleanup.v1");
                    body["ok"] = json!(false);
                    body["removed"] = json!(false);
                    body["error"] = json!(if state == InspectionState::Unknown {
                        "cleanliness_unknown"
                    } else {
                        "confirmation_required"
                    });
                    (1, body)
                }
                Err(DeleteWorktreeError::Stale(stale)) => (
                    1,
                    json!({
                        "ok": false,
                        "removed": false,
                        "error": "stale_checkout",
                        "message": stale.to_string(),
                    }),
                ),
                Err(DeleteWorktreeError::Io { message, .. }) => (
                    1,
                    json!({
                        "ok": false,
                        "removed": false,
                        "error": "remove_failed",
                        "message": message,
                    }),
                ),
            }
        }
        _ => (2, json!({"ok": false, "error": "usage", "message": USAGE})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    fn git(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git available");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn init_repo(path: &Path) {
        fs::create_dir_all(path).unwrap();
        git(path, &["init", "-q", "--initial-branch=main"]);
        git(path, &["config", "user.name", "Spiral Test"]);
        git(
            path,
            &["config", "user.email", "spiral-test@example.invalid"],
        );
        fs::write(path.join("README.md"), "base\n").unwrap();
        fs::create_dir_all(path.join("src")).unwrap();
        fs::write(path.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", "base"]);
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn dirty_remove_lists_each_lost_path_and_requires_matching_token() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let wt = tmp.path().join("wt");
        git(&repo, &["worktree", "add", "-q", &wt.to_string_lossy()]);

        fs::write(wt.join("src/lib.rs"), "pub fn a() { dirty(); }\n").unwrap();
        fs::write(wt.join("staged.txt"), "staged\n").unwrap();
        git(&wt, &["add", "staged.txt"]);
        fs::create_dir_all(wt.join("untracked_dir")).unwrap();
        fs::write(wt.join("untracked_dir/note.log"), "log\n").unwrap();

        let path_str = wt.to_string_lossy().into_owned();
        let (code, body) = run_json(&args(&["remove", "--path", &path_str]));
        assert_eq!(code, 1);
        assert_eq!(body["error"], "confirmation_required");
        assert_eq!(body["state"], "dirty");
        assert!(
            wt.exists(),
            "dirty worktree must survive unconfirmed removal"
        );

        let rendered = serde_json::to_string(&body).unwrap();
        for lost in ["src/lib.rs", "staged.txt", "untracked_dir/note.log"] {
            assert!(rendered.contains(lost), "report names {lost}: {rendered}");
        }

        let token = body["confirm_token"].as_str().unwrap().to_string();
        let (bad_code, _) = run_json(&args(&[
            "remove",
            "--path",
            &path_str,
            "--confirm-token",
            "not-the-token",
        ]));
        assert_eq!(bad_code, 1);
        assert!(wt.exists());

        let (ok_code, ok_body) = run_json(&args(&[
            "remove",
            "--path",
            &path_str,
            "--confirm-token",
            &token,
        ]));
        assert_eq!(ok_code, 0, "confirmed removal succeeds: {ok_body}");
        assert_eq!(ok_body["removed"], true);
        assert!(!wt.exists());
    }

    #[test]
    fn clean_inspect_and_remove_exit_zero_without_token() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let wt = tmp.path().join("wt");
        git(&repo, &["worktree", "add", "-q", &wt.to_string_lossy()]);
        let path_str = wt.to_string_lossy().into_owned();

        let (inspect_code, inspect_body) = run_json(&args(&["inspect", "--path", &path_str]));
        assert_eq!(inspect_code, 0);
        assert_eq!(inspect_body["state"], "clean");

        let (code, body) = run_json(&args(&["remove", "--path", &path_str]));
        assert_eq!(code, 0, "clean remove: {body}");
        assert!(!wt.exists());
    }

    #[test]
    fn usage_errors_exit_two() {
        assert_eq!(run_json(&args(&[])).0, 2);
        assert_eq!(run_json(&args(&["remove"])).0, 2);
        assert_eq!(run_json(&args(&["nope", "--path", "/tmp"])).0, 2);
    }
}
