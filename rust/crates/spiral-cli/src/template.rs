//! spiral_cli::template — the workspace template lifecycle commands
//! (issue #128):
//!
//! ```text
//! spiral template register <dir> [--home <dir>]
//! spiral template list [--home <dir>]
//! spiral workspace init <template> <name> [flags]
//! spiral workspace migrate up|down [--home <dir>]
//! ```
//!
//! A template directory carries `template.toml` (its `name` and
//! `description`), an optional `files/` tree the setup materialises
//! byte-exact in the workspace, and an optional `scripts/` tree the
//! setup runs in file-name order as `sh -c`. Registering validates the
//! structure and stamps the content hash; the stored bytes of scripts
//! and files are never trimmed or normalised (the manifest's bytes are
//! the contract).
//!
//! `workspace init` allocates the name under the advisory lease,
//! materialises the files, runs the script steps (script-only setups
//! clear no model or billing gate), and opens the pull request with
//! conflict retry — the orchestration in `spiral_exec::workspace`.
//! `workspace migrate` is the two artifacts' up/down pair: `up` builds
//! the registry and the setups index, `down` removes both whole — no
//! orphaned schema after a rollback.
//!
//! Exit codes: 0 success, 1 I/O or a refused setup, 2 usage.

use spiral_core::lifecycle::iso;
use spiral_core::workspace::{TemplateDescriptor, TemplateManifest};
use spiral_exec::github::GhCli;
use spiral_exec::workspace::{
    initialize_workspace, InitRequest, PrRequest, ShScriptRunner, WorkspaceFail,
};
use spiral_store::setup_store as setup;
use spiral_store::template_store::{self, TemplateStore};
use spiral_store::trace::spiral_home;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `spiral template <verb> …`.
pub fn run(argv: &[String]) -> i32 {
    template_cmd(argv)
}

/// `spiral workspace <verb> …`.
pub fn run_workspace(argv: &[String]) -> i32 {
    workspace_cmd(argv)
}

fn print_json(value: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string())
    );
}

fn now_at() -> String {
    iso(Some(now_epoch())).unwrap_or_default()
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Parse the trailing `--home <dir>` flag; everything else stays
/// `rest`. Usage failure prints the given usage and returns `None`.
fn take_home(argv: &[String], usage: &str) -> Option<(Vec<String>, PathBuf)> {
    let mut rest: Vec<String> = Vec::new();
    let mut home: Option<PathBuf> = None;
    let mut i = 0usize;
    while i < argv.len() {
        if argv[i] == "--home" {
            let Some(value) = argv.get(i + 1) else {
                eprint!("{usage}");
                return None;
            };
            home = Some(PathBuf::from(value));
            i += 2;
        } else {
            rest.push(argv[i].clone());
            i += 1;
        }
    }
    Some((rest, home.unwrap_or_else(spiral_home)))
}

fn template_cmd(argv: &[String]) -> i32 {
    let Some(verb) = argv.first().map(String::as_str) else {
        eprint!("{USAGE_TEMPLATE}");
        return 2;
    };
    let (rest, home) = match take_home(&argv[1..], USAGE_TEMPLATE) {
        Some(pair) => pair,
        None => return 2,
    };
    match verb {
        "register" => register_cmd(&rest, &home),
        "list" => list_cmd(&home),
        _ => {
            eprint!("{USAGE_TEMPLATE}");
            2
        }
    }
}

/// The registered template from a template directory: `template.toml`
/// plus the `files/` and `scripts/` trees. The structure is validated
/// here and again at the store — the edge refuses, the store refuses,
/// nothing lands.
pub fn template_from_dir(dir: &Path) -> Result<TemplateManifest, String> {
    let descriptor = dir.join("template.toml");
    let text = fs::read_to_string(&descriptor)
        .map_err(|e| format!("could not read {}: {e}", descriptor.display()))?;
    let parsed = TemplateDescriptor::parse(&text)
        .map_err(|e| format!("{} is not a template descriptor: {e}", descriptor.display()))?;
    let mut manifest = TemplateManifest {
        name: parsed.name,
        description: parsed.description,
        ..TemplateManifest::default()
    };
    if dir.join("files").is_dir() {
        for (rel, path) in collect_rel(&dir.join("files"), "files")? {
            let contents =
                fs::read_to_string(&path).map_err(|e| format!("could not read {rel}: {e}"))?;
            manifest.files.push(spiral_core::workspace::TemplateFile {
                path: rel,
                contents,
            });
        }
    }
    if dir.join("scripts").is_dir() {
        for (rel, path) in collect_rel(&dir.join("scripts"), "scripts")? {
            let contents =
                fs::read_to_string(&path).map_err(|e| format!("could not read {rel}: {e}"))?;
            manifest.scripts.push(spiral_core::workspace::SetupScript {
                name: rel,
                contents,
            });
        }
    }
    if let Err(problem) = manifest.clone().validate() {
        return Err(format!("template {} is invalid: {problem}", manifest.name));
    }
    Ok(manifest)
}

/// The `/`-joined relative walk of `dir`, files only, sorted — (the
/// path as the manifest names it, the real path to read).
fn collect_rel(dir: &Path, prefix: &str) -> Result<Vec<(String, PathBuf)>, String> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    collect_rel_into(dir, prefix, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_rel_into(
    dir: &Path,
    prefix: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let entries =
        fs::read_dir(dir).map_err(|e| format!("could not read {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            collect_rel_into(&path, &format!("{prefix}/{name}"), out)?;
        } else {
            out.push((format!("{prefix}/{name}"), path));
        }
    }
    Ok(())
}

fn register_cmd(rest: &[String], home: &Path) -> i32 {
    if rest.len() != 1 {
        eprint!("{USAGE_TEMPLATE}");
        return 2;
    }
    let dir = PathBuf::from(&rest[0]);
    let mut manifest = match template_from_dir(&dir) {
        Ok(manifest) => manifest,
        Err(problem) => {
            eprintln!("spiral template register: {problem}");
            return 2;
        }
    };
    let store = match TemplateStore::open(home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral template register: template store open failed: {e}");
            return 1;
        }
    };
    // The store stamps the content hash and refuses a manifest that
    // validate already refused — belt and braces at the edge.
    manifest.created_at = now_at();
    match store.register(manifest) {
        Ok(stamped) => {
            print_json(&serde_json::json!({
                "ok": true,
                "template": stamped.name,
                "sha256": stamped.content_sha256,
                "files": stamped.files.len(),
                "scripts": stamped.scripts.len(),
            }));
            0
        }
        Err(e) => {
            eprintln!("spiral template register: {e}");
            1
        }
    }
}

fn list_cmd(home: &Path) -> i32 {
    let store = match TemplateStore::open(home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral template list: template store open failed: {e}");
            return 1;
        }
    };
    match store.list() {
        Ok(templates) => {
            for manifest in templates {
                print_json(&serde_json::json!({
                    "name": manifest.name,
                    "description": manifest.description,
                    "sha256": manifest.content_sha256,
                    "files": manifest.files.len(),
                    "scripts": manifest.scripts.len(),
                }));
            }
            0
        }
        Err(e) => {
            eprintln!("spiral template list: {e}");
            1
        }
    }
}

fn workspace_cmd(argv: &[String]) -> i32 {
    let Some(verb) = argv.first().map(String::as_str) else {
        eprint!("{USAGE_WORKSPACE}");
        return 2;
    };
    let (rest, home) = match take_home(&argv[1..], USAGE_WORKSPACE) {
        Some(pair) => pair,
        None => return 2,
    };
    match verb {
        "init" => init_cmd(&rest, &home),
        "migrate" => migrate_cmd(&rest, &home),
        _ => {
            eprint!("{USAGE_WORKSPACE}");
            2
        }
    }
}

/// The ignored-flags list of an init re-run over an already-completed
/// setup (issue #155): every flag this run did not read, named with the
/// value the operator passed. The workspace positional and the
/// idempotency key were the lookup — never ignored themselves; a
/// default that was never overridden is nobody's ignored flag.
fn ignored_init_flags(
    repo: &str,
    base: Option<&str>,
    branch: Option<&str>,
    dest: Option<&str>,
    template_name: &str,
) -> Vec<String> {
    let mut ignored = vec![format!("--repo {repo}")];
    if let Some(base) = base {
        ignored.push(format!("--base {base}"));
    }
    if let Some(branch) = branch {
        ignored.push(format!("--branch {branch}"));
    }
    if let Some(dest) = dest {
        ignored.push(format!("--dest {dest}"));
    }
    ignored.push(format!("the template positional {template_name:?}"));
    ignored
}

fn init_cmd(argv: &[String], home: &Path) -> i32 {
    let mut positional: Vec<String> = Vec::new();
    let mut idempotency_key: Option<String> = None;
    let mut repo: Option<String> = None;
    let mut base = "master".to_string();
    let mut branch: Option<String> = None;
    let mut dest: Option<PathBuf> = None;
    // The flags the operator passed explicitly (issue #155): on a
    // re-run over an already-completed setup they are all ignored, so
    // they must be named, never dropped silently.
    let mut passed_base = false;
    let mut passed_branch = false;
    let mut passed_dest = false;
    let mut i = 0usize;
    while i < argv.len() {
        let flag = argv[i].clone();
        let takes_value = |name: &str, i: &mut usize| -> Option<String> {
            match argv.get(*i + 1) {
                Some(value) => {
                    *i += 2;
                    Some(value.clone())
                }
                None => {
                    eprintln!("spiral workspace init: {name} takes a value");
                    *i += 1;
                    None
                }
            }
        };
        match flag.as_str() {
            "--idempotency-key" => match takes_value(&flag, &mut i) {
                Some(v) => idempotency_key = Some(v),
                None => return 2,
            },
            "--repo" => match takes_value(&flag, &mut i) {
                Some(v) => repo = Some(v),
                None => return 2,
            },
            "--base" => match takes_value(&flag, &mut i) {
                Some(v) => {
                    base = v;
                    passed_base = true;
                }
                None => return 2,
            },
            "--branch" => match takes_value(&flag, &mut i) {
                Some(v) => {
                    branch = Some(v);
                    passed_branch = true;
                }
                None => return 2,
            },
            "--dest" => match takes_value(&flag, &mut i) {
                Some(v) => {
                    dest = Some(PathBuf::from(v));
                    passed_dest = true;
                }
                None => return 2,
            },
            "--" => {
                positional.extend(argv[i + 1..].iter().cloned());
                break;
            }
            other if other.starts_with('-') => {
                eprintln!("spiral workspace init: unrecognized flag {other}");
                eprint!("{USAGE_WORKSPACE}");
                return 2;
            }
            _ => {
                positional.push(flag);
                i += 1;
            }
        }
    }
    if positional.len() != 2 {
        eprint!("{USAGE_WORKSPACE}");
        return 2;
    }
    let (template_name, workspace) = (&positional[0], &positional[1]);
    let Some(repo) = repo else {
        eprintln!("spiral workspace init: --repo <owner/name> is required");
        return 2;
    };
    let branch = branch.unwrap_or_else(|| format!("workspace/{workspace}"));
    let dest = dest.unwrap_or_else(|| PathBuf::from(workspace));

    let store = match TemplateStore::open(home) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral workspace init: template store open failed: {e}");
            return 1;
        }
    };
    let manifest = match store.load(template_name) {
        Ok(Some(manifest)) => manifest,
        Ok(None) => {
            eprintln!("spiral workspace init: no template named {template_name} is registered");
            return 2;
        }
        Err(e) => {
            eprintln!("spiral workspace init: {e}");
            return 1;
        }
    };
    let request = PrRequest {
        repo: repo.clone(),
        branch: branch.clone(),
        base: base.clone(),
        title: format!("workspace {workspace} from template {template_name}"),
        body: format!("Initialized from the `{template_name}` workspace template.\n\nRefs #128"),
    };
    let gh = GhCli::new();
    let outcome = initialize_workspace(
        &gh,
        &InitRequest {
            store_home: home,
            manifest: &manifest,
            workspace,
            idempotency_key: idempotency_key.as_deref(),
            pr: &request,
            dest: &dest,
            now_epoch: now_epoch(),
            now_at: &now_at(),
        },
        &mut real_sleep,
        &ShScriptRunner,
    );
    match outcome {
        Ok(outcome) => {
            if outcome.already_completed {
                // The issue #155 pitfall: this run acted on nothing —
                // the flags that would have shaped a fresh setup were
                // never read. Name each ignored flag with its value;
                // silent drops hide operator mistakes.
                let dest_flag = if passed_dest {
                    Some(dest.display().to_string())
                } else {
                    None
                };
                let ignored = ignored_init_flags(
                    &repo,
                    if passed_base {
                        Some(base.as_str())
                    } else {
                        None
                    },
                    if passed_branch {
                        Some(branch.as_str())
                    } else {
                        None
                    },
                    dest_flag.as_deref(),
                    template_name,
                );
                eprintln!(
                    "spiral workspace init: the setup for workspace {workspace:?} is already \
                     completed; this run changed nothing, so these were ignored: {} \
                     (initialize a fresh workspace, with a new idempotency key, to apply them)",
                    ignored.join("; ")
                );
            }
            print_json(&serde_json::json!({
                "ok": true,
                "workspace": workspace,
                "setup": outcome.record.id,
                "state": outcome.record.state,
                "resumed": outcome.resumed,
                "already_completed": outcome.already_completed,
                "files_written": outcome.files_written,
                "scripts_run": outcome.scripts_run,
                "retries": outcome.retries,
                "pull_request": outcome.record.pull_request.map(|pr| serde_json::json!({
                    "number": pr.number,
                    "url": pr.url,
                    "branch": pr.branch,
                })),
            }));
            0
        }
        Err(fail) => {
            eprintln!("spiral workspace init: {fail}");
            match fail {
                WorkspaceFail::Invalid(_) | WorkspaceFail::ModelRequired { .. } => 2,
                _ => 1,
            }
        }
    }
}

fn migrate_cmd(argv: &[String], home: &Path) -> i32 {
    let Some(direction) = argv.first().map(String::as_str) else {
        eprint!("{USAGE_WORKSPACE}");
        return 2;
    };
    match direction {
        "up" => match template_store::migrate_up(home)
            .and_then(|templates| setup::migrate_up(home).map(|setups| (templates, setups)))
        {
            Ok((templates, setups)) => {
                print_json(&serde_json::json!({
                    "ok": true,
                    "artifacts": ["templates", "setups"],
                    "templates": templates.templates,
                    "templates_refreshed": templates.refreshed,
                    "setups": setups.setups,
                    "index_rows": setups.index_rows,
                    "setups_refreshed": setups.refreshed,
                }));
                0
            }
            Err(e) => {
                eprintln!("spiral workspace migrate: up failed: {e}");
                1
            }
        },
        "down" => match template_store::migrate_down(home)
            .and_then(|templates| setup::migrate_down(home).map(|setups| (templates, setups)))
        {
            Ok((templates, setups)) => {
                print_json(&serde_json::json!({
                    "ok": true,
                    "artifacts_removed": ["templates", "setups"],
                    "templates_removed": templates,
                    "setups_removed": setups,
                }));
                0
            }
            Err(e) => {
                eprintln!("spiral workspace migrate: down failed: {e}");
                1
            }
        },
        _ => {
            eprint!("{USAGE_WORKSPACE}");
            2
        }
    }
}

/// The real backoff wait.
fn real_sleep(secs: f64) {
    std::thread::sleep(Duration::from_secs_f64(secs));
}

const USAGE_TEMPLATE: &str = "usage: spiral template register <dir> [--home <dir>]

register a workspace template (issue #128): <dir> carries template.toml
(name, description), an optional files/ tree the setup materialises
byte-exact, and an optional scripts/ tree the setup runs in file-name
order as `sh -c`; the structure is validated and the content hash is
stamped; prints one JSON line: {\"ok\": true, \"template\", \"sha256\",
\"files\", \"scripts\"}

usage: spiral template list [--home <dir>]

print one JSON line per registered workspace template
";

const USAGE_WORKSPACE: &str = "usage: spiral workspace init <template> <name> [--repo <owner/name>]
           [--base <branch>] [--branch <branch>] [--dest <dir>]
           [--idempotency-key <key>] [--home <dir>]

initialize a workspace from a registered template (issue #128): the
name is allocated under an advisory lease, the files are materialised
byte-exact, the script steps run in order (`sh -c`, never trimmed; a
script-only setup clears no model or billing gate), and the pull
request opens with conflict retry; the same --idempotency-key resumes
an interrupted setup without repeating a side effect; prints one JSON
line

usage: spiral workspace migrate up|down [--home <dir>]

the workspace artifacts' migration (issue #128): up creates or
refreshes the templates registry and the setups artifact (records,
indexes, locks), down removes both whole — no orphaned schema after a
rollback; both print one JSON line
";

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_store::setup_store::{SetupStore, DIR};

    /// A temporary directory, removed on drop — even when the test
    /// body panics.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "spiral-cli-template-{tag}-{}-{}-{n}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.subsec_nanos())
                    .unwrap_or(0)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("temp dir");
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, contents).expect("write");
    }

    #[test]
    fn a_template_directory_reads_files_and_scripts_byte_exact() {
        let dir = TempDir::new("read");
        write(
            &dir.0.join("template.toml"),
            "name = \"blueprint\"\ndescription = \"the base blueprint\"\n",
        );
        // Leading/trailing whitespace inside a template file is its
        // bytes — the reader never trims anything.
        write(
            &dir.0.join("files/README.md"),
            "  leading and trailing kept  \n",
        );
        write(&dir.0.join("files/src/main.rs"), "fn main() {}\n");
        // Scripts run in file-name order; a script's blank lines and
        // padding survive.
        write(
            &dir.0.join("scripts/02-second.sh"),
            "\n\n   echo second  \t\n",
        );
        write(&dir.0.join("scripts/01-first.sh"), "echo first");

        let manifest = template_from_dir(&dir.0).expect("the manifest reads");
        assert_eq!(manifest.name, "blueprint");
        assert_eq!(
            manifest
                .files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            vec!["files/README.md", "files/src/main.rs"]
        );
        assert_eq!(
            manifest.files[0].contents,
            "  leading and trailing kept  \n"
        );
        assert_eq!(
            manifest
                .scripts
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            vec!["scripts/01-first.sh", "scripts/02-second.sh"]
        );
        assert_eq!(manifest.scripts[1].contents, "\n\n   echo second  \t\n");
    }

    #[test]
    fn a_template_directory_without_a_name_or_escapes_are_refused() {
        let dir = TempDir::new("noname");
        write(&dir.0.join("template.toml"), "description = \"no name\"\n");
        assert!(template_from_dir(&dir.0).is_err());

        let missing = TempDir::new("missing");
        write(&missing.0.join("files/x"), "y");
        assert!(template_from_dir(&missing.0).is_err());

        let escaping = TempDir::new("escape");
        write(&escaping.0.join("template.toml"), "name = \"sub/dir\"\n");
        assert!(template_from_dir(&escaping.0).is_err());
    }

    #[test]
    fn registration_stamps_the_hash_and_the_list_orders_by_name() {
        let dir = TempDir::new("register");
        let home = TempDir::new("home");
        write(
            &dir.0.join("template.toml"),
            "name = \"blueprint\"\ndescription = \"\"\n",
        );
        write(&dir.0.join("scripts/setup.sh"), "\n   echo padded  \n");
        let manifest = template_from_dir(&dir.0).expect("read");

        let store = TemplateStore::open(&home.0).expect("store");
        let mut registered = manifest.clone();
        registered.created_at = now_at();
        let stamped = store.register(registered).expect("register");
        assert_eq!(stamped.content_sha256, manifest.content_hash());

        let mut other = manifest.clone();
        other.name = "alpha".into();
        store.register(other).expect("register");
        let listed = store.list().expect("list");
        assert_eq!(
            listed.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "blueprint"]
        );
        // What list reads is what register stamped — the executed
        // script's whitespace untouched.
        let loaded = store.load("blueprint").expect("load").expect("present");
        assert_eq!(loaded.scripts[0].contents, "\n   echo padded  \n");
    }

    #[test]
    fn usage_rejections_exit_two() {
        assert_eq!(run_workspace(&[]), 2);
        assert_eq!(run_workspace(&["nope".into()]), 2);
        assert_eq!(run(&[]), 2);
        assert_eq!(run(&["unknown-verb".into()]), 2);
    }

    #[test]
    fn the_migrate_pair_builds_and_removes_both_artifacts() {
        let home = TempDir::new("migrate");
        let store = TemplateStore::open(&home.0).expect("template store");
        let manifest = TemplateManifest {
            name: "blueprint".into(),
            ..TemplateManifest::default()
        };
        store.register(manifest.clone()).expect("register");

        // Up builds (or refreshes) both artifacts.
        let templates = template_store::migrate_up(&home.0).expect("up");
        assert_eq!(templates.templates, 1);
        let setups = setup::migrate_up(&home.0).expect("up");
        assert_eq!(setups.setups, 0);

        // A setup record the init orchestration wrote survives its own
        // up pass and reads back through its name index.
        let setups_store = SetupStore::open(&home.0).expect("setup store");
        setups_store
            .create("ws-check", &manifest, Some("k"), "2026-12-13T09:00:00Z")
            .expect("create");
        assert!(setups_store.by_workspace_name("ws-check").is_some());

        // Down removes both artifacts whole — the templates registry
        // too, so no rollback residue.
        let templates = template_store::migrate_down(&home.0).expect("down");
        let setups = setup::migrate_down(&home.0).expect("down");
        assert!(templates && setups);
        assert!(!home.0.join(template_store::DIR).exists());
        assert!(!home.0.join(DIR).exists());
        assert_eq!(
            store.load("blueprint").expect("load"),
            None,
            "the down migration removed the template too"
        );
    }

    /// The ignored-flags warning (issue #155): a re-run over an already
    /// completed setup named every flag it did not read, with the value
    /// the operator passed — never a silent drop.
    #[test]
    fn the_completed_rerun_names_its_ignored_flags() {
        // Every flag passed: all named, in flag order, the template
        // positional last.
        assert_eq!(
            ignored_init_flags(
                "ac/repo",
                Some("main"),
                Some("workspace/w"),
                Some("somewhere/w"),
                "blueprint",
            ),
            vec![
                "--repo ac/repo".to_string(),
                "--base main".to_string(),
                "--branch workspace/w".to_string(),
                "--dest somewhere/w".to_string(),
                "the template positional \"blueprint\"".to_string(),
            ]
        );
        // Nothing optional passed: only the required repo and the
        // template positional are named — a default that was never
        // overridden is nobody's ignored flag.
        assert_eq!(
            ignored_init_flags("ac/repo", None, None, None, "blueprint"),
            vec![
                "--repo ac/repo".to_string(),
                "the template positional \"blueprint\"".to_string(),
            ]
        );
    }
}
