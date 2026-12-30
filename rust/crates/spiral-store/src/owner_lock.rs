//! Who works for a data folder (issue #5304). `serve`, `run` and `intake`
//! work side by side on one home, but a second process of the same role
//! would take the same work twice, so each role has one owner lock.
//!
//! The lock is the kernel's, on `<home>/owner-<role>.lock`: it is free the
//! moment its owner ends, however it ends, so a dead owner needs no
//! cleanup and neither a process id nor a hostname decides who is alive.
//! The process id in the file only names the owner in the refusal.

use std::fs::{File, TryLockError};
use std::io::{self, Read, Write};
use std::path::Path;

/// The held role; free again when dropped.
#[derive(Debug)]
pub struct OwnerLock {
    _file: File,
}

/// Own `role` in `home`, or say why this process must not work. A lock
/// that cannot be asked for proves nothing about the owner, so it refuses
/// too.
pub fn claim(home: &Path, role: &str) -> Result<OwnerLock, String> {
    let path = home.join(format!("owner-{role}.lock"));
    let words = |error: io::Error| format!("cannot lock {}: {error}", path.display());
    std::fs::create_dir_all(home).map_err(words)?;
    let mut file = File::options()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(words)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let mut pid = String::new();
            let owner = match file.read_to_string(&mut pid) {
                Ok(_) if !pid.trim().is_empty() => format!(" (process {})", pid.trim()),
                _ => String::new(),
            };
            return Err(format!(
                "another `spiral {role}`{owner} already works for {}; \
                 stop it first, or set SPIRAL_HOME to another folder",
                home.display()
            ));
        }
        Err(TryLockError::Error(error)) => return Err(words(error)),
    }
    file.set_len(0).map_err(words)?;
    writeln!(file, "{}", std::process::id()).map_err(words)?;
    Ok(OwnerLock { _file: file })
}
