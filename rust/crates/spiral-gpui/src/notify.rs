//! spiral_gpui::notify - notification deep-linking and focus handling
//! (issue #1517): the desktop side of the attention channel. The
//! watcher in `spiral serve` detects attention events and writes them
//! to the notifications log (issue #298); this module turns one event
//! into a navigation: the payload type carries the class, the target
//! reference and the supplemental context, the click resolver maps
//! class + target to a route, and the focus handler brings the window
//! to the front - with an attention-request fallback when the OS
//! blocks the raise - so navigation always happens even when the
//! raise fails.
//!
//! Cold-start clicks (the app was not running when the toast was
//! clicked; the OS launches a fresh process) forward the payload to
//! the already-running instance through the single-instance handoff
//! file beside the notifications log, and exit: one window, one
//! resolver, one navigation.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use spiral_core::notifications::{AttentionEvent, NotificationClass};
use spiral_core::serde_json::{self, json, Value};

pub use spiral_core::notifications::Route;

/// The single-instance handoff directory under the spiral home
/// (issue #1517): the fresh process the OS launched from a notification
/// click writes the payload here and exits; the running instance polls
/// it and navigates.
const HANDOFF_DIR: &str = "notifications";
/// The running instance's marker file: its presence with a fresh mtime
/// says an instance is up; a stale one (older than the deadline) says
/// the last instance died without cleaning up.
pub const INSTANCE_FILE: &str = "instance";
/// How old the marker may be before a fresh process treats it as dead
/// (the running instance refreshes it every tick).
pub const INSTANCE_STALE_SECS: u64 = 30;
/// One forwarded payload's file, under the handoff directory.
pub const PAYLOAD_FILE: &str = "payload.json";
/// The raise request a plain second launch leaves for the running
/// instance (issue #3944): the fresh process writes it and exits, the
/// running app raises and focuses its window instead of the launch
/// vanishing. A file, not a signal, so it needs no permissions and the
/// running instance answers it on its next tick.
pub const FOCUS_FILE: &str = "focus";

/// One notification's deep-link payload (issue #1517): what the toast
/// carries - the class, the target the click resolves to, and the
/// supplemental context the issue names (run id, issue number, factory
/// version at the event time).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NotificationPayload {
    /// The class, as the wire kind string (`run_failed`, …).
    pub kind: String,
    /// The target reference, string form (`owner/repo#issue`).
    pub item: String,
    /// The agent run, when one carried the attention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
    /// The issue number, when the target is an issue reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    /// The factory version at the event time (ADR-0001 D9).
    pub factory: String,
    /// The causing span's id - the dedup key the running instance
    /// answers each payload once.
    pub span_id: String,
}

impl NotificationPayload {
    /// The payload one attention event carries (issue #1517): the
    /// class from its kind, the target reference, and the supplemental
    /// context the event's snapshots hold.
    #[must_use]
    pub fn from_event(event: &AttentionEvent) -> Self {
        let issue = event
            .item
            .rsplit_once('#')
            .and_then(|(_, number)| number.parse::<u64>().ok());
        Self {
            kind: event.kind.clone(),
            item: event.item.clone(),
            run: event.run,
            issue,
            factory: event.factory.clone(),
            span_id: event.span_id.clone(),
        }
    }

    /// The class this payload names; a kind this build does not know
    /// is [`NotificationClass::Unknown`], never a panic.
    #[must_use]
    pub fn class(&self) -> NotificationClass {
        NotificationClass::from_kind(&self.kind)
    }

    /// The route a click on this payload lands on (issue #1517): the
    /// resolver's one dispatch point, an exhaustive match over classes
    /// every class in
    /// [`spiral_core::notifications::ALL_CLASSES`] has a case, and the
    /// unknown-class fall-through records the payload in the log
    /// instead of dropping the click.
    #[must_use]
    pub fn resolve(&self) -> Resolved {
        let class = self.class();
        // The exhaustive match: a class added without a case here fails
        // the build, not the operator's click. A payload with no
        // resolvable target falls through to the fleet list - the
        // landing of last resort - before the class is even consulted.
        let route = if self.item.trim().is_empty() {
            Route::Fleet
        } else {
            match class {
                NotificationClass::RunFailed | NotificationClass::ItemRolledBack => {
                    Route::Item(self.item.clone())
                }
                NotificationClass::ItemParked | NotificationClass::ItemMerged => {
                    Route::Item(self.item.clone())
                }
                NotificationClass::MergeGateHeld
                | NotificationClass::NeedsYou
                | NotificationClass::NeedsInput => Route::Item(self.item.clone()),
                NotificationClass::Unknown => {
                    // Unknown class: the logged fallback to the fleet
                    // list, never a silent drop (pitfall: missing
                    // handler).
                    spiral_core::notifications::route_for(class, &self.item)
                }
            }
        };
        Resolved { route, class }
    }

    /// Serialise to the handoff file's JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }

    /// Read one payload back from its JSON text; a torn or unknown
    /// shape answers `None` - the caller treats it as "nothing to
    /// forward", never as an error.
    #[must_use]
    pub fn from_json(text: &str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }
}

/// What a payload click resolved to (issue #1517): the route and the
/// class it came from, so the caller can log an unknown class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The route to navigate to.
    pub route: Route,
    /// The class the payload named.
    pub class: NotificationClass,
}

/// The single-instance handshake's outcome (issue #1517), for the
/// tests and the launch path to tell apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handoff {
    /// Another instance is up: the payload was forwarded and this
    /// process should exit.
    Forwarded,
    /// Another instance is up and no payload came: it was asked to
    /// raise its window (issue #3944), and this process should exit.
    FocusRequested,
    /// No instance is up: this process is the one to run.
    Started,
}

/// The paths the handoff lives at under a spiral home (issue #1517),
/// one struct so the tests and the app agree on the seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffPaths {
    /// The directory both files live in.
    pub dir: PathBuf,
    /// The running instance's marker.
    pub instance: PathBuf,
    /// The forwarded payload's file.
    pub payload: PathBuf,
    /// The raise request's file (issue #3944).
    pub focus: PathBuf,
}

impl HandoffPaths {
    /// The paths under `home`.
    #[must_use]
    pub fn new(home: &Path) -> Self {
        let dir = home.join(HANDOFF_DIR);
        Self {
            instance: dir.join(INSTANCE_FILE),
            payload: dir.join(PAYLOAD_FILE),
            focus: dir.join(FOCUS_FILE),
            dir,
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The marker's content (issue #3944): the owning process id, then the
/// claim's unix seconds. The pid is what makes a crashed instance's
/// marker read as dead at once; the time keeps the staleness deadline.
fn marker_text() -> String {
    format!("{} {}", std::process::id(), now_secs())
}

/// The process id a marker names (issue #3944): only the two-token
/// format carries one. A lone number is an older build's timestamp,
/// not a pid, and answers `None` so the caller falls back to the age.
fn marker_pid(text: &str) -> Option<u32> {
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse().ok()?;
    parts.next().map(|_| pid)
}

/// Is `pid` a live process (issue #3944)? Signal 0 asks the kernel
/// without delivering anything; `EPERM` still means the process exists
/// it just is not ours to signal.
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: signal 0 performs only the existence/permission check;
    // it delivers nothing and touches no memory.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Without a portable way to probe a pid, the deadline alone is the
/// check: the marker still expires, it just cannot be confirmed early.
#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    true
}

/// Is an instance up (issue #1517, #3944): the marker exists, is
/// fresher than the deadline, and the process it names is still alive.
/// A marker left by a crashed instance reads as "no instance" the
/// moment that process is gone - never after a 30-second wait - so a
/// relaunch after a crash opens at once.
#[must_use]
pub fn instance_alive(paths: &HandoffPaths) -> bool {
    let Ok(text) = std::fs::read_to_string(&paths.instance) else {
        return false;
    };
    let Ok(meta) = std::fs::metadata(&paths.instance) else {
        return false;
    };
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    let Ok(age) = mtime.elapsed() else {
        return false;
    };
    if age.as_secs() >= INSTANCE_STALE_SECS {
        return false;
    }
    match marker_pid(&text) {
        Some(pid) => process_alive(pid),
        // An older build's marker has no pid: the deadline is all
        // there is, so a fresh one counts as alive.
        None => true,
    }
}

/// Claim the instance marker (issue #1517): this process writes its pid
/// and the claim time at startup and refreshes it beside every ingest
/// tick, so a fresh process launched by a notification click can tell
/// the app is up - and can tell a crash from a live instance.
pub fn claim_instance(paths: &HandoffPaths) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.dir)?;
    std::fs::write(&paths.instance, marker_text())
}

/// Release the instance marker on a clean quit (issue #3944): the
/// next launch then starts immediately, no deadline to wait out. Only
/// this process's own marker is removed, so a quitting instance never
/// erases a newer instance's claim.
pub fn release_instance(paths: &HandoffPaths) {
    let Ok(text) = std::fs::read_to_string(&paths.instance) else {
        return;
    };
    if marker_pid(&text) == Some(std::process::id()) {
        let _ = std::fs::remove_file(&paths.instance);
    }
}

/// The running instance's heartbeat (issue #1517): refresh the marker
/// so the staleness deadline never fires under a live app.
pub fn heartbeat(paths: &HandoffPaths) -> std::io::Result<()> {
    claim_instance(paths)
}

/// Forward one payload from a fresh process to the running instance
/// (issue #1517): write the payload file, then the marker - the marker
/// last, so a reader that sees a fresh marker without a payload finds
/// nothing to navigate and stays put. Answers whether the payload was
/// written; the caller exits either way once it has answered.
pub fn forward(paths: &HandoffPaths, payload: &NotificationPayload) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.dir)?;
    std::fs::write(&paths.payload, payload.to_json())?;
    Ok(())
}

/// Take the forwarded payload, if one waits (issue #1517): the running
/// instance reads the file and removes it - one payload, answered
/// once, a second read of the same file is empty. `None` means
/// nothing to navigate.
#[must_use]
pub fn take_payload(paths: &HandoffPaths) -> Option<NotificationPayload> {
    let text = std::fs::read_to_string(&paths.payload).ok()?;
    let payload = NotificationPayload::from_json(&text)?;
    let _ = std::fs::remove_file(&paths.payload);
    Some(payload)
}

/// Ask the running instance to raise its window (issue #3944): a plain
/// second launch writes this and exits, so opening the app again
/// lands on the window that is already up.
pub fn request_focus(paths: &HandoffPaths) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.dir)?;
    std::fs::write(&paths.focus, format!("{}", now_secs()))
}

/// Take a pending raise request (issue #3944): the running instance
/// removes the file as it raises, so one request raises once.
#[must_use]
pub fn take_focus(paths: &HandoffPaths) -> bool {
    std::fs::remove_file(&paths.focus).is_ok()
}

/// The startup handshake (issue #1517, #3944): a fresh process checks
/// whether an instance is up; when one is, it forwards its payload and
/// exits - `Forwarded` - or, with no payload, asks the running window
/// to come forward and exits - `FocusRequested`. When none is up (the
/// marker is missing, stale, or names a process that is gone), this
/// process claims the marker and runs - `Started`. The cold-start path
/// the issue's pitfall names: a click on a toast when the app was not
/// running must not open a second window, and must not navigate
/// nowhere either.
pub fn startup_handoff(
    paths: &HandoffPaths,
    payload: Option<&NotificationPayload>,
) -> std::io::Result<Handoff> {
    if instance_alive(paths) {
        return match payload {
            Some(payload) => {
                forward(paths, payload)?;
                Ok(Handoff::Forwarded)
            }
            // Issue #3944: a plain second launch brings the running
            // window to the front instead of exiting into nothing.
            None => {
                request_focus(paths)?;
                Ok(Handoff::FocusRequested)
            }
        };
    }
    claim_instance(paths)?;
    Ok(Handoff::Started)
}

/// Bring the window to the front and raise it (issue #1517), with the
/// attention-request fallback the pitfall names: when the OS blocks
/// the raise (a backgrounded process, a focus policy that refuses),
/// the request-attention call is the fallback and the navigation
/// still happens - a failed raise is never a handler failure. The
/// `raise` and `attention` seams are the platform calls; tests hand
/// spies, production hands the GPUI window calls. Answers whether
/// the raise itself landed.
pub fn acquire_foreground(raise: impl FnOnce() -> bool, attention: impl FnOnce() -> bool) -> bool {
    if raise() {
        true
    } else {
        attention();
        false
    }
}

/// The log line an unknown-class payload records (issue #1517): the
/// payload on the record, never dropped without a trace.
#[must_use]
pub fn unknown_payload_log(payload: &NotificationPayload) -> String {
    format!(
        "notification deep-link: unknown class {:?} for item {} - landing on the fleet list",
        payload.kind, payload.item
    )
}

/// The click's full handling, the dispatch point both the in-app and
/// the forwarded paths ride (issue #1517): resolve the payload to a
/// route, request the foreground (raising, falling back to attention
/// when blocked), and answer with the route the caller navigates to -
/// navigation happens even when the raise failed. An unknown class
/// resolves to the fleet list and records the payload; a stale target
/// (the item transitioned on) still resolves - the route is the
/// current-state item route or the fleet list, never an error.
#[must_use]
pub fn handle_click(
    payload: &NotificationPayload,
    raise: impl FnOnce() -> bool,
    attention: impl FnOnce() -> bool,
) -> ClickOutcome {
    let resolved = payload.resolve();
    let raised = acquire_foreground(raise, attention);
    ClickOutcome {
        route: resolved.route,
        class: resolved.class,
        raised,
    }
}

/// What one handled click did (issue #1517): the route to navigate
/// to, the class it named, and whether the foreground raise landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickOutcome {
    /// The route the app navigates to.
    pub route: Route,
    /// The class the payload named.
    pub class: NotificationClass,
    /// Whether the raise landed; `false` means attention was the
    /// fallback and navigation still proceeds.
    pub raised: bool,
}

/// Read the newest attention events for the toast channel (issue
/// #1517): the log `spiral serve`'s watcher appends, newest first.
/// Unreadable or missing reads empty - the channel degrades to no
/// toasts, never an error the shell has to answer.
#[must_use]
pub fn read_toasts(home: &Path, limit: usize) -> Vec<AttentionEvent> {
    spiral_store::notifications::read_events(home, limit)
}

/// The JSON value the toasts endpoint's shape mirrors, kept here so
/// the shell's watcher and its tests agree on one vocabulary.
#[must_use]
pub fn toasts_value(events: &[AttentionEvent]) -> Value {
    json!({"schema": 1, "events": events})
}

#[cfg(test)]
mod tests {
    use std::fs;

    use spiral_core::notifications::{NotificationClass, Route, ALL_CLASSES, RUN_FAILED};

    use super::*;

    /// A unique throwaway home, `std` only.
    fn temp_home(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!("spiral-gpui-notify-{name}-{}", now_secs()));
        let _ = fs::remove_dir_all(&home);
        home
    }

    fn payload(kind: &str, item: &str) -> NotificationPayload {
        NotificationPayload {
            kind: kind.to_string(),
            item: item.to_string(),
            run: Some(7),
            issue: Some(7),
            factory: "3fa9c1e2b7d0".into(),
            span_id: "a1b2c3d4e5f60718".into(),
        }
    }

    // -- pitfall: missing handler silently drops clicks ---------------

    #[test]
    fn every_emitted_class_has_a_resolver_case() {
        // The enumeration the issue demands: every class the detector
        // can emit resolves to a real view route, and an unknown kind
        // lands on the fleet list. A new class without a case fails
        // the build (the exhaustive match in `resolve`), not the test.
        for class in ALL_CLASSES {
            let payload = payload(class.kind(), "owner/repo#7");
            assert_eq!(payload.class(), *class, "{} round-trips", class.kind());
            let resolved = payload.resolve();
            assert_ne!(
                resolved.route,
                Route::Fleet,
                "{class:?} must resolve to a view, not the fallback"
            );
            match resolved.route {
                Route::Item(item) => assert_eq!(item, "owner/repo#7"),
                _ => panic!("{class:?} resolved to the wrong route shape"),
            }
        }
        let unknown = payload("brand_new_kind", "owner/repo#7");
        let outcome = handle_click(&unknown, || true, || false);
        assert_eq!(outcome.route, Route::Fleet);
        assert_eq!(outcome.class, NotificationClass::Unknown);
    }

    // -- pitfall: background focus calls blocked aborting handling ----

    #[test]
    fn a_blocked_raise_still_navigates() {
        let payload = payload(RUN_FAILED, "owner/repo#7");
        // The OS refuses the raise; the attention request is the
        // fallback; navigation must still resolve to the route.
        let outcome = handle_click(&payload, || false, || true);
        assert_eq!(outcome.route, Route::Item("owner/repo#7".into()));
        assert!(
            !outcome.raised,
            "the raise failed, attention is the fallback"
        );
        // And the reverse: a raise that lands needs no attention call.
        let mut attention_called = false;
        let outcome = handle_click(
            &payload,
            || true,
            || {
                attention_called = true;
                true
            },
        );
        assert!(outcome.raised);
        assert!(!attention_called, "a landed raise needs no fallback");
    }

    // -- pitfall: cold-start clicks ignored ---------------------------

    #[test]
    fn a_cold_start_click_forwards_to_the_running_instance() {
        let home = temp_home("forward");
        let paths = HandoffPaths::new(&home);
        let payload = payload(RUN_FAILED, "owner/repo#7");
        // The instance is up: the fresh process forwards and exits.
        assert!(
            fs::create_dir_all(&paths.dir).is_ok() && claim_instance(&paths).is_ok(),
            "the marker claims"
        );
        let handoff = startup_handoff(&paths, Some(&payload)).expect("the handshake answers");
        assert_eq!(handoff, Handoff::Forwarded, "a running instance takes it");
        let taken = take_payload(&paths).expect("the payload waits");
        assert_eq!(taken, payload, "the payload survived the handoff");
        assert!(take_payload(&paths).is_none(), "one payload, answered once");
        // No instance up: this process is the one to run.
        let _ = fs::remove_dir_all(&home);
        let handoff = startup_handoff(&paths, Some(&payload)).expect("the handshake answers");
        assert_eq!(handoff, Handoff::Started, "a dead marker launches");
        assert!(instance_alive(&paths), "the started process claims");
        let _ = fs::remove_dir_all(&home);
    }

    // -- issue #3944: a crashed instance's marker must not block ------

    /// A pid no process owns: spawn a child, reap it, reuse its number.
    #[cfg(unix)]
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("a child spawns");
        let pid = child.id();
        let _ = child.wait();
        pid
    }

    #[cfg(unix)]
    #[test]
    fn a_crashed_instances_marker_launches_at_once() {
        let home = temp_home("dead-pid");
        let paths = HandoffPaths::new(&home);
        fs::create_dir_all(&paths.dir).expect("the dir makes");
        // A fresh mtime, but the process it names is gone - `kill -9`
        // left this behind. The relaunch must start, not wait out the
        // deadline.
        let text = format!("{} {}", dead_pid(), now_secs());
        fs::write(&paths.instance, text).expect("the marker writes");
        assert!(!instance_alive(&paths), "a dead pid is not alive");
        let handoff = startup_handoff(&paths, None).expect("the handshake answers");
        assert_eq!(handoff, Handoff::Started, "a crash does not block launch");
        assert!(instance_alive(&paths), "the new process claims the marker");
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_clean_quit_releases_the_marker() {
        let home = temp_home("release");
        let paths = HandoffPaths::new(&home);
        claim_instance(&paths).expect("the marker claims");
        assert!(instance_alive(&paths));
        release_instance(&paths);
        assert!(!instance_alive(&paths), "a clean quit frees the launch");
        let handoff = startup_handoff(&paths, None).expect("the handshake answers");
        assert_eq!(handoff, Handoff::Started, "the next launch starts at once");
        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn release_leaves_another_instances_marker_alone() {
        let home = temp_home("release-other");
        let paths = HandoffPaths::new(&home);
        fs::create_dir_all(&paths.dir).expect("the dir makes");
        // A marker naming another process: a quitting process must not
        // erase the newer instance's claim.
        let text = format!("{} {}", dead_pid(), now_secs());
        fs::write(&paths.instance, text).expect("the marker writes");
        release_instance(&paths);
        assert!(paths.instance.exists(), "another instance's marker stays");
        let _ = fs::remove_dir_all(&home);
    }

    // -- issue #3944: a plain second launch raises the running window --

    #[test]
    fn a_plain_second_launch_asks_the_running_window_to_raise() {
        let home = temp_home("focus");
        let paths = HandoffPaths::new(&home);
        claim_instance(&paths).expect("the marker claims");
        let handoff = startup_handoff(&paths, None).expect("the handshake answers");
        assert_eq!(
            handoff,
            Handoff::FocusRequested,
            "no payload: raise the window, do not start"
        );
        assert!(take_focus(&paths), "the raise request waits");
        assert!(!take_focus(&paths), "one request, raised once");
        // The live instance keeps its marker: the second launch never
        // claims it.
        assert!(instance_alive(&paths));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_payload_launch_forwards_instead_of_asking_to_raise() {
        let home = temp_home("forward-not-focus");
        let paths = HandoffPaths::new(&home);
        claim_instance(&paths).expect("the marker claims");
        let payload = payload(RUN_FAILED, "owner/repo#7");
        let handoff = startup_handoff(&paths, Some(&payload)).expect("the handshake answers");
        assert_eq!(handoff, Handoff::Forwarded);
        assert!(!take_focus(&paths), "a payload launch does not raise");
        let _ = fs::remove_dir_all(&home);
    }

    // -- pitfall: stale payloads crash or dead-end --------------------

    #[test]
    fn a_stale_payload_lands_on_the_current_state_or_the_fleet_list() {
        // The target item transitioned on after the notification: the
        // resolver tolerates the missing/superseded target - the
        // payload still carries the item reference, and the route
        // resolves to the item's current state, never an error.
        let moved_on = payload(RUN_FAILED, "owner/repo#7");
        let outcome = handle_click(&moved_on, || true, || false);
        assert_eq!(outcome.route, Route::Item("owner/repo#7".into()));
        // A payload whose target has no reference at all lands on the
        // fleet list, the landing of last resort.
        let blank = payload(RUN_FAILED, "");
        let outcome = handle_click(&blank, || true, || false);
        assert_eq!(outcome.route, Route::Fleet);
    }

    #[test]
    fn the_payload_serialises_and_reads_back() {
        let payload = payload("item_merged", "owner/repo#9");
        let text = payload.to_json();
        let back = NotificationPayload::from_json(&text).expect("it reads back");
        assert_eq!(back, payload);
        assert!(NotificationPayload::from_json("not json").is_none());
    }

    #[test]
    fn the_payload_carries_the_event_context() {
        use spiral_core::notifications::SCHEMA_VERSION;
        let event = AttentionEvent {
            v: SCHEMA_VERSION,
            kind: "run_failed".into(),
            item: "owner/repo#7".into(),
            run: Some(11),
            ts: "2026-12-18T09:30:00Z".into(),
            span_id: "a1b2c3d4e5f60718".into(),
            detail: "the run failed".into(),
            factory: "3fa9c1e2b7d0".into(),
            source: "daemon".into(),
            origin: None,
            tool_output: None,
        };
        let payload = NotificationPayload::from_event(&event);
        assert_eq!(payload.kind, "run_failed");
        assert_eq!(payload.item, "owner/repo#7");
        assert_eq!(payload.run, Some(11));
        assert_eq!(payload.issue, Some(7));
        assert_eq!(payload.factory, "3fa9c1e2b7d0");
        assert_eq!(payload.class(), NotificationClass::RunFailed);
    }
}
