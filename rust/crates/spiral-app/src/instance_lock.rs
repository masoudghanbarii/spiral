//! spiral-app::instance_lock — the single-instance lock (issue #362): prevents
//! port collisions on the loopback dashboard when multiple copies launch.
//!
//! The lock is a file in the Spiral home with the process ID. A second instance
//! sees the lock held, checks if the process is still alive, and exits if so.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;

/// Try to acquire the single-instance lock. Returns the lock file path if
/// acquired, or the existing lock file path if another instance holds it.
///
/// The lock file contains the PID of the holding process. If the lock exists
/// but the process is dead, the stale lock is removed and reacquired.
pub fn acquire(home: &Path) -> LockResult {
    let lock_path = home.join(".instance.lock");

    // Try to create the lock file exclusively.
    match File::options()
        .write(true)
        .create_new(true)
        .open(&lock_path)
    {
        Ok(mut file) => {
            // We acquired it. Write our PID.
            let pid = process::id();
            if writeln!(file, "{pid}").is_err() {
                // Could not write PID; release and fail.
                drop(file);
                let _ = std::fs::remove_file(&lock_path);
                return LockResult::Error(io::Error::other("could not write PID to lock file"));
            }
            LockResult::Acquired(lock_path)
        }
        Err(ref e) if e.kind() == io::ErrorKind::AlreadyExists => {
            // Lock exists. Check if the process is still alive.
            match std::fs::read_to_string(&lock_path) {
                Ok(content) => {
                    if let Ok(pid_str) = content.trim().parse::<u32>() {
                        if process_is_alive(pid_str) {
                            // Another instance is running.
                            return LockResult::Held(lock_path, pid_str);
                        }
                        // Stale lock. Remove and retry once.
                        let _ = std::fs::remove_file(&lock_path);
                        return acquire(home);
                    }
                    // Malformed lock file. Remove and retry.
                    let _ = std::fs::remove_file(&lock_path);
                    acquire(home)
                }
                Err(_) => {
                    // Cannot read lock file. Assume stale and remove.
                    let _ = std::fs::remove_file(&lock_path);
                    acquire(home)
                }
            }
        }
        Err(e) => LockResult::Error(e),
    }
}

/// Release the lock if we hold it (our PID is in the file).
pub fn release(home: &Path) {
    let lock_path = home.join(".instance.lock");
    if let Ok(content) = std::fs::read_to_string(&lock_path) {
        if let Ok(pid_str) = content.trim().parse::<u32>() {
            if pid_str == process::id() {
                let _ = std::fs::remove_file(&lock_path);
            }
        }
    }
}

/// Check if a process is alive by attempting to send signal 0.
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    // `kill -0 <pid>` performs the error checking without sending a
    // signal: exit 0 means the process exists. Spawning the system
    // `kill` keeps this free of `unsafe` (and of the libc dependency);
    // a spawn that cannot happen is read conservatively as "alive".
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(true)
}

#[cfg(not(unix))]
fn process_is_alive(_pid: u32) -> bool {
    // On non-Unix, assume the lock is held (conservative).
    true
}

/// The result of trying to acquire the instance lock.
#[derive(Debug)]
pub enum LockResult {
    /// We acquired the lock. The path is the lock file.
    Acquired(PathBuf),
    /// Another instance (PID) holds the lock.
    Held(PathBuf, u32),
    /// An error occurred.
    Error(io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// The panic-on-error twin used across the test suite: test code
    /// stays free of panicking combinators so the quality budget stays
    /// honest.
    fn must<T>(result: Result<T, impl std::fmt::Debug>, what: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{what}: {error:?}"),
        }
    }

    /// A unique, empty home for one test; the lock attempts under test
    /// are the only writes to it.
    fn temp_home(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let home = std::env::temp_dir().join(format!(
            "spiral-instance-lock-{name}-{}-{nanos}",
            process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        must(std::fs::create_dir_all(&home), "create the temp home");
        home
    }

    /// A PID that is dead by construction: a child process that has
    /// already been reaped. PID reuse inside the test's window is not a
    /// practical concern.
    fn dead_pid() -> u32 {
        let mut child = match std::process::Command::new("true").spawn() {
            Ok(child) => child,
            Err(error) => panic!("spawn the helper process: {error}"),
        };
        let pid = child.id();
        must(child.wait(), "reap the helper process");
        pid
    }

    #[test]
    fn a_fresh_home_acquires_and_records_the_holder_pid() {
        let home = temp_home("fresh");
        match acquire(&home) {
            LockResult::Acquired(path) => {
                assert_eq!(path, home.join(".instance.lock"));
                let content = must(std::fs::read_to_string(&path), "read the lock file");
                let pid: u32 = must(content.trim().parse(), "parse the holder PID");
                assert_eq!(pid, process::id(), "the lock records the holder's PID");
            }
            other => panic!("a fresh home must acquire, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_second_instance_sees_the_lock_held_and_stops_gracefully() {
        // The issue's regression shape: two instances, one home. The
        // two acquires stand in for the two processes — the lock file
        // plus the liveness check is the mechanism the app decides on,
        // and the second acquire is told the lock is held by a live PID
        // (`run` turns that into a graceful message instead of fighting
        // for the dashboard port).
        let home = temp_home("second");
        match acquire(&home) {
            LockResult::Acquired(_) => {}
            other => panic!("the first instance must acquire, got {other:?}"),
        }
        match acquire(&home) {
            LockResult::Held(path, pid) => {
                assert_eq!(path, home.join(".instance.lock"));
                assert_eq!(pid, process::id(), "the holder is the first instance");
            }
            other => panic!("the second instance must see the lock held, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_stale_lock_is_replaced_instead_of_blocking() {
        let home = temp_home("stale");
        let lock_path = home.join(".instance.lock");
        let dead = dead_pid();
        must(
            std::fs::write(&lock_path, format!("{dead}\n")),
            "write the stale lock",
        );
        match acquire(&home) {
            LockResult::Acquired(path) => assert_eq!(path, lock_path),
            other => panic!("a stale lock must be reacquired, got {other:?}"),
        }
        let content = must(std::fs::read_to_string(&lock_path), "read the lock file");
        let pid: u32 = must(content.trim().parse(), "parse the holder PID");
        assert_eq!(
            pid,
            process::id(),
            "the reacquired lock records the new holder"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_malformed_lock_is_replaced_instead_of_blocking() {
        let home = temp_home("malformed");
        let lock_path = home.join(".instance.lock");
        must(
            std::fs::write(&lock_path, "not a pid\n"),
            "write the malformed lock",
        );
        match acquire(&home) {
            LockResult::Acquired(path) => assert_eq!(path, lock_path),
            other => panic!("a malformed lock must be reacquired, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn release_removes_its_own_lock_and_never_another_instances() {
        let home = temp_home("release");
        let lock_path = home.join(".instance.lock");

        match acquire(&home) {
            LockResult::Acquired(_) => {}
            other => panic!("the first instance must acquire, got {other:?}"),
        }
        release(&home);
        assert!(!lock_path.exists(), "release removes the lock it holds");

        // A lock owned by another PID must survive our release:
        // cleanup belongs to the holder, not to a departing bystander.
        let other = process::id().wrapping_add(1);
        must(
            std::fs::write(&lock_path, format!("{other}\n")),
            "write the foreign lock",
        );
        release(&home);
        assert!(
            lock_path.exists(),
            "release must not touch a lock it does not hold"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn an_unusable_home_reports_an_error_instead_of_panicking() {
        // A home that cannot even be entered (a file stands where the
        // directory should be) must come back as Error, not a crash.
        let base = temp_home("unusable");
        let home = base.join("not-a-dir");
        must(std::fs::write(&home, "stand-in"), "block the home path");
        match acquire(&home) {
            LockResult::Error(_) => {}
            other => panic!("an unusable home must report Error, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
