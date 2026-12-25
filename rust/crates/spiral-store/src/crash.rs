//! Crash reports, kept on this machine: a panic writes one text file under
//! `<home>/crashes/` with the version, the place, the message and the
//! backtrace. Nothing is ever sent anywhere; the person decides whether to
//! attach the file to an issue.

use std::backtrace::Backtrace;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// How many reports stay; the oldest go first.
pub const KEEP: usize = 20;

/// Write a report for every panic from here on, then run the hook that was
/// installed before (the usual message on stderr). `app` names the program.
pub fn install(app: &'static str, version: &'static str, home: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let text = format!(
            "{app} {version} ({} {})\nthread: {}\n{info}\n\n{}\n",
            std::env::consts::OS,
            std::env::consts::ARCH,
            thread.name().unwrap_or("unnamed"),
            Backtrace::force_capture(),
        );
        match write(&home, app, SystemTime::now(), &text) {
            Ok(path) => eprintln!("{app}: crash report written to {}", path.display()),
            Err(e) => eprintln!("{app}: could not write a crash report: {e}"),
        }
        previous(info);
    }));
}

/// Write one report and drop all but the newest [`KEEP`]. The name starts
/// with the time in milliseconds, so names sort by age.
fn write(home: &Path, app: &str, now: SystemTime, text: &str) -> io::Result<PathBuf> {
    let dir = home.join("crashes");
    fs::create_dir_all(&dir)?;
    let millis = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let path = dir.join(format!("{millis:015}-{app}-{}.txt", std::process::id()));
    fs::write(&path, text)?;

    let mut reports: Vec<PathBuf> = fs::read_dir(&dir)?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "txt"))
        .collect();
    reports.sort();
    let extra = reports.len().saturating_sub(KEEP);
    for old in &reports[..extra] {
        let _ = fs::remove_file(old);
    }
    Ok(path)
}
