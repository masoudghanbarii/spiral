//! The ownership recheck behind a stop (issue #4679): may this run take
//! another step? Every read is retried a bounded number of times, and a
//! read that still fails interrupts the run: it never counts as "owned".
//!
//! The second half is the record of a builder's process group, kept while
//! the group may be alive, so a later runner start can end a turn that an
//! interrupt did not reach.

use serde::{Deserialize, Serialize};
use spiral_core::run_control as control;
use spiral_core::run_ownership::{fence, Fence, RunOwnership};
use spiral_core::span::{ItemRef, Span};
use spiral_store::run_ownership::OwnershipStore;
use spiral_store::trace::TraceStore;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Reads made before a state counts as unreadable.
pub const READ_ATTEMPTS: u32 = 3;
const READ_PAUSE: Duration = Duration::from_millis(100);

/// Run `read` until it succeeds, at most [`READ_ATTEMPTS`] times.
///
/// # Errors
/// The last attempt's error.
pub fn retried<T>(mut read: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut outcome = read();
    for attempt in 1..READ_ATTEMPTS {
        if outcome.is_ok() {
            break;
        }
        std::thread::sleep(READ_PAUSE * attempt);
        outcome = read();
    }
    outcome
}

/// The recheck's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recheck {
    /// The run owns its item and nobody asked it to stop.
    Owned,
    /// An operator's stop is waiting for this run.
    StopRequested,
    /// The ownership record names another run or epoch.
    NotOwned,
    /// The trail or the record could not be read, or the run's claim was
    /// never persisted.
    Unreadable,
}

/// The decision over one read of the item's trail and ownership record.
/// Epoch `0` is a claim that never reached the ledger.
pub fn recheck_with(
    read: impl FnMut() -> io::Result<(Vec<Span>, Option<RunOwnership>)>,
    run: u64,
    epoch: u64,
) -> Recheck {
    match retried(read) {
        Err(error) => {
            eprintln!("spiral runner: run {run}'s ownership is unreadable: {error}");
            Recheck::Unreadable
        }
        Ok((spans, _)) if control::stop_pending(&spans, run) => Recheck::StopRequested,
        Ok(_) if epoch == 0 => Recheck::Unreadable,
        // A record that is gone (a ledger set aside) names no other owner.
        Ok((_, None)) => Recheck::Unreadable,
        Ok((_, record)) if fence(record.as_ref(), &run.to_string(), epoch) == Fence::Current => {
            Recheck::Owned
        }
        Ok(_) => Recheck::NotOwned,
    }
}

/// [`recheck_with`] over the store.
pub fn recheck(store: &TraceStore, item: &ItemRef, run: u64, epoch: u64) -> Recheck {
    let ownership = OwnershipStore::new(store.home());
    recheck_with(
        || {
            let spans = store.read_item_strict(item)?.spans;
            Ok((spans, ownership.record(item)?))
        },
        run,
        epoch,
    )
}

// ------------------------------------------------- the process record

/// A builder process group that may still be running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessRecord {
    /// The work item.
    pub item: ItemRef,
    /// The run.
    pub run: u64,
    /// The group leader.
    pub pid: u32,
    /// The leader's start time as `ps` spells it: a reused pid differs.
    pub started: String,
    /// The boot the processes belong to ([`boot_id`]).
    pub boot: String,
    /// Survivors of a failed interrupt, each with its start time.
    #[serde(default)]
    pub members: Vec<(u32, String)>,
}

/// Where the records are kept.
pub(crate) fn records_dir(store: &TraceStore) -> PathBuf {
    store.home().join("queue").join("unstopped")
}

/// The record of one run.
pub fn record_path(store: &TraceStore, item: &ItemRef, run: u64) -> PathBuf {
    records_dir(store).join(format!(
        "{}__{}__{}-{run}.json",
        item.owner, item.repo, item.issue
    ))
}

fn output_of(program: &str, args: &[&str]) -> io::Result<std::process::Output> {
    std::process::Command::new(program)
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .args(args)
        .output()
}

fn text_of(program: &str, args: &[&str]) -> io::Result<String> {
    let output = output_of(program, args)?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || text.is_empty() {
        return Err(io::Error::other(format!("{program} failed")));
    }
    Ok(text)
}

/// An id that changes at every boot.
///
/// # Errors
/// The system did not name one.
pub fn boot_id() -> io::Result<String> {
    if cfg!(target_os = "linux") {
        let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        Ok(id.trim().to_string())
    } else {
        text_of("sysctl", &["-n", "kern.bootsessionuuid"])
    }
}

/// `ps -p`'s answer. It says "no such process" with status 1 and nothing
/// printed; every other silence is a failure, never an absence.
fn parse_started(code: Option<i32>, stdout: &str, stderr: &str) -> io::Result<Option<String>> {
    let (out, err) = (stdout.trim(), stderr.trim());
    match code {
        Some(0) if !out.is_empty() => Ok(Some(out.to_string())),
        Some(1) if out.is_empty() && err.is_empty() => Ok(None),
        _ => Err(io::Error::other(format!("ps failed ({code:?}): {err}"))),
    }
}

/// The start time of `pid`; `None` when no such process exists.
fn started_at(pid: u32) -> io::Result<Option<String>> {
    let output = output_of("ps", &["-o", "lstart=", "-p", &pid.to_string()])?;
    parse_started(
        output.status.code(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

/// Does any process still run in group `pgid`?
fn group_runs(pgid: u32) -> io::Result<bool> {
    let table = text_of("ps", &["-A", "-o", "pgid=,stat="])?;
    Ok(table.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next().and_then(|group| group.parse().ok()) == Some(pgid)
            && !fields.next().is_some_and(|stat| stat.starts_with('Z'))
    }))
}

fn write_record(path: &Path, record: &ProcessRecord) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec(record)?)?;
    std::fs::rename(&temporary, path)
}

/// Write the record of a child just spawned. A child whose identity or
/// boot cannot be read is not recorded: nothing could verify it later.
pub(crate) fn record_process(path: &Path, item: &ItemRef, run: u64, pid: u32) {
    let written = started_at(pid).and_then(|started| {
        let Some(started) = started else {
            return Ok(());
        };
        let record = ProcessRecord {
            item: item.clone(),
            run,
            pid,
            started,
            boot: boot_id()?,
            members: Vec::new(),
        };
        write_record(path, &record)
    });
    if let Err(e) = written {
        eprintln!("spiral runner: could not record run {run}'s process: {e}");
    }
}

/// Add the processes a failed interrupt left running to the record.
pub(crate) fn record_survivors(path: &Path, survivors: &[u32]) {
    let written = std::fs::read(path).and_then(|bytes| {
        let mut record: ProcessRecord = serde_json::from_slice(&bytes)?;
        record.members = survivors
            .iter()
            .filter_map(|&pid| Some((pid, started_at(pid).ok()??)))
            .collect();
        write_record(path, &record)
    });
    if let Err(e) = written {
        eprintln!("spiral runner: could not record surviving processes: {e}");
    }
}

/// What became of a recorded process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovered {
    /// Nothing is on record.
    NoRecord,
    /// The group is gone and its record removed.
    Gone,
    /// It may still run: the record stays for the next look.
    Alive,
}

/// Stop what a record names, signalling only a process whose boot and
/// start time still match. A record that does not parse is set aside: it
/// can name nothing to stop.
pub fn stop_recorded(path: &Path) -> Recovered {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Recovered::NoRecord,
        Err(e) => {
            eprintln!("spiral runner: could not read a process record: {e}");
            return Recovered::Alive;
        }
    };
    // Pid 0 and 1 would name far more than one builder's group.
    let parsed = serde_json::from_slice::<ProcessRecord>(&bytes)
        .ok()
        .filter(|record| record.pid > 1);
    let Some(record) = parsed else {
        eprintln!(
            "spiral runner: the process record {} does not parse",
            path.display()
        );
        let _ = std::fs::rename(path, path.with_extension("unreadable"));
        return Recovered::NoRecord;
    };
    match stop_verified(&record) {
        Ok(true) => {
            let _ = std::fs::remove_file(path);
            Recovered::Gone
        }
        Ok(false) => {
            eprintln!(
                "spiral runner: run {}'s processes are not confirmed gone",
                record.run
            );
            Recovered::Alive
        }
        Err(e) => {
            eprintln!("spiral runner: could not check processes: {e}");
            Recovered::Alive
        }
    }
}

/// `true` once nothing of the record can still run.
fn stop_verified(record: &ProcessRecord) -> io::Result<bool> {
    // Nothing outlives a reboot, and its numbers now name other things.
    if record.boot != boot_id()? {
        return Ok(true);
    }
    let leader = started_at(record.pid)?;
    let mut verified = Vec::new();
    if leader.as_ref() == Some(&record.started) {
        verified.push(record.pid);
    }
    for (pid, started) in &record.members {
        if *pid > 1 && *pid != record.pid && started_at(*pid)?.as_ref() == Some(started) {
            verified.push(*pid);
        }
    }
    for pid in verified {
        if !crate::agent::stop_tree(pid, &mut || Ok(true)) {
            return Ok(false);
        }
    }
    // Members of a leaderless group that nothing on record identifies are
    // never signalled. (A reused leader pid proves the group had emptied.)
    Ok(leader.is_some() || !group_runs(record.pid)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item() -> ItemRef {
        ItemRef::parse("octo/widget#1").expect("item")
    }

    fn owned(run: u64, epoch: u64) -> RunOwnership {
        RunOwnership {
            item: item(),
            epoch,
            run: run.to_string(),
            holder: None,
            claimed_at: 0,
        }
    }

    fn stop_span(run: u64) -> Span {
        control::record(&item(), 1.0, control::STOP_REQUESTED_KIND, run, 1, &[])
    }

    fn broken() -> io::Error {
        io::Error::other("read failed")
    }

    #[test]
    fn a_single_failed_read_does_not_interrupt_a_healthy_run() {
        let mut reads = 0;
        let answer = recheck_with(
            || {
                reads += 1;
                if reads == 1 {
                    Err(broken())
                } else {
                    Ok((Vec::new(), Some(owned(7, 1))))
                }
            },
            7,
            1,
        );
        assert_eq!((answer, reads), (Recheck::Owned, 2));
    }

    #[test]
    fn a_read_that_keeps_failing_is_unreadable_after_a_bounded_retry() {
        let mut reads = 0;
        let answer = recheck_with(
            || {
                reads += 1;
                Err(broken())
            },
            7,
            1,
        );
        assert_eq!((answer, reads), (Recheck::Unreadable, READ_ATTEMPTS));
    }

    #[test]
    fn each_readable_state_has_its_own_answer() {
        let answer = |spans: Vec<Span>, record: Option<RunOwnership>, epoch| {
            recheck_with(|| Ok((spans.clone(), record.clone())), 7, epoch)
        };
        assert_eq!(
            answer(vec![stop_span(7)], Some(owned(7, 1)), 1),
            Recheck::StopRequested
        );
        assert_eq!(answer(vec![], Some(owned(8, 2)), 1), Recheck::NotOwned);
        assert_eq!(answer(vec![], None, 1), Recheck::Unreadable);
        // The claim that never persisted is not ownership.
        assert_eq!(answer(vec![], None, 0), Recheck::Unreadable);
    }

    #[test]
    fn only_a_positive_answer_from_ps_means_no_process() {
        assert_eq!(parse_started(Some(1), "", "").expect("absent"), None);
        assert!(parse_started(Some(0), " Mon \n", "")
            .expect("runs")
            .is_some());
        assert!(parse_started(Some(1), "", "ps: cannot allocate").is_err());
        assert!(parse_started(Some(2), "", "").is_err());
        assert!(parse_started(Some(0), "", "").is_err());
        assert!(parse_started(None, "", "").is_err());
    }

    /// A shell leading its own group, with one `sleep` that outlives it.
    #[cfg(unix)]
    fn leaderless(path: &Path) -> u32 {
        use std::os::unix::process::CommandExt as _;
        let pids = path.with_extension("pid");
        let mut leader = std::process::Command::new("sh")
            .args(["-c", "sleep 60 >/dev/null & echo $! > \"$1\"; sleep 1", "_"])
            .arg(&pids)
            .process_group(0)
            .spawn()
            .expect("sh");
        record_process(path, &item(), 7, leader.id());
        leader.wait().expect("leader");
        std::fs::read_to_string(pids)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid")
    }

    #[cfg(unix)]
    #[test]
    fn a_leaderless_group_is_signalled_only_through_a_recorded_member() {
        let dir = std::env::temp_dir().join(format!("spiral-orphans-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("record.json");
        let member = leaderless(&path);
        assert_eq!(stop_recorded(&path), Recovered::Alive);
        assert!(started_at(member).expect("ps").is_some(), "not signalled");

        record_survivors(&path, &[member]);
        assert_eq!(stop_recorded(&path), Recovered::Gone);
        let state = output_of("ps", &["-o", "stat=", "-p", &member.to_string()]).expect("ps");
        let state = String::from_utf8_lossy(&state.stdout).trim().to_string();
        assert!(state.is_empty() || state.starts_with('Z'), "{state}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_recorded_group_is_stopped_and_a_reused_pid_is_left_alone() {
        use std::os::unix::process::CommandExt as _;
        let dir = std::env::temp_dir().join(format!("spiral-recheck-{}", std::process::id()));
        let path = dir.join("record.json");
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .expect("sleep");
        record_process(&path, &item(), 7, child.id());
        let mut record: ProcessRecord =
            serde_json::from_slice(&std::fs::read(&path).expect("record")).expect("parses");
        let boot = std::mem::replace(&mut record.boot, "another boot".into());
        std::fs::write(&path, serde_json::to_vec(&record).expect("json")).expect("writes");
        assert_eq!(stop_recorded(&path), Recovered::Gone);
        assert!(child.try_wait().expect("wait").is_none(), "another boot");

        record.boot = boot;
        let started = std::mem::replace(&mut record.started, "another".into());
        std::fs::write(&path, serde_json::to_vec(&record).expect("json")).expect("writes");
        assert_eq!(stop_recorded(&path), Recovered::Gone);
        assert!(child.try_wait().expect("wait").is_none(), "not ours");

        record.started = started;
        std::fs::write(&path, serde_json::to_vec(&record).expect("json")).expect("writes");
        // The test is the parent, so reaping happens here.
        let reaper = std::thread::spawn(move || child.wait().expect("wait"));
        assert_eq!(stop_recorded(&path), Recovered::Gone);
        assert!(!reaper.join().expect("reaper").success());
        assert_eq!(stop_recorded(&path), Recovered::NoRecord);

        std::fs::write(&path, b"{not json").expect("writes");
        assert_eq!(stop_recorded(&path), Recovered::NoRecord);
        assert!(path.with_extension("unreadable").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
