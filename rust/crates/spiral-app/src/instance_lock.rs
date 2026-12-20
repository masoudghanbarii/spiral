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
pub enum LockResult {
    /// We acquired the lock. The path is the lock file.
    Acquired(PathBuf),
    /// Another instance (PID) holds the lock.
    Held(PathBuf, u32),
    /// An error occurred.
    Error(io::Error),
}
