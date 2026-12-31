//! spiral_cli::notify - the attention-event watcher (issue #298): the
//! thread `spiral serve` runs beside its request loop. Every
//! [`WATCH_INTERVAL_SECONDS`] it reads the trace store and its own
//! state, appends every newly detected attention event to the
//! notifications log - the fallback channel (`spiral_store::
//! notifications`), the record `GET /api/notifications` serves - and,
//! when and only when the operator opted in, sends the desktop
//! notification. The opt-in lives in the user-state store (issue
//! #297's `app` namespace, key [`spiral_core::notifications::
//! OPT_IN_KEY`]), written by the app's settings toggle through the
//! console credential's own map: the watcher fails closed on any
//! unreadable store - off is the default and the silent reading.
//!
//! The native send is a process spawn, no new dependency (ADR-0001
//! D13): macOS `osascript display notification`, Linux `notify-send`,
//! every other platform - and every failure of those two - falls back
//! to the log the event is already in. A native failure never stops
//! the watcher.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use spiral_core::alerting::{due, open_wait, MAX_ALERTS_PER_TICK};
use spiral_core::factory::{Factory, Mode};
use spiral_core::notifications::{
    seed, AttentionEvent, Watch, NEEDS_INPUT, NEEDS_YOU, NEEDS_YOU_OPT_IN_KEY, OPT_IN_KEY,
    SCHEMA_VERSION,
};
use spiral_store::trace::TraceStoreReader;

/// How often the watcher polls the store (the dashboard's own loads
/// ride a slower cadence; attention wants to be prompt and the read is
/// a bounded tail).
pub const WATCH_INTERVAL_SECONDS: u64 = 15;

/// The notifications log's default read limit (`/api/notifications`).
pub const LOG_LIMIT: usize = 100;

/// One watcher tick's counts, the test contract's view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tick {
    /// Events the store answered with.
    pub detected: usize,
    /// Events appended to the log (the fallback channel, always).
    pub logged: usize,
    /// Desktop notifications the native backend accepted.
    pub notified: usize,
}

/// The watcher's loop: seed the registry from what the store already
/// holds (a restart is quiet - issue #298), then one bounded tick
/// every interval. Errors at every seam answer as an empty tick and
/// the loop carries on; the watcher never exits the serve process.
pub fn watch(home: PathBuf, factory_root: PathBuf) -> ! {
    let mut watch = Watch::new();
    // The reader never fails to open; a missing store reads empty.
    if let Ok(batch) = TraceStoreReader::open(home.clone()).read_all_items() {
        for trace in batch.traces.values() {
            seed(&trace.spans, &mut watch);
        }
    }
    loop {
        tick(&home, &mut watch, send_native);
        // Re-read every tick, so turning alerting on or off needs no
        // restart; a definition that does not load alerts nobody.
        if let Ok((factory, _, _)) = spiral_store::factory_files::load_factory(&factory_root) {
            alert_tick(&home, &factory, &crate::run::now_utc(), send_native);
        }
        std::thread::sleep(Duration::from_secs(WATCH_INTERVAL_SECONDS));
    }
}

/// One tick: detect, log - always - and notify, opt-in only. The
/// `native` parameter is the desktop backend's seam: production hands
/// [`send_native`], tests hand a spy, so the opt-in's effect is
/// observable without a notification center.
pub fn tick(home: &Path, watch: &mut Watch, native: fn(&str, &str) -> bool) -> Tick {
    let mut report = Tick::default();

    let events = {
        // The reader never fails to open; the read itself can on a
        // broken store, and the tick answers empty and stays alive.
        let Ok(batch) = TraceStoreReader::open(home).read_all_items() else {
            return report;
        };
        let mut events: Vec<AttentionEvent> = Vec::new();
        for trace in batch.traces.values() {
            events.extend(spiral_core::notifications::detect(&trace.spans, watch));
        }
        events
    };
    report.detected = events.len();

    // The fallback channel: every event lands, opt-in or not -
    // `GET /api/notifications` serves this record, and a watcher whose
    // log append failed still goes home with its registry current.
    match spiral_store::notifications::append_events(home, &events) {
        Ok(count) => report.logged = count,
        Err(_) => report.logged = 0,
    }

    // The loud channel, the opt-in's only effect (issue #298): off by
    // default, read from the store on every tick, and a refused or
    // missing backend is the log - never a panic.
    // A raised needs-you flag answers its own toggle (issue #5176), every
    // other kind the first one.
    let attention = opt_in(home, OPT_IN_KEY);
    let needs_you = opt_in(home, NEEDS_YOU_OPT_IN_KEY);
    for event in &events {
        let wanted = if event.kind == NEEDS_YOU {
            needs_you
        } else {
            attention
        };
        if wanted && native(event.title(), &event.body()) {
            report.notified += 1;
        }
    }
    report
}

/// One tick of the repeat alerts (issue #5169): at most one alert per
/// wait and interval, oldest wait first. The notifications log is the
/// record of what went out, so a restart replays nothing. Past the
/// repeat count the wait is also queued on the escalation target's
/// outbox channel, which `spiral outbox dispatch` delivers. Returns the
/// repeat alerts logged.
pub fn alert_tick(
    home: &Path,
    factory: &Factory,
    now: &str,
    native: fn(&str, &str) -> bool,
) -> usize {
    let Some(config) = factory.alerting.as_ref().filter(|config| config.enabled) else {
        return 0;
    };
    let Some(now_epoch) = spiral_core::watch::ts_epoch(now) else {
        return 0;
    };
    let Ok(batch) = TraceStoreReader::open(home).read_all_items() else {
        return 0;
    };
    let mut waits = Vec::new();
    for (item, trace) in &batch.traces {
        let state = spiral_core::state::fold(&trace.spans).state;
        let Some(wait) = open_wait(state, &trace.spans) else {
            continue;
        };
        if let Some(due) = due(config, &wait, now_epoch) {
            waits.push((wait, due, item.to_string()));
        }
    }
    if waits.is_empty() {
        return 0;
    }
    waits.sort_by(|a, b| a.0.since.cmp(&b.0.since));
    let sent: BTreeSet<String> = spiral_store::notifications::read_events(home, usize::MAX)
        .into_iter()
        .map(|event| event.span_id)
        .collect();
    let loud = opt_in(home, OPT_IN_KEY);
    let mut logged = 0;
    for (wait, due, item) in waits {
        let key = format!("{}:repeat-{}", wait.id, due.repeat);
        if logged == MAX_ALERTS_PER_TICK || sent.contains(&key) {
            continue;
        }
        let event = AttentionEvent {
            v: SCHEMA_VERSION,
            kind: NEEDS_INPUT.to_string(),
            item: item.clone(),
            run: None,
            ts: now.to_string(),
            span_id: key,
            detail: format!("still waiting since {}: {}", wait.since, wait.reason),
            factory: String::new(),
            source: "spiral".to_string(),
            origin: None,
            tool_output: None,
        };
        // Logged before it is shown: an unwritable log must not turn
        // into a popup every tick.
        if spiral_store::notifications::append_events(home, std::slice::from_ref(&event)).is_err() {
            break;
        }
        logged += 1;
        if loud {
            native(event.title(), &event.body());
        }
        // Under the same per-interval and per-tick limits as the alert,
        // so a target that cannot be reached is tried once an interval.
        if due.escalate && factory.modes.outbox != Mode::Off {
            // The message is the same for the whole wait, so it queues once.
            let body = format!(
                "{item} has waited for an answer since {}: {}",
                wait.since, wait.reason
            );
            let channel = factory
                .outbox
                .as_ref()
                .map(|outbox| outbox.channel.as_str());
            if let Err(why) =
                crate::outbox::escalate(home, &config.escalate_to, channel, &item, &body, now)
            {
                eprintln!("spiral serve: the wait on {item} did not escalate: {why}");
            }
        }
    }
    logged
}

/// The opt-in's reading (issue #298): true only when the console
/// identity's user-state map (issue #297's `app` namespace) carries
/// `key` as a JSON `true`. Every
/// failure path - no store, unreadable map, a missing key, any other
/// value - answers false: the watcher must not exist without the
/// permission it has.
fn opt_in(home: &Path, key: &str) -> bool {
    spiral_store::user_state::UserStateStore::open(home)
        .and_then(|store| {
            store
                .read_namespace(
                    crate::serve::DASHBOARD_CREDENTIAL_ID,
                    spiral_core::user_state::APP_NAMESPACE,
                )
                .map_err(|_| std::io::Error::other("the user-state read failed"))
        })
        .ok()
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry.key == key)
                .map(|entry| entry.value == serde_json::json!(true))
        })
        .unwrap_or(false)
}

/// The native desktop notification, the process-spawn edge (ADR-0001
/// D13: no notification crates on the list). `true` says the backend
/// accepted - the exit status, never a guarantee the user saw it.
/// Every other platform answers false; the log channel already holds
/// the event.
#[must_use]
pub fn send_native(title: &str, body: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display notification {} with title {}",
            script_escape(body),
            script_escape(title)
        );
        std::process::Command::new("osascript")
            .args(["-e", &script])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("notify-send")
            .args([title, body])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (title, body);
        false
    }
}

/// The AppleScript string literal: backslash and double quote are the
/// whole escape grammar - the item names and the failure notes are
/// attacker-shaped here, so nothing else survives a handcrafted body.
/// Compiled everywhere so the tests can pin the grammar; only the
/// macOS backend's spawn reads it.
#[must_use]
pub fn script_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use spiral_core::notifications::SCHEMA_VERSION;
    use spiral_store::trace::TraceStore;
    use spiral_store::user_state::UserStateStore;

    use super::*;

    /// A unique throwaway home, `std` only (ADR-0001 D13).
    fn temp_home(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!(
            "spiral-notify-{name}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&home);
        home
    }

    /// A home the opt-in answered yes for: the console identity's map
    /// carries the key as `true` (issue #297's spelling).
    fn opted_in_home(name: &str) -> PathBuf {
        let home = temp_home(name);
        let store = UserStateStore::open(&home).expect("the store opens");
        store
            .upsert(
                crate::serve::DASHBOARD_CREDENTIAL_ID,
                spiral_core::user_state::APP_NAMESPACE,
                spiral_core::notifications::OPT_IN_KEY,
                serde_json::json!(true),
                None,
                0,
            )
            .expect("the opt-in lands");
        home
    }

    /// A failing run appended to the store: the attention the watcher
    /// answers with a first event.
    fn failing_store(home: &Path, ts: &str) {
        let store = TraceStore::open(home.to_path_buf()).expect("the store opens");
        let item: spiral_core::span::ItemRef =
            "owner/repo#298".parse().expect("the item ref parses");
        store
            .append(&spiral_core::span::Span::new(
                spiral_core::span::span_id("daemon", &format!("{ts}:failed")),
                ts.into(),
                Some(item.clone()),
                Some(11),
                spiral_core::span::Stage::Run,
                "run_started",
                "daemon",
                "3fa9c1e2b7d0",
                spiral_core::serde_json::Map::new(),
            ))
            .expect("the append lands");
        store
            .append(&spiral_core::span::Span::new(
                spiral_core::span::span_id("daemon", &format!("{ts}:action")),
                "2026-12-18T09:31:00Z".into(),
                Some(item),
                Some(11),
                spiral_core::span::Stage::Run,
                "action_failed",
                "daemon",
                "3fa9c1e2b7d0",
                spiral_core::serde_json::json!({"status": "failed"})
                    .as_object()
                    .cloned()
                    .expect("the attrs"),
            ))
            .expect("the append lands");
    }

    /// The native spy that always accepts.
    fn yes_native(title: &str, body: &str) -> bool {
        let _ = (title, body);
        true
    }

    /// The native spy that always refuses (no backend on this host).
    fn no_native(_title: &str, _body: &str) -> bool {
        false
    }

    #[test]
    fn the_opt_in_defaults_to_off() {
        assert!(
            !opt_in(&temp_home("default"), OPT_IN_KEY),
            "no store, no opt-in"
        );
        let home = temp_home("explicit-off");
        let store = UserStateStore::open(&home).expect("the store opens");
        store
            .upsert(
                crate::serve::DASHBOARD_CREDENTIAL_ID,
                spiral_core::user_state::APP_NAMESPACE,
                spiral_core::notifications::OPT_IN_KEY,
                serde_json::json!(false),
                None,
                0,
            )
            .expect("the refusal lands");
        assert!(!opt_in(&home, OPT_IN_KEY));
    }

    #[test]
    fn a_true_opt_in_gates_the_native_send() {
        let home = opted_in_home("on");
        failing_store(&home, "2026-12-18T09:30:00Z");

        let mut watch = Watch::new();
        let report = tick(&home, &mut watch, yes_native);
        assert_eq!(report.detected, 1, "the failure is one event");
        assert_eq!(report.logged, 1, "the log holds it too");
        assert_eq!(report.notified, 1, "the opt-in lets the popup through");

        // The second tick answers nothing: the registry holds the span.
        let again = tick(&home, &mut watch, yes_native);
        assert_eq!(again.detected, 0);
        assert_eq!(again.logged, 0);
        assert_eq!(again.notified, 0);
    }

    #[test]
    fn the_opt_out_keeps_the_log_and_drops_the_popup() {
        let home = temp_home("off");
        failing_store(&home, "2026-12-18T09:30:00Z");
        let mut watch = Watch::new();
        let report = tick(&home, &mut watch, yes_native);
        assert_eq!(report.logged, 1, "the fallback channel always records");
        assert_eq!(report.notified, 0, "off is silent");
    }

    #[test]
    fn a_refused_backend_still_logs() {
        let home = opted_in_home("no-backend");
        failing_store(&home, "2026-12-18T09:30:00Z");
        let mut watch = Watch::new();
        let report = tick(&home, &mut watch, no_native);
        assert_eq!(report.logged, 1);
        assert_eq!(report.notified, 0);
        let read = spiral_store::notifications::read_events(&home, LOG_LIMIT);
        assert_eq!(read.len(), 1, "the log is the durable answer");
        assert_eq!(read[0].v, SCHEMA_VERSION);
        assert_eq!(read[0].detail, "the run failed");
    }

    #[test]
    fn the_seeded_restart_is_quiet() {
        let home = temp_home("seeded");
        failing_store(&home, "2026-12-18T09:30:00Z");
        let mut watch = Watch::new();
        // The watcher's own first pass: seed everything the store holds.
        let batch = TraceStoreReader::open(&home)
            .read_all_items()
            .expect("the batch");
        for trace in batch.traces.values() {
            seed(&trace.spans, &mut watch);
        }
        let report = tick(&home, &mut watch, yes_native);
        assert_eq!(report, Tick::default(), "a quiet restart");
    }

    #[test]
    fn the_needs_you_toggle_and_the_other_are_independent() {
        for (key, expected) in [(OPT_IN_KEY, 1), (NEEDS_YOU_OPT_IN_KEY, 1)] {
            let home = temp_home(key);
            let stored = UserStateStore::open(&home).and_then(|store| {
                store
                    .upsert(
                        crate::serve::DASHBOARD_CREDENTIAL_ID,
                        spiral_core::user_state::APP_NAMESPACE,
                        key,
                        serde_json::json!(true),
                        None,
                        0,
                    )
                    .map_err(|_| std::io::Error::other("the opt-in did not land"))
            });
            assert!(stored.is_ok());
            // One failed run and one raise: each toggle pops its own only.
            failing_store(&home, "2026-12-18T09:30:00Z");
            let item = "owner/repo#298".to_string();
            assert_eq!(
                crate::needs_you::run(&[
                    item,
                    "--reason".into(),
                    "pick one".into(),
                    "--home".into(),
                    home.to_string_lossy().into_owned(),
                ]),
                0
            );
            let report = tick(&home, &mut Watch::new(), yes_native);
            assert_eq!((report.logged, report.notified), (2, expected), "{key}");
        }
    }

    #[test]
    fn the_applescript_escape_holds_its_grammar() {
        assert_eq!(script_escape("plain"), "plain");
        assert_eq!(script_escape("has \"quotes\""), "has \\\"quotes\\\"");
        assert_eq!(script_escape("back\\slash"), "back\\\\slash");
    }
}
