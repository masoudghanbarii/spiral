//! Regression tests for the destructive-cleanup guard on worktree removal
//! (issue #3546): one test per known pitfall from the issue, plus the
//! source-boundary audit that no worktree removal call lives outside the
//! guard.

#![cfg(unix)]

use spiral_exec::worktree_guard::{
    inspect_worktree, inspect_worktree_with, DeleteWorktreeError, DeleteWorktreeRequest,
    InspectionConfig, InspectionState, LostChange, WorktreeChangeKind, WorktreeCleanupPlan,
    WorktreePlanEntry, WorktreeRemovalStatus, WorktreeRemover,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git binary is available");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_repo(path: &Path) {
    fs::create_dir_all(path).expect("create repo dir");
    git(path, &["init", "-q", "--initial-branch=main"]);
    git(path, &["config", "user.name", "Spiral Test"]);
    git(
        path,
        &["config", "user.email", "spiral-test@example.invalid"],
    );
    fs::write(path.join("README.md"), "base\n").expect("write base file");
    fs::write(path.join("extra.md"), "extra\n").expect("write extra file");
    fs::create_dir_all(path.join("src")).unwrap();
    fs::write(path.join("src/a.rs"), "pub fn a() {}\n").unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-q", "-m", "base"]);
}

fn add_worktree(repo: &Path, wt: &Path, branch: &str) {
    git(
        repo,
        &["worktree", "add", "-q", "-b", branch, &wt.to_string_lossy()],
    );
}

/// Builds an `origin` repo for a submodule with one tracked file, then adds
/// it to `repo` at `vendor/sub` with `ignore = all` committed in `.gitmodules`
/// AND written to `.git/config` (plus `diff.ignoreSubmodules=all`).
fn add_ignored_submodule(repo: &Path, sub_origin: &Path) {
    init_repo(sub_origin);
    fs::write(sub_origin.join("inner.txt"), "submodule base\n").unwrap();
    git(sub_origin, &["add", "inner.txt"]);
    git(sub_origin, &["commit", "-q", "-m", "sub inner"]);

    git(
        repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub_origin.to_string_lossy(),
            "vendor/sub",
        ],
    );
    git(
        repo,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.vendor/sub.ignore",
            "all",
        ],
    );
    git(repo, &["add", ".gitmodules"]);
    git(repo, &["commit", "-q", "-m", "add ignored submodule"]);
    git(repo, &["config", "submodule.vendor/sub.ignore", "all"]);
    git(repo, &["config", "diff.ignoreSubmodules", "all"]);
}

fn init_submodule_in_worktree(wt: &Path) {
    git(
        wt,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "-q",
        ],
    );
    assert!(wt.join("vendor/sub/.git").exists(), "submodule checked out");
}

fn real_git_path() -> PathBuf {
    let path_var = std::env::var_os("PATH").expect("PATH set");
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("git");
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("git binary not found on PATH");
}

fn write_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    let script = dir.join(name);
    let text = format!("#!/bin/sh\n{body}\n");
    fs::write(&script, text).expect("write stub script");
    let mut perms = fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).unwrap();
    script
}

fn find_change<'a>(changes: &'a [LostChange], rel: &str) -> &'a LostChange {
    changes
        .iter()
        .find(|c| c.path == PathBuf::from(rel))
        .unwrap_or_else(|| {
            panic!(
                "expected lost change for {rel}, got {:?}",
                changes
                    .iter()
                    .map(|c| c.path.display().to_string())
                    .collect::<Vec<_>>()
            )
        })
}

/// Pitfall 1: forced removal skips the version control system's own dirty
/// check. Uncommitted, staged and untracked edits block removal (single
/// delete and cleanup-plan entry alike); removal never relies on git
/// complaining after a forced call.
#[test]
fn pitfall1_forced_removal_blocked_when_dirty() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);

    // Unstaged modification alone must block.
    let wt = tmp.path().join("wt-dirty");
    add_worktree(&repo, &wt, "opencode/dirty");
    fs::write(wt.join("README.md"), "agent's uncommitted work\n").unwrap();
    let remover = WorktreeRemover::default();
    match remover.delete(&DeleteWorktreeRequest::unguarded(&wt)) {
        Err(DeleteWorktreeError::Blocked(conf)) => {
            assert_eq!(conf.state, InspectionState::Dirty);
        }
        other => panic!("expected dirty removal to be blocked, got {other:?}"),
    }
    assert_eq!(
        fs::read_to_string(wt.join("README.md")).unwrap(),
        "agent's uncommitted work\n"
    );

    // Cleanup plan refuses the dirty entry too (RefusedDirty, not removed).
    let rows = remover.list(tmp.path());
    let row = rows.iter().find(|r| r.path == wt).expect("listed worktree");
    let plan = WorktreeCleanupPlan::new(vec![WorktreePlanEntry::from_listing(row)]);
    let report = remover.execute_plan(&plan);
    assert!(
        matches!(
            report.status_for(&wt),
            Some(WorktreeRemovalStatus::RefusedDirty(_))
        ),
        "plan entry must be RefusedDirty: {:?}",
        report.status_for(&wt)
    );
    assert!(wt.exists());

    // Staged changes alone also block.
    git(&wt, &["checkout", "--", "README.md"]);
    fs::write(wt.join("src/staged.rs"), "staged\n").unwrap();
    git(&wt, &["add", "src/staged.rs"]);
    assert!(matches!(
        remover.delete(&DeleteWorktreeRequest::unguarded(&wt)),
        Err(DeleteWorktreeError::Blocked(_))
    ));
    assert!(wt.join("src/staged.rs").exists());
}

/// Pitfall 2: a confirmation that does not say what will be lost is not a
/// warning. The payload and rendered lines name every affected path and
/// its change kind; explicit matching confirmation then removes it, and a
/// stale token never removes newly dirtied work.
#[test]
fn pitfall2_confirmation_enumerates_lost_paths() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let wt = tmp.path().join("wt-loss");
    add_worktree(&repo, &wt, "opencode/loss");

    fs::write(wt.join("README.md"), "modified unstaged\n").unwrap();
    fs::write(wt.join("src/a.rs"), "pub fn a() { staged(); }\n").unwrap();
    git(&wt, &["add", "src/a.rs"]);
    fs::write(wt.join("src/new.rs"), "staged new\n").unwrap();
    git(&wt, &["add", "src/new.rs"]);
    fs::create_dir_all(wt.join("notes")).unwrap();
    fs::write(wt.join("notes/out.txt"), "untracked\n").unwrap();
    fs::remove_file(wt.join("extra.md")).unwrap();

    let remover = WorktreeRemover::default();
    let err = remover
        .delete(&DeleteWorktreeRequest::unguarded(&wt))
        .expect_err("dirty worktree blocked");
    let err_text = err.to_string();
    let conf = err.confirmation().expect("blocked carries confirmation");
    assert_eq!(conf.state, InspectionState::Dirty);
    assert!(!conf.warning.is_empty());

    let expected = [
        ("README.md", WorktreeChangeKind::Modified),
        ("src/a.rs", WorktreeChangeKind::Staged),
        ("src/new.rs", WorktreeChangeKind::Added),
        ("notes/out.txt", WorktreeChangeKind::Untracked),
        ("extra.md", WorktreeChangeKind::Deleted),
    ];
    let lines = conf.lines();
    assert_eq!(lines.len(), conf.changes.len());
    for (rel, kind) in expected {
        let change = find_change(&conf.changes, rel);
        assert_eq!(change.kind, kind, "kind for {rel}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains(rel) && l.contains(kind.label())),
            "line for {rel} must include kind {}: {lines:?}",
            kind.label()
        );
        assert!(err_text.contains(rel), "error Display enumerates {rel}");
    }
    assert!(wt.exists(), "still on disk before explicit confirmation");

    // A token from a report that predates a new edit must be rejected.
    let stale_token = conf.confirm_token.clone();
    fs::write(wt.join("late-edit.txt"), "landed after preview\n").unwrap();
    let preview_first = spiral_core::worktree_guard::guard_worktree_removal(
        &wt,
        &spiral_exec::worktree_guard::inspect_worktree(&wt),
        Some(&stale_token),
    );
    assert!(
        preview_first.is_err(),
        "token is bound to exact loss report"
    );

    // Fresh token over the full current report confirms removal.
    let fresh = spiral_exec::worktree_guard::inspect_worktree(&wt);
    let fresh_token = fresh.confirm_token(&wt);
    remover
        .delete(&DeleteWorktreeRequest::unguarded(&wt).with_confirm_token(&fresh_token))
        .expect("matching explicit confirmation authorizes removal");
    assert!(!wt.exists());
}

/// Pitfall 3: submodules configured to ignore all changes hide their edits
/// from naive parent status. Inspection descends into submodules explicitly
/// and reports file-level paths and kinds inside them.
#[test]
fn pitfall3_submodule_edits_detected_despite_ignore_config() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let sub_origin = tmp.path().join("sub-origin");
    init_repo(&repo);
    add_ignored_submodule(&repo, &sub_origin);

    let wt = tmp.path().join("wt-sub-dirty");
    add_worktree(&repo, &wt, "opencode/sub-dirty");
    init_submodule_in_worktree(&wt);

    fs::write(wt.join("vendor/sub/inner.txt"), "secret submodule edit\n").unwrap();
    fs::write(wt.join("vendor/sub/scratch.log"), "untracked in sub\n").unwrap();

    // Sanity: naive parent status (honoring ignore config) reports clean.
    let naive = git(&wt, &["status", "--porcelain"]);
    assert!(
        naive.trim().is_empty(),
        "precondition: ignore config hides submodule edits from naive status, got {naive:?}"
    );

    let remover = WorktreeRemover::default();
    let err = remover
        .delete(&DeleteWorktreeRequest::unguarded(&wt))
        .expect_err("ignored submodule edit must block removal");
    let conf = err.confirmation().expect("blocked payload");
    assert_eq!(conf.state, InspectionState::Dirty);
    assert!(conf.submodules.contains(&PathBuf::from("vendor/sub")));

    let inner = find_change(&conf.changes, "vendor/sub/inner.txt");
    assert_eq!(inner.kind, WorktreeChangeKind::Modified);
    assert_eq!(inner.submodule, Some(PathBuf::from("vendor/sub")));
    let scratch = find_change(&conf.changes, "vendor/sub/scratch.log");
    assert_eq!(scratch.kind, WorktreeChangeKind::Untracked);
    assert!(
        conf.lines()
            .iter()
            .any(|l| l.contains("vendor/sub/inner.txt")),
        "confirmation lists submodule file path: {:?}",
        conf.lines()
    );
    assert_eq!(
        fs::read_to_string(wt.join("vendor/sub/inner.txt")).unwrap(),
        "secret submodule edit\n"
    );

    // Confirmed removal with explicit token removes the tree.
    remover
        .delete(&DeleteWorktreeRequest::unguarded(&wt).with_confirm_token(&conf.confirm_token))
        .expect("explicit confirmation removes dirty submodule worktree");
    assert!(!wt.exists());
}

/// Pitfall 4: a status read that fails (non-zero exit, timeout, missing
/// submodule status) is never interpreted as clean. It yields `Unknown`
/// and a warning, and blocks removal without a matching confirmation.
#[test]
fn pitfall4_failed_status_read_yields_unknown_and_warning() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);

    // (a) Real git failure: corrupt the linked worktree's index file.
    let wt_real = tmp.path().join("wt-corrupt");
    add_worktree(&repo, &wt_real, "opencode/corrupt");
    let raw_index = git(&wt_real, &["rev-parse", "--git-path", "index"]);
    let index_path = PathBuf::from(raw_index.trim());
    let index_path = if index_path.is_absolute() {
        index_path
    } else {
        wt_real.join(index_path)
    };
    fs::write(&index_path, b"not-a-git-index-corrupt\x00\x01\x02").unwrap();

    let report = inspect_worktree(&wt_real);
    assert_eq!(
        report.state,
        InspectionState::Unknown,
        "failed status is Unknown"
    );
    assert!(!report.warnings.is_empty(), "unknown carries warnings");
    match WorktreeRemover::default().delete(&DeleteWorktreeRequest::unguarded(&wt_real)) {
        Err(DeleteWorktreeError::Blocked(conf)) => {
            assert!(conf.is_unknown());
            assert!(conf
                .warning
                .contains("cleanliness could not be established"));
        }
        other => panic!("expected Unknown block, got {other:?}"),
    }
    assert!(wt_real.exists(), "failed status never silently proceeds");

    // (b) Non-zero status exit via git_program stub -> Unknown + RefusedUnknown in plan.
    let wt_stub = tmp.path().join("wt-stub");
    add_worktree(&repo, &wt_stub, "opencode/stub-fail");
    let fail_stub = write_stub(
        tmp.path(),
        "git-fail",
        "echo 'simulated status failure' >&2\nexit 128",
    );
    let fail_cfg = InspectionConfig {
        git_program: fail_stub.into_os_string(),
        timeout: Duration::from_secs(2),
    };
    let fail_report = inspect_worktree_with(&wt_stub, &fail_cfg);
    assert_eq!(fail_report.state, InspectionState::Unknown);
    let remover = WorktreeRemover::default().with_inspection_config(fail_cfg.clone());
    assert!(matches!(
        remover.delete(&DeleteWorktreeRequest::unguarded(&wt_stub)),
        Err(DeleteWorktreeError::Blocked(_))
    ));
    assert!(wt_stub.exists());
    let plan = WorktreeCleanupPlan::new(vec![WorktreePlanEntry::new(&wt_stub, None)]);
    let plan_report = remover.execute_plan(&plan);
    assert!(matches!(
        plan_report.status_for(&wt_stub),
        Some(WorktreeRemovalStatus::RefusedUnknown(_))
    ));

    // (c) Hanging status read hits the deadline and reports Unknown quickly.
    let slow_script = format!(
        "for a in \"$@\"; do if [ \"$a\" = \"status\" ]; then exec sleep 20; fi; done\nexec \"{}\" \"$@\"",
        real_git_path().display()
    );
    let slow_stub = write_stub(tmp.path(), "git-slow", &slow_script);
    let slow_cfg = InspectionConfig {
        git_program: slow_stub.into_os_string(),
        timeout: Duration::from_millis(250),
    };
    let t0 = Instant::now();
    let slow_report = inspect_worktree_with(&wt_stub, &slow_cfg);
    assert!(t0.elapsed() < Duration::from_secs(5), "timeout is bounded");
    assert_eq!(slow_report.state, InspectionState::Unknown);
    assert!(!slow_report.warnings.is_empty());
    assert!(wt_stub.exists());
}

/// Pitfall 5: clean worktrees with checked-out submodules still delete.
/// Forced removal runs only after the clean guard approval — never an
/// unforced removal fallback or an unforced-then-forced retry.
#[test]
fn pitfall5_clean_worktree_with_checked_out_submodules_still_deletes() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let sub_origin = tmp.path().join("sub-origin");
    init_repo(&repo);
    add_ignored_submodule(&repo, &sub_origin);

    let wt = tmp.path().join("wt-clean-sub");
    add_worktree(&repo, &wt, "opencode/clean-sub");
    init_submodule_in_worktree(&wt);

    // Unforced git worktree removal is not what our guard uses (and git
    // itself refuses many clean submodule worktrees unforced). Our guard
    // removes via forced directory removal ONLY after a clean inspection.
    let inspection = inspect_worktree(&wt);
    assert_eq!(
        inspection.state,
        InspectionState::Clean,
        "clean worktree with clean submodule must inspect Clean, warnings={:?}, changes={:?}",
        inspection.warnings,
        inspection.changes
    );

    let remover = WorktreeRemover::default();
    remover
        .delete(&DeleteWorktreeRequest::unguarded(&wt))
        .expect("clean worktree with checked-out submodule deletes");
    assert!(!wt.exists());
    git(
        &repo,
        &["rev-parse", "--verify", "refs/heads/opencode/clean-sub"],
    );

    // Clean multi-entry plan with submodule worktree removes everything.
    let wt2 = tmp.path().join("wt-clean-sub-2");
    add_worktree(&repo, &wt2, "opencode/clean-sub-2");
    init_submodule_in_worktree(&wt2);
    let rows = remover.list(tmp.path());
    let row2 = rows.iter().find(|r| r.path == wt2).expect("listed wt2");
    let plan = WorktreeCleanupPlan::new(vec![WorktreePlanEntry::from_listing(row2)]);
    let report = remover.execute_plan(&plan);
    assert!(report.all_removed(), "clean plan all removed: {report:?}");
    assert!(!wt2.exists());
}

/// Pitfall 6: status reads must not queue behind a slow remote refresh on
/// a serial VCS queue. Inspection runs local git directly (never invoking
/// `fetch`/`pull`/`ls-remote`) and completes promptly while a slow fetch
/// process is concurrently running.
#[test]
fn pitfall6_inspection_completes_without_waiting_on_remote_refresh() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let wt = tmp.path().join("wt-remote");
    add_worktree(&repo, &wt, "opencode/remote");

    let log = tmp.path().join("calls.log");
    let marker = tmp.path().join("fetch_started");
    let real_git = real_git_path();
    let script = format!(
        "#!/bin/sh\n\
         echo \"$*\" >> \"{log}\"\n\
         for a in \"$@\"; do\n\
         if [ \"$a\" = \"fetch\" ]; then\n\
         touch \"{marker}\"\n\
         exec sleep 30\n\
         fi\n\
         done\n\
         exec \"{git}\" \"$@\"\n",
        log = log.display(),
        marker = marker.display(),
        git = real_git.display()
    );
    let stub = tmp.path().join("git-remote-stub");
    fs::write(&stub, script).unwrap();
    let mut perms = fs::metadata(&stub).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&stub, perms).unwrap();

    // A remote refresh is in flight (running the same git binary, sleeping
    // 30s inside fetch). Spawned detached from test pipes so it cannot
    // stall harness output; killed at the end of the test.
    let mut fetch_child = Command::new(&stub)
        .arg("fetch")
        .arg("origin")
        .current_dir(&repo)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn slow remote refresh");

    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(marker.exists(), "remote refresh entered fetch");

    // Clear the log so only inspection's invocations are recorded.
    fs::write(&log, "").unwrap();
    let cfg = InspectionConfig {
        git_program: stub.into_os_string(),
        timeout: Duration::from_secs(3),
    };

    fs::write(wt.join("during-refresh.txt"), "agent output\n").unwrap();
    let t0 = Instant::now();
    let inspection = inspect_worktree_with(&wt, &cfg);
    let inspect_elapsed = t0.elapsed();
    assert_eq!(inspection.state, InspectionState::Dirty);
    assert!(
        inspect_elapsed < Duration::from_secs(3),
        "inspection must not wait behind remote refresh: took {inspect_elapsed:?}"
    );

    fs::remove_file(wt.join("during-refresh.txt")).unwrap();
    let remover = WorktreeRemover::default().with_inspection_config(cfg);
    let t1 = Instant::now();
    remover
        .delete(&DeleteWorktreeRequest::unguarded(&wt))
        .expect("clean removal proceeds promptly during remote refresh");
    let remove_elapsed = t1.elapsed();
    assert!(remove_elapsed < Duration::from_secs(3));

    fetch_child.kill().ok();
    fetch_child.wait().ok();

    let calls = fs::read_to_string(&log).unwrap_or_default();
    for line in calls.lines() {
        for net in ["fetch", "pull", "ls-remote", "remote"] {
            assert!(
                !line.split_whitespace().any(|word| word == net),
                "inspection must not invoke network command {net}: {line}"
            );
        }
    }
    assert!(calls.contains("status"), "inspection did run local status");
}

/// Handoff step 1 audit: no production code path removes a worktree via
/// `git worktree remove` outside the guard, and inside
/// `spiral-exec::worktree_guard` the single `fs::remove_dir_all` call site
/// is the post-guard `WorktreeRemover::delete` helper.
#[test]
fn no_worktree_removal_call_exists_outside_the_guard() {
    fn visit(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                visit(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf();
    let mut files = Vec::new();
    for crate_entry in fs::read_dir(&crates_dir).into_iter().flatten().flatten() {
        let src = crate_entry.path().join("src");
        if src.is_dir() {
            visit(&src, &mut files);
        }
    }
    assert!(files.len() > 50, "scanned the crates' source files");

    for file in &files {
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == "tests.rs" || name.ends_with("_tests.rs") {
            continue;
        }
        let text = fs::read_to_string(file).unwrap_or_default();
        // Ignore inline `#[cfg(test)]` modules at the bottom of source files,
        // and collapse whitespace so line wrapping cannot hide a call.
        let prod = text.split("#[cfg(test)]").next().unwrap_or("");
        let code: String = prod
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let compact: String = code.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            !compact.contains("\"worktree\", \"remove\""),
            "git worktree remove outside the guard in {}",
            file.display()
        );
        assert!(
            !prod.contains("remove_worktree_guarded")
                || file.ends_with("src/worktree_guard.rs")
                || file.ends_with("src/line/tree.rs"),
            "unexpected worktree removal wrapper caller in {}",
            file.display()
        );
    }

    let guard_src =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/worktree_guard.rs"))
            .unwrap();
    assert_eq!(
        guard_src.matches("fs::remove_dir_all(").count(),
        1,
        "exactly one filesystem removal primitive site exists"
    );
    let prod_guard = guard_src.split("#[cfg(test)]").next().unwrap_or("");
    assert!(
        prod_guard.contains("guard_worktree_removal("),
        "the guard decision function is wired into removal"
    );
}
