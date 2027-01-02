//! Regression tests for checkout-identity guarded worktree deletion
//! (issue #7001): each known pitfall has a dedicated test below.

use spiral_exec::worktree_guard::{
    CheckoutIdentityReader, DeleteWorktreeError, DeleteWorktreeRequest, IdentityReaderConfig,
    WorktreeCleanupPlan, WorktreePlanEntry, WorktreeRemovalStatus, WorktreeRemover,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};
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
    git(path, &["add", "."]);
    git(path, &["commit", "-q", "-m", "base"]);
}

fn add_worktree(repo: &Path, wt: &Path, branch: &str) {
    git(
        repo,
        &["worktree", "add", "-q", "-b", branch, &wt.to_string_lossy()],
    );
}

fn replace_worktree(repo: &Path, wt: &Path, new_branch: &str) {
    git(
        repo,
        &["worktree", "remove", "--force", &wt.to_string_lossy()],
    );
    add_worktree(repo, wt, new_branch);
}

fn row_for<'a>(
    rows: &'a [spiral_exec::worktree_guard::WorktreeListing],
    path: &Path,
) -> &'a spiral_exec::worktree_guard::WorktreeListing {
    rows.iter()
        .find(|row| row.path == path)
        .unwrap_or_else(|| panic!("worktree {} missing from listing", path.display()))
}

/// Pitfall 1: deleting by path alone removes a replacement checkout
/// created after the user saw the list. Here the replacement is refused.
#[test]
fn replacement_checkout_at_same_path_is_refused() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let pool = tmp.path().join("pool");
    fs::create_dir_all(&pool).unwrap();
    init_repo(&repo);
    let wt = pool.join("wt");
    add_worktree(&repo, &wt, "opencode/run-1");

    let remover = WorktreeRemover::default();
    let rows = remover.list(&pool);
    let listed = row_for(&rows, &wt).clone();
    assert_eq!(listed.branch.as_deref(), Some("opencode/run-1"));
    assert!(listed.identity.is_some());

    // A run finishes and its worktree is pruned; a new run claims the
    // same path on a new branch.
    replace_worktree(&repo, &wt, "opencode/run-2");
    fs::write(wt.join("uncommitted.txt"), "new run's work").unwrap();

    let request = DeleteWorktreeRequest::from_listing(&listed);
    assert_eq!(
        request.identity, listed.identity,
        "delete request echoes the listing-time identity"
    );
    let err = remover
        .delete(&request)
        .expect_err("stale identity must be refused");
    let message = err.to_string();
    assert!(
        matches!(err, DeleteWorktreeError::Stale(_)),
        "expected stale refusal, got {message}"
    );
    assert!(message.contains("stale checkout identity"), "{message}");
    assert!(
        message.contains("replaced since it was listed"),
        "{message}"
    );
    assert!(wt.join("uncommitted.txt").exists(), "replacement survived");

    // Listing again captures the new checkout's identity, and deleting
    // THAT observed checkout succeeds.
    let fresh = remover.list(&pool);
    let fresh_row = row_for(&fresh, &wt);
    assert_ne!(fresh_row.identity, listed.identity);
    remover
        .delete(&DeleteWorktreeRequest::from_listing(fresh_row))
        .expect("fresh identity deletes");
    assert!(!wt.exists());
}

/// Pitfall 2: inode / creation-time derivation causes false matches on
/// reuse (and metadata rewrites cause false mismatches). Identity comes
/// from checkout content, not inode or timestamps.
#[test]
fn inode_and_timestamp_changes_never_drive_identity() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let wt = tmp.path().join("wt");
    add_worktree(&repo, &wt, "opencode/run-a");

    let reader = CheckoutIdentityReader::new();
    let id1 = reader.read(&wt, Duration::from_secs(2)).expect("id1");

    // Rewrite `.git` pointer file and `HEAD` via write-to-temp + rename:
    // both get brand-new inodes and new mtimes while content is identical.
    // Also touch directory mtimes by creating/removing entries.
    let head_path = id1.git_dir.join("HEAD");
    let head_content = fs::read(&head_path).unwrap();
    let tmp_head = id1.git_dir.join("HEAD.rewrite-tmp");
    fs::write(&tmp_head, &head_content).unwrap();
    fs::rename(&tmp_head, &head_path).unwrap();

    let git_file = fs::read(wt.join(".git")).unwrap();
    fs::write(wt.join(".git.tmp"), &git_file).unwrap();
    fs::rename(wt.join(".git.tmp"), wt.join(".git")).unwrap();
    let churn = id1.git_dir.join("churn-marker");
    fs::write(&churn, b"x").unwrap();
    fs::remove_file(&churn).unwrap();

    let id2 = reader.read(&wt, Duration::from_secs(2)).expect("id2");
    assert_eq!(
        id1, id2,
        "rewriting metadata inodes and mtimes must not change identity"
    );

    // Replace with a different checkout at the exact same path. Git
    // reuses the same admin directory path (`.../worktrees/wt`) and the
    // recreated `.git`/`HEAD` files can reuse inodes — identity still
    // differs, so there is no false match.
    replace_worktree(&repo, &wt, "opencode/run-b");
    let id3 = reader.read(&wt, Duration::from_secs(2)).expect("id3");
    assert_eq!(id1.git_dir, id3.git_dir, "admin dir path is reused by git");
    assert_ne!(id1, id3, "replacement checkout must not false-match");
    assert_ne!(id1.head, id3.head);
}

/// Pitfall 3: unbounded identity reads on dead shares exhaust file
/// workers. Here concurrent reads of one stalled path are coalesced onto
/// ONE worker, all return within the deadline, and sibling workers stay
/// available for healthy paths.
#[test]
fn stalled_read_returns_within_deadline_and_coalesces_per_path() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let healthy = tmp.path().join("healthy");
    let stalled = tmp.path().join("stalled");
    add_worktree(&repo, &healthy, "opencode/healthy");

    let reader = CheckoutIdentityReader::with_config(IdentityReaderConfig {
        workers: 4,
        queue_capacity: 8,
        default_deadline: Duration::from_millis(100),
    });

    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let stalled_calls = Arc::new(AtomicUsize::new(0));
    let stalled_target = stalled.clone();
    let hook_gate = Arc::clone(&gate);
    let hook_calls = Arc::clone(&stalled_calls);
    reader.set_before_read_hook(Some(Arc::new(move |path: &Path| {
        if path == stalled_target {
            hook_calls.fetch_add(1, Ordering::SeqCst);
            let (lock, cv) = &*hook_gate;
            let mut released = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*released && Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let (next, _) = cv.wait_timeout(released, remaining).unwrap();
                released = next;
            }
        }
    })));

    let start_barrier = Arc::new(Barrier::new(33));
    let mut handles = Vec::new();
    for _ in 0..32 {
        let reader = reader.clone();
        let stalled = stalled.clone();
        let barrier = Arc::clone(&start_barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            let t0 = Instant::now();
            let result = reader.read(&stalled, Duration::from_millis(80));
            (result, t0.elapsed())
        }));
    }

    start_barrier.wait();
    // Wait until the single underlying stalled read has started on a
    // worker before checking its coalescing behavior.
    let t_wait = Instant::now();
    while stalled_calls.load(Ordering::SeqCst) == 0 && t_wait.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(5));
    }

    for handle in handles {
        let (result, elapsed) = handle.join().expect("caller thread did not panic");
        assert_eq!(result, None, "stalled read returns absent identity");
        assert!(
            elapsed < Duration::from_secs(1),
            "caller blocked past deadline: {elapsed:?}"
        );
    }
    assert_eq!(
        stalled_calls.load(Ordering::SeqCst),
        1,
        "32 concurrent reads of one stalled path must coalesce to 1 worker task"
    );

    // A SECOND wave arriving after the first wave timed out, while the
    // mount is still hung, must also join the still-in-flight read rather
    // than consuming additional workers.
    let mut wave2 = Vec::new();
    for _ in 0..16 {
        let reader = reader.clone();
        let stalled = stalled.clone();
        wave2.push(thread::spawn(move || {
            reader.read(&stalled, Duration::from_millis(60))
        }));
    }
    for handle in wave2 {
        assert_eq!(handle.join().unwrap(), None);
    }
    assert_eq!(
        stalled_calls.load(Ordering::SeqCst),
        1,
        "a still-hung path never accumulates extra worker tasks across caller waves"
    );

    // One of four workers is still pinned on the stalled path (the gate
    // is still closed), yet healthy checkouts still read fine.
    let healthy_id = reader.read(&healthy, Duration::from_secs(1));
    assert!(healthy_id.is_some(), "sibling worker reads healthy path");

    let (lock, cv) = &*gate;
    *lock.lock().unwrap() = true;
    cv.notify_all();
    reader.set_before_read_hook(None);
}

/// Distinct stalled paths can pin every worker; overflow work is refused
/// from the bounded queue immediately instead of piling up unboundedly.
#[test]
fn saturated_workers_fail_open_within_deadline() {
    let tmp = TempDir::new().expect("tempdir");
    let reader = CheckoutIdentityReader::with_config(IdentityReaderConfig {
        workers: 2,
        queue_capacity: 4,
        default_deadline: Duration::from_millis(50),
    });
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let hook_gate = Arc::clone(&gate);
    let blockers_in_hook = Arc::new(AtomicUsize::new(0));
    let blocker_counter = Arc::clone(&blockers_in_hook);
    let non_block_reads = Arc::new(AtomicUsize::new(0));
    let nb_counter = Arc::clone(&non_block_reads);
    reader.set_before_read_hook(Some(Arc::new(move |path: &Path| {
        if path.file_name().and_then(|s| s.to_str()) == Some("block") {
            blocker_counter.fetch_add(1, Ordering::SeqCst);
            let (lock, cv) = &*hook_gate;
            let mut released = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*released && Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let (next, _) = cv.wait_timeout(released, remaining).unwrap();
                released = next;
            }
        } else {
            nb_counter.fetch_add(1, Ordering::SeqCst);
        }
    })));

    // Occupy BOTH workers with blocked reads before any `other-*` caller
    // submits. Otherwise the bounded queue (capacity 4) can fill with
    // `other-*` jobs before the second `block` caller runs: a worker then
    // serves a queued `other` path first and bumps `non_block_reads` above 0
    // (#5965 batch run 53303364120).
    let mut handles = Vec::new();
    for i in 0..2 {
        let reader = reader.clone();
        let p = tmp.path().join(format!("s{i}")).join("block");
        handles.push(thread::spawn(move || {
            let t0 = Instant::now();
            let result = reader.read(&p, Duration::from_millis(50));
            assert_eq!(result, None);
            assert!(t0.elapsed() < Duration::from_secs(1));
        }));
    }
    let stall_deadline = Instant::now() + Duration::from_secs(2);
    while blockers_in_hook.load(Ordering::SeqCst) < 2 && Instant::now() < stall_deadline {
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        blockers_in_hook.load(Ordering::SeqCst),
        2,
        "both workers entered the blocking read before queueing other paths"
    );

    for i in 2..40 {
        let reader = reader.clone();
        let p = tmp.path().join(format!("other-{i}"));
        handles.push(thread::spawn(move || {
            let t0 = Instant::now();
            let result = reader.read(&p, Duration::from_millis(50));
            assert_eq!(result, None);
            assert!(t0.elapsed() < Duration::from_secs(1));
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(
        non_block_reads.load(Ordering::SeqCst),
        0,
        "neither worker was freed for queued/other paths while stalled"
    );
    let (lock, cv) = &*gate;
    *lock.lock().unwrap() = true;
    cv.notify_all();
    reader.set_before_read_hook(None);
}

/// Pitfall 4: refusing when the identity is missing breaks older clients.
/// A request without an identity still deletes.
#[test]
fn request_without_identity_still_deletes() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let wt = tmp.path().join("wt");
    add_worktree(&repo, &wt, "opencode/unguarded");

    let remover = WorktreeRemover::default();
    remover
        .delete(&DeleteWorktreeRequest::unguarded(&wt))
        .expect("identity-less request still deletes");
    assert!(!wt.exists());
}

/// When the caller DID supply an identity, but the current checkout's
/// identity cannot be read at all, deletion still proceeds (only a
/// two-sided difference refuses).
#[test]
fn unreadable_current_identity_proceeds() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let wt = tmp.path().join("wt");
    add_worktree(&repo, &wt, "opencode/guarded");

    let remover = WorktreeRemover::default();
    let listed = row_for(&remover.list(wt.parent().unwrap()), &wt).clone();
    assert!(listed.identity.is_some());

    // Wipe `.git` metadata: the path is no longer a readable checkout
    // identity, so the current identity is absent -> fail open.
    fs::remove_file(wt.join(".git")).unwrap();
    remover
        .delete(&DeleteWorktreeRequest::from_listing(&listed))
        .expect("unreadable current identity proceeds");
    assert!(!wt.exists());
}

/// Pitfall 5: nested or multi-delete plans must carry an identity for
/// every worktree and recheck before each individual removal — never
/// validating the whole plan up front. A mismatch stops later removals.
#[test]
fn multi_entry_plan_rechecks_per_entry_and_stops_at_first_mismatch() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let pool = tmp.path().join("pool");
    fs::create_dir_all(&pool).unwrap();
    init_repo(&repo);

    let paths: Vec<PathBuf> = ["w1", "w2", "w3", "w4"]
        .iter()
        .map(|name| pool.join(name))
        .collect();
    for (i, path) in paths.iter().enumerate() {
        add_worktree(&repo, path, &format!("opencode/run-{}", i + 1));
    }

    let remover = WorktreeRemover::default();
    let listed = remover.list(&pool);
    let mut entries = vec![WorktreePlanEntry::new(&pool, None)];
    for path in &paths {
        entries.push(WorktreePlanEntry::from_listing(row_for(&listed, path)));
    }
    // Put the parent FIRST in the caller's array to prove ordering and
    // parent protection do not rely on input order.
    let plan = WorktreeCleanupPlan::new(entries);

    let w1 = paths[0].clone();
    let w2 = paths[1].clone();
    let w3 = paths[2].clone();
    let w4 = paths[3].clone();
    let w2_for_hook = w2.clone();
    let mut replaced_mid_plan = false;

    let report = remover.execute_plan_with(&plan, |idx, entry| {
        if entry.path == w2_for_hook {
            assert!(
                !w1.exists(),
                "w1 was already removed before w2's recheck: per-entry recheck, not up-front validation"
            );
            assert!(entry.identity.is_some(), "every worktree entry carries identity");
            assert_eq!(idx, 2);
            // Replace w2 right now, AFTER listing and after w1 ran.
            replace_worktree(&repo, &w2_for_hook, "opencode/w2-replacement");
            fs::write(w2_for_hook.join("precious.txt"), b"uncommitted").unwrap();
            replaced_mid_plan = true;
        }
    });
    assert!(replaced_mid_plan);

    assert_eq!(
        report.status_for(&w1),
        Some(&WorktreeRemovalStatus::Removed),
        "first entry removed before the mismatch"
    );
    assert!(
        matches!(
            report.status_for(&w2),
            Some(WorktreeRemovalStatus::RefusedStale(_))
        ),
        "replaced w2 refused: {:?}",
        report.status_for(&w2)
    );
    assert_eq!(
        report.status_for(&w3),
        Some(&WorktreeRemovalStatus::SkippedAfterMismatch),
        "plan stops at first mismatch: w3 untouched"
    );
    assert_eq!(
        report.status_for(&w4),
        Some(&WorktreeRemovalStatus::SkippedAfterMismatch),
        "plan stops at first mismatch: w4 untouched"
    );
    assert!(
        matches!(
            report.status_for(&pool),
            Some(WorktreeRemovalStatus::BlockedByChild { .. })
        ),
        "parent not removed while children refused/skipped"
    );

    assert!(!w1.exists());
    assert!(w2.join("precious.txt").exists(), "w2 replacement survived");
    assert!(w3.exists() && w4.exists() && pool.exists());
}

/// Pitfall 6: the cleanup page/view can otherwise delete a parent
/// directory that contains a refused child. It must refuse the parent.
#[test]
fn parent_containing_refused_child_is_not_removed() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let parent = tmp.path().join("batch");
    fs::create_dir_all(&parent).unwrap();
    init_repo(&repo);

    let child_ok = parent.join("ok");
    let child_stale = parent.join("stale");
    add_worktree(&repo, &child_ok, "opencode/ok");
    add_worktree(&repo, &child_stale, "opencode/stale-old");

    let remover = WorktreeRemover::default();
    let listed = remover.list(&parent);

    // Replace child_stale before running the cleanup view's plan.
    replace_worktree(&repo, &child_stale, "opencode/stale-new");
    fs::write(child_stale.join("keep.txt"), b"keep me").unwrap();

    let plan = WorktreeCleanupPlan::new(vec![
        WorktreePlanEntry::new(&parent, None),
        WorktreePlanEntry::from_listing(row_for(&listed, &child_ok)),
        WorktreePlanEntry::from_listing(row_for(&listed, &child_stale)),
    ]);

    let report = remover.execute_plan(&plan);
    assert_eq!(
        report.status_for(&child_ok),
        Some(&WorktreeRemovalStatus::Removed)
    );
    assert!(matches!(
        report.status_for(&child_stale),
        Some(WorktreeRemovalStatus::RefusedStale(_))
    ));
    assert!(matches!(
        report.status_for(&parent),
        Some(WorktreeRemovalStatus::BlockedByChild { .. })
    ));
    assert!(!child_ok.exists(), "unmodified sibling removed");
    assert!(child_stale.join("keep.txt").exists(), "refused child kept");
    assert!(parent.exists(), "parent directory itself not removed");
}

/// A cleanup view's explicit `parent` link (not by path prefix) also
/// blocks parent removal when any linked child was refused.
#[test]
fn explicit_parent_link_blocks_parent_removal_on_refusal() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let wt = tmp.path().join("wt");
    add_worktree(&repo, &wt, "opencode/child-a");

    let remover = WorktreeRemover::default();
    let listed = remover.list(tmp.path());
    let stale_id = row_for(&listed, &wt).identity.clone();
    replace_worktree(&repo, &wt, "opencode/child-b");

    let virtual_parent = tmp.path().join("cleanup-group");
    fs::create_dir_all(&virtual_parent).unwrap();
    let plan = WorktreeCleanupPlan::new(vec![
        WorktreePlanEntry::new(&virtual_parent, None),
        WorktreePlanEntry::new(&wt, stale_id).with_parent(&virtual_parent),
    ]);
    let report = remover.execute_plan(&plan);
    assert!(matches!(
        report.status_for(&wt),
        Some(WorktreeRemovalStatus::RefusedStale(_))
    ));
    assert!(matches!(
        report.status_for(&virtual_parent),
        Some(WorktreeRemovalStatus::BlockedByChild { .. })
    ));
    assert!(wt.exists() && virtual_parent.exists());
}

/// Positive control: when nothing is refused, a multi-entry plan removes
/// every child and then the parent container directory.
#[test]
fn clean_multi_entry_plan_removes_children_then_parent() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let parent = tmp.path().join("batch-clean");
    fs::create_dir_all(&parent).unwrap();
    init_repo(&repo);
    let a = parent.join("a");
    let b = parent.join("b");
    add_worktree(&repo, &a, "opencode/a");
    add_worktree(&repo, &b, "opencode/b");

    let remover = WorktreeRemover::default();
    let listed = remover.list(&parent);
    let plan = WorktreeCleanupPlan::new(vec![
        WorktreePlanEntry::new(&parent, None),
        WorktreePlanEntry::from_listing(row_for(&listed, &a)),
        WorktreePlanEntry::from_listing(row_for(&listed, &b)),
    ]);
    let report = remover.execute_plan(&plan);
    assert!(report.all_removed(), "all removed: {report:?}");
    assert!(!parent.exists(), "parent removed after its children");
}
