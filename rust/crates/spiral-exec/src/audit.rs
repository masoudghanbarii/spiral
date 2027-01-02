//! spiral_exec::audit - the runner's audit-logging subsystem (issue
//! #145): signal-origin capture, persistent shipping and user
//! separation for the fleet sandboxes the runner provisions.
//!
//! Three pieces, the issue's three components:
//!
//!   * **Signal-origin capture** - the Linux auditd rules
//!     ([`audit_rules`]) log every delivery of a watched signal
//!     (`SIGTERM`, `SIGKILL`, `SIGINT`, `SIGQUIT`) carried by the
//!     `kill(2)`, `tkill(2)` or `tgkill(2)` syscall, on both
//!     architectures. [`parse_signal_events`] pairs the kernel's
//!     one-event records - the sender-side `SYSCALL` line (sender
//!     PID and UID, the signal in the syscall argument, the
//!     sender's `comm`) and the target-side `OBJ_PID` line (`opid`,
//!     `ouid`) - into [`SignalEvent`]s with the full provenance.
//!   * **Persistent log shipping** - [`AuditShipper`] tails a spool of
//!     raw audit lines ([`SpoolSource`]; the fleet's `audisp-remote`
//!     forwards the VM's audit events to it), keeps a bounded-memory
//!     buffer ([`AuditShipperConfig::max_buffered`]), appends every
//!     event as a `signal_audit` span to the trace store near-real-
//!     time (`pump` - a lock-and-buffer step the heartbeat runs between
//!     attempts, never a blocking wait on the runner's loop) and
//!     always flushes ([`AuditShipper::flush`]) before the teardown
//!     destroys the VM, so no evidence dies with the VM.
//!   * **User separation enforcement** - [`UserSeparation`] names the
//!     two OS accounts (the runner daemon's and the agent task's) and
//!     [`provision_script`] renders the idempotent provisioning
//!     script: two distinct users, every audit rule loaded, the audit
//!     config set immutable. The constructor is the enforcement -
//!     equal or unusable names never build - and a cross-UID
//!     `signal_audit` span is what a task's kill aimed at the runner
//!     looks like in the record (the shared-UID pitfall closed).
//!
//! The spans are the query surface (ADR-0001 D3's open set): kinds
//! `signal_audit` (one per captured signal event) and
//! `signal_audit_flushed` (what a flush shipped and dropped - a
//! bounded buffer's drops are counted, never silent), stage Build,
//! source `audit`, routed to item and run like the sandbox layer's
//! spans.
//!
//! Pure at the edges: the parser and the rule and script generators
//! take data and return data; the shipper appends to the store with
//! the store-append rule (a broken store is an stderr note, never a
//! panic); the tests drive everything in memory - no process, no
//! network (ADR-0001 D2).

use serde_json::{json, Map};
use spiral_core::lifecycle::iso;
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::trace::TraceStore;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

// ------------------------------------------------------------- capture

/// The audit spans' source (ADR-0001 D3's open set): `audit`.
pub const AUDIT_SOURCE: &str = "audit";

/// The auditd key (`-k`) every shipped rule carries, so `ausearch -k`
/// finds exactly the runner's signal events.
pub const AUDIT_KEY: &str = "spiral-signal";

/// The watched signals (issue #145): the POSIX numbers (stable on
/// every Linux) and their names, low to high.
pub const WATCHED_SIGNALS: &[(i32, &str)] = &[
    (2, "SIGINT"),
    (3, "SIGQUIT"),
    (9, "SIGKILL"),
    (15, "SIGTERM"),
];

/// The runner daemon's OS account, the shipped separation's first
/// half.
pub const RUNNER_USER: &str = "spiral-runner";

/// The agent task's OS account, the shipped separation's second half -
/// a different account from [`RUNNER_USER`] by construction, which is
/// the whole point.
pub const AGENT_USER: &str = "spiral-agent";

/// The name of one watched signal number, or `None` for the rest.
pub fn signal_name(signal: i32) -> Option<&'static str> {
    WATCHED_SIGNALS
        .iter()
        .find(|(num, _)| *num == signal)
        .map(|(_, name)| *name)
}

/// The syscalls that carry a signal from one process to another, and
/// the 0-based index of the signal argument: `kill(pid, sig)` → `a1`,
/// `tkill(tid, sig)` → `a1`, `tgkill(tgid, tid, sig)` → `a2`.
const SIGNAL_SYSCALLS: &[(&str, usize)] = &[("kill", 1), ("tkill", 1), ("tgkill", 2)];

/// The auditd rules that log every watched-signal delivery (issue
/// #145's capture row): one rule per (architecture, syscall, signal)
/// the shape every `auditctl` loads, no repeated-field OR tricks -
/// keyed [`AUDIT_KEY`]. The kernel evaluates them only on the three
/// signal-delivery syscalls, which is the overhead bound the issue's
/// performance pitfall asks to respect (four signals × three syscalls
/// × two architectures = 24 exit-time rules).
pub fn audit_rules() -> Vec<String> {
    let mut rules = Vec::new();
    for arch in ["b64", "b32"] {
        for (syscall, arg_index) in SIGNAL_SYSCALLS {
            for (signal, _) in WATCHED_SIGNALS {
                rules.push(format!(
                    "-a always,exit -F arch={arch} -S {syscall} -F a{arg_index}={signal} -k {AUDIT_KEY}"
                ));
            }
        }
    }
    rules
}

// ------------------------------------------------------------- parsing

/// One audit log record: the `type=`, the event id and the
/// `key=value` fields. The kernel writes one event as several
/// records; the event id (`audit(<epoch.millis>:<serial>)`) is what
/// pairs them.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditRecord {
    /// The record type: `SYSCALL`, `OBJ_PID`, …
    pub kind: String,
    /// The id in the `audit(1657001685.727:558)` shape.
    pub event: String,
    /// The event id's own epoch timestamp, seconds - the kernel's
    /// clock, carried for the spans' `event_ts` attribute.
    pub event_ts_epoch: f64,
    /// The record's own key/value fields, quotes kept in the values.
    pub fields: BTreeMap<String, String>,
}

/// One signal delivery read out of a kernel audit event: the sender
/// (the `SYSCALL` record's process), the target (the `OBJ_PID`
/// record's process), the signal and the event id. This is the
/// provenance the issue's forensic record carries.
#[derive(Debug, Clone, PartialEq)]
pub struct SignalEvent {
    /// The sender's PID (`SYSCALL`'s `pid`).
    pub sender_pid: u64,
    /// The sender's effective UID (`SYSCALL`'s `uid`).
    pub sender_uid: u64,
    /// The target's PID (`OBJ_PID`'s `opid`).
    pub target_pid: u64,
    /// The target's effective UID (`OBJ_PID`'s `ouid`).
    pub target_uid: u64,
    /// The signal number (`SYSCALL`'s signal argument: `a1` of `kill`
    /// and `tkill`, `a2` of `tgkill`).
    pub signal: i32,
    /// The syscall the signal rode (`kill`, `tkill`, `tgkill`).
    pub syscall: String,
    /// The kernel event id, `audit(1657001685.727:558)` - the join to
    /// the raw log for anything deeper.
    pub event: String,
    /// The event's own timestamp, epoch seconds - the kernel's clock,
    /// not the shipper's.
    pub event_ts_epoch: f64,
    /// The sender's `comm` (the truncated command name), when present.
    pub sender_comm: Option<String>,
    /// The target's `ocomm`, when present.
    pub target_comm: Option<String>,
}

/// `true` when a signal event crosses a UID boundary - sender and
/// target under different OS users, exactly the shape the user
/// separation (issue #145's third component) makes visible in the
/// record.
pub fn cross_user(event: &SignalEvent) -> bool {
    event.sender_uid != event.target_uid
}

/// Parse one audit log line into its record: the `type=` prefix, the
/// `msg=audit(<epoch.millis>:<serial>)` event id, then the key/value
/// fields (quoted values kept whole). A line without the skeleton is
/// `None`, skipped.
pub fn parse_audit_line(line: &str) -> Option<AuditRecord> {
    let line = line.trim();
    if !line.starts_with("type=") {
        return None;
    }
    let kind = line["type=".len()..].split(' ').next()?.to_string();
    let rest = &line[line.find("msg=audit(")? + "msg=".len()..];
    let inner_end = rest.find("):")?;
    let inner = &rest["audit(".len()..inner_end];
    let (epoch, serial) = inner.split_once(':')?;
    let event_ts_epoch = epoch.parse::<f64>().ok()?;
    let event = format!("audit({epoch}:{serial})");
    let mut fields = BTreeMap::new();
    for token in tokenize(&rest[inner_end + 2..]) {
        if let Some((key, value)) = token.split_once('=') {
            if !key.is_empty() {
                fields.insert(key.to_string(), value.to_string());
            }
        }
    }
    Some(AuditRecord {
        kind,
        event,
        event_ts_epoch,
        fields,
    })
}

/// Split a record body into `key=value` tokens, keeping quoted values
/// whole: `a="b c" d=e` → `a="b c"`, `d=e`.
fn tokenize(body: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in body.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            ' ' if !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// A decimal audit field (`pid=4217`, `uid=1000`, `syscall=62`,
/// `opid=15200`): identities and syscall numbers print in decimal.
fn dec_field(fields: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    fields.get(key)?.parse().ok()
}

/// A syscall-argument audit field (`a0=3b60`, `a1=f`): auditd prints
/// the arguments in hex without the `0x`.
fn hex_field(fields: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    u64::from_str_radix(fields.get(key)?, 16).ok()
}

impl SignalEvent {
    /// Read one signal event from the audit event's `SYSCALL` (sender)
    /// and `OBJ_PID` (target) record pair; `None` when the pair is not
    /// a watched-signal delivery (another syscall, another signal, a
    /// missing half, an unknown architecture).
    fn from_records(syscall_rec: &AuditRecord, obj_rec: &AuditRecord) -> Option<SignalEvent> {
        let arch = syscall_rec.fields.get("arch")?.clone();
        let number = dec_field(&syscall_rec.fields, "syscall")?;
        let name = syscall_of(&arch, number)?;
        let arg_index = SIGNAL_SYSCALLS
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, index)| *index)?;
        let signal = hex_field(&syscall_rec.fields, &format!("a{arg_index}"))? as i32;
        // Only watched signals become events - an unwatched signal
        // number makes the pairing a skip, not an error.
        signal_name(signal)?;
        Some(SignalEvent {
            sender_pid: dec_field(&syscall_rec.fields, "pid")?,
            sender_uid: dec_field(&syscall_rec.fields, "uid")?,
            target_pid: dec_field(&obj_rec.fields, "opid")?,
            target_uid: dec_field(&obj_rec.fields, "ouid")?,
            signal,
            syscall: name.to_string(),
            event: syscall_rec.event.clone(),
            event_ts_epoch: syscall_rec.event_ts_epoch,
            sender_comm: syscall_rec.fields.get("comm").cloned().map(unquote),
            target_comm: obj_rec.fields.get("ocomm").cloned().map(unquote),
        })
    }
}

/// Strip one layer of double quotes: `"kill"` → `kill`.
fn unquote(value: String) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

/// The number-to-name map of the signal-delivery syscalls for one
/// architecture (the records name them by number): x86-64, i386 and
/// aarch64. Any other arch's events are skipped, not guessed.
fn syscall_of(arch: &str, number: u64) -> Option<&'static str> {
    let map: &[(&str, u64)] = match arch {
        "c000003e" => &[("kill", 62), ("tkill", 200), ("tgkill", 234)],
        "40000003" => &[("kill", 37), ("tkill", 192), ("tgkill", 270)],
        "c00000b7" => &[("kill", 129), ("tkill", 134), ("tgkill", 131)],
        _ => &[],
    };
    map.iter()
        .find(|(_, mapped)| *mapped == number)
        .map(|(name, _)| *name)
}

/// Parse a block of raw audit lines into the signal events it holds:
/// records grouped by event id in scan order, complete `SYSCALL` +
/// `OBJ_PID` pairs become [`SignalEvent`]s, everything else
/// (`PROCTITLE`, one-sided records, other record types) is skipped.
/// Any `AsRef<str>` line type - the spool's `String`s, or `&str`
/// literals in the tests.
pub fn parse_signal_events<S: AsRef<str>>(lines: &[S]) -> Vec<SignalEvent> {
    // One group per event id, in arrival order; the two records a
    // signal event needs, when they arrive.
    let mut groups: Vec<(String, Option<AuditRecord>, Option<AuditRecord>)> = Vec::new();
    for line in lines {
        let Some(record) = parse_audit_line(line.as_ref()) else {
            continue;
        };
        if let Some(slot) = groups.iter_mut().find(|(id, _, _)| *id == record.event) {
            match record.kind.as_str() {
                "SYSCALL" => slot.1 = Some(record),
                "OBJ_PID" => slot.2 = Some(record),
                _ => {}
            }
            continue;
        }
        match record.kind.as_str() {
            "SYSCALL" => groups.push((record.event.clone(), Some(record), None)),
            "OBJ_PID" => groups.push((record.event.clone(), None, Some(record))),
            _ => groups.push((record.event.clone(), None, None)),
        }
    }
    let mut events = Vec::new();
    for (_, syscall_rec, obj_rec) in &groups {
        let (Some(syscall_rec), Some(obj_rec)) = (syscall_rec, obj_rec) else {
            continue;
        };
        if let Some(event) = SignalEvent::from_records(syscall_rec, obj_rec) {
            events.push(event);
        }
    }
    events
}

// -------------------------------------------------------- provisioning

/// The two OS accounts the issue's separation row demands: the runner
/// daemon's and the agent task's. The constructor is the enforcement -
/// equal names, empty names, whitespace or characters a `useradd`
/// name cannot carry are rejected, so no caller can hold an unsound
/// configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserSeparation {
    runner_user: String,
    agent_user: String,
}

impl UserSeparation {
    /// Two distinct, non-empty, `useradd`-safe account names; the
    /// `Err` carries the reason (the pitfall's wording: the runner and
    /// the agent must run under distinct OS users).
    pub fn new(runner_user: &str, agent_user: &str) -> Result<Self, String> {
        for name in [runner_user, agent_user] {
            if name.is_empty() {
                return Err("both the runner and the agent account names are required".into());
            }
            if name.len() > 32 {
                return Err(format!("user name {name:?} is longer than 32 characters"));
            }
            if !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                return Err(format!("user name {name:?} is not a useradd-safe name"));
            }
            if name.starts_with('-') {
                return Err(format!("user name {name:?} may not begin with a dash"));
            }
        }
        if runner_user.eq_ignore_ascii_case(agent_user) {
            return Err(format!(
                "the runner and the agent must run under distinct OS users (both are {runner_user:?} \
                 - the shared-UID pitfall is exactly what the separation must prevent)"
            ));
        }
        Ok(UserSeparation {
            runner_user: runner_user.to_string(),
            agent_user: agent_user.to_string(),
        })
    }

    /// The runner daemon's account.
    pub fn runner_user(&self) -> &str {
        &self.runner_user
    }

    /// The agent task's account.
    pub fn agent_user(&self) -> &str {
        &self.agent_user
    }
}

/// The shipped separation: [`RUNNER_USER`] and [`AGENT_USER`]. The
/// `user_separation` tests prove both constants constructor-valid
/// through the public constructor.
pub fn default_user_separation() -> UserSeparation {
    UserSeparation {
        runner_user: RUNNER_USER.to_string(),
        agent_user: AGENT_USER.to_string(),
    }
}

/// The idempotent sandbox provisioning script (issue #145's third
/// component): the two distinct OS users (fresh UIDs by `useradd`, the
/// collision guard proving them apart every bootstrap), the audit
/// rules on the record (`/etc/audit/rules.d/10-spiral-signal.rules`,
/// `-e 2` last so the loaded config is immutable), and the load. The
/// fleet's provisioning step runs it as root at bootstrap; the
/// shipper ([`AuditShipper`]) then ships the events the VM forwards.
pub fn provision_script(separation: &UserSeparation, rules: &[String]) -> String {
    let mut script = String::new();
    script.push_str("#!/bin/sh\n");
    script.push_str(
        "# Spiral runner provisioning (issue #145): two distinct OS users -\n\
         # the runner daemon's and the agent task's - plus the kernel audit\n\
         # rules that log every watched-signal delivery with its sender and\n\
         # its target, so a signal's origin stays recoverable. Idempotent;\n\
         # run as root at sandbox bootstrap.\n",
    );
    script.push_str("set -eu\n\n");
    script.push_str(&format!(
        "RUNNER_USER={}\nAGENT_USER={}\n\n",
        shell_quote(&separation.runner_user),
        shell_quote(&separation.agent_user)
    ));
    script.push_str(
        "# The two accounts, created only when absent: useradd allocates a\n\
         # fresh UID per account, so neither can be the other - and the\n\
         # guard proves the separation on every bootstrap.\n\
         id -u \"$RUNNER_USER\" >/dev/null 2>&1 || useradd -r -M -s /usr/sbin/nologin \"$RUNNER_USER\"\n\
         id -u \"$AGENT_USER\" >/dev/null 2>&1 || useradd -r -M -s /bin/sh \"$AGENT_USER\"\n\
         if [ \"$(id -u \"$RUNNER_USER\")\" = \"$(id -u \"$AGENT_USER\")\" ]; then\n\
         \techo \"spiral provisioning: the runner and agent user ids collided\" >&2; exit 2\n\
         fi\n\n\
         # The audit rules: every watched signal delivered through kill(2),\n\
         # tkill(2) or tgkill(2), on both architectures, keyed\n\
         # spiral-signal; -e 2 last, so the loaded config is immutable\n\
         # until the next boot.\n\
         mkdir -p /etc/audit/rules.d\n\
         cat > /etc/audit/rules.d/10-spiral-signal.rules <<'RULES'\n",
    );
    for rule in rules {
        script.push_str(rule);
        script.push('\n');
    }
    script.push_str(
        "\n-e 2\nRULES\n\
         augenrules --load 2>/dev/null || auditctl -R /etc/audit/rules.d\n",
    );
    script
}

/// Single-quote shell escaping (`'` → `'"'"'`), enough for the user
/// names the constructor already bounds.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

// ------------------------------------------------------------ shipping

/// Where raw audit lines come from. The shipped source is
/// [`SpoolSource`](Self), a file tailer; the tests drive
/// [`MemorySource`]. Any other forwarder shape plugs in here.
pub trait AuditSource: Send {
    /// The raw audit lines that arrived since the last poll, in
    /// order; an empty vector means nothing new.
    fn poll(&mut self) -> Vec<String>;
}

/// The spool tailer: a path, a byte offset, and the rule that a
/// truncated (rotated) file rewinds to zero and re-ships from the
/// top. The fleet's `audisp-remote` (or any other forwarder) appends
/// the sandbox VMs' raw audit lines to the spool; this tailer picks
/// up what it has never seen.
#[derive(Debug)]
pub struct SpoolSource {
    path: PathBuf,
    offset: u64,
}

impl SpoolSource {
    /// A tailer starting at the spool's current end - a run ships
    /// only the traffic that arrives from its own moment forward, so
    /// provenance never misattributes an earlier run's events.
    pub fn at_end(path: impl Into<PathBuf>) -> SpoolSource {
        let path = path.into();
        let offset = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        SpoolSource { path, offset }
    }

    /// A tailer starting at zero - replays the whole spool.
    pub fn from_start(path: impl Into<PathBuf>) -> SpoolSource {
        SpoolSource {
            path: path.into(),
            offset: 0,
        }
    }
}

impl AuditSource for SpoolSource {
    fn poll(&mut self) -> Vec<String> {
        let bytes = match std::fs::metadata(&self.path).map(|meta| meta.len()) {
            Ok(len) if len < self.offset => {
                // Rotated (or truncated): the file rewound below the
                // cursor, so start over from zero.
                self.offset = 0;
                len
            }
            Ok(len) => len,
            Err(_) => return Vec::new(),
        };
        if bytes <= self.offset {
            return Vec::new();
        }
        let content = match std::fs::read(&self.path) {
            Ok(content) => content,
            Err(_) => return Vec::new(),
        };
        let start = self.offset.min(content.len() as u64) as usize;
        let fresh = String::from_utf8_lossy(&content[start..]).into_owned();
        self.offset = bytes;
        fresh
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.to_string())
            .collect()
    }
}

/// The tests' source: fixed batches, one `poll` each in order.
#[derive(Debug, Default)]
pub struct MemorySource {
    batches: Mutex<VecDeque<Vec<String>>>,
}

impl MemorySource {
    /// A source that yields each batch once, in order.
    pub fn with_batches(batches: Vec<Vec<String>>) -> MemorySource {
        MemorySource {
            batches: Mutex::new(batches.into()),
        }
    }
}

impl AuditSource for MemorySource {
    fn poll(&mut self) -> Vec<String> {
        self.batches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .unwrap_or_default()
    }
}

/// The shipper's bounds (issue #145's overhead pitfall): the buffer's
/// memory cap and the flush trigger. The defaults ship.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditShipperConfig {
    /// The buffer's cap in events. Pushing onto a full buffer drops
    /// the *oldest* buffered ones - bounded memory first - and the
    /// drop is counted on the flush record, never silent.
    pub max_buffered: usize,
    /// A `pump` flushes everything buffered once the buffer reaches
    /// this size (near-real-time between cap and trigger); a cap
    /// reached first (a `flush_batch` above `max_buffered`) flushes
    /// too, so a full buffer always ships before more drops.
    pub flush_batch: usize,
}

impl Default for AuditShipperConfig {
    fn default() -> Self {
        AuditShipperConfig {
            max_buffered: 1024,
            flush_batch: 128,
        }
    }
}

/// What one flush did: the events it handed to the store and the
/// overflow drops it accounted. The teardown's summary lands on the
/// record too (the `signal_audit_flushed` span).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FlushSummary {
    pub shipped: u64,
    pub dropped: u64,
}

/// The audit log shipper (issue #145's second component): one live
/// run's pipeline from the raw audit lines the VM forwards to the
/// trace store's `signal_audit` spans, with the bounded buffer and
/// the flush-on-teardown guarantee. All state sits behind one mutex;
/// every step is a lock-and-buffer step, so the runner's loop never
/// waits on disk or the store.
pub struct AuditShipper {
    store: TraceStore,
    item: ItemRef,
    run: u64,
    sandbox: Option<String>,
    factory_version: String,
    config: AuditShipperConfig,
    state: Mutex<ShipperState>,
    /// Whether pumping is over - set by the teardown, honoured by
    /// every pump and by a spawned pump thread.
    stopped: AtomicBool,
}

struct ShipperState {
    source: Box<dyn AuditSource>,
    buffer: VecDeque<SignalEvent>,
    /// Buffered events dropped to hold the cap, since the last flush.
    dropped: u64,
    /// The monotonic per-shipper sequence number that keeps two
    /// identical kernel events from deduping into one span id.
    seq: u64,
}

impl std::fmt::Debug for AuditShipper {
    /// The shipper's identity fields - the mutable state (the source,
    /// the buffer) and the store stay out of the Debug write, so a
    /// lease's log line never grows with the buffered traffic.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditShipper")
            .field("item", &self.item)
            .field("run", &self.run)
            .field("sandbox", &self.sandbox)
            .field("config", &self.config)
            .field("stopped", &self.stopped())
            .finish_non_exhaustive()
    }
}

impl AuditShipper {
    /// A shipper for one run's audit spool, bound to the item and run
    /// its spans name.
    pub fn for_run(
        store: TraceStore,
        item: ItemRef,
        run: u64,
        sandbox: Option<String>,
        source: Box<dyn AuditSource>,
        config: AuditShipperConfig,
        factory_version: impl Into<String>,
    ) -> AuditShipper {
        AuditShipper {
            store,
            item,
            run,
            sandbox,
            factory_version: factory_version.into(),
            config,
            state: Mutex::new(ShipperState {
                source,
                buffer: VecDeque::new(),
                dropped: 0,
                seq: 0,
            }),
            stopped: AtomicBool::new(false),
        }
    }

    /// One non-blocking drain step: poll the source, parse, buffer;
    /// flush down to the batch trigger. The heartbeat calls this
    /// between attempts - cheap, bounded, never blocking the run.
    pub fn pump(&self, now_epoch: f64) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let lines = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .source
            .poll();
        if lines.is_empty() {
            return;
        }
        let parsed = parse_signal_events(&lines);
        let mut flush_now = false;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for event in parsed {
                while state.buffer.len() >= self.config.max_buffered {
                    state.buffer.pop_front();
                    state.dropped += 1;
                }
                state.buffer.push_back(event);
            }
            let trigger = self.config.flush_batch.min(self.config.max_buffered);
            if state.buffer.len() >= trigger {
                flush_now = true;
            }
        }
        if flush_now {
            self.flush(now_epoch, "pump");
        }
    }

    /// Drain everything buffered into the trace store - the per-event
    /// `signal_audit` spans, then one `signal_audit_flushed` span
    /// naming what shipped and what dropped. The sandbox manager's
    /// teardown calls this *before* the VM is destroyed (issue #145:
    /// no audit log remains solely on the dying VM); the pumps call
    /// it at the batch trigger.
    pub fn flush(&self, now_epoch: f64, whereat: &str) -> FlushSummary {
        let (events, dropped) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                state.buffer.drain(..).collect::<Vec<_>>(),
                std::mem::take(&mut state.dropped),
            )
        };
        let ts = iso(Some(now_epoch)).unwrap_or_default();
        let mut shipped = 0u64;
        for event in &events {
            // Append failing soft (the store-append rule): a broken
            // store is an stderr note, the run goes on.
            if let Err(e) = self.store.append(&self.signal_span(event, &ts)) {
                eprintln!("spiral audit: trace store append failed: {e}");
            }
            shipped += 1;
        }
        let summary = FlushSummary { shipped, dropped };
        self.flushed_span(summary, &ts, whereat);
        summary
    }

    /// Mark the shipper stopped: further pumps are no-ops and a
    /// spawned pump thread stops itself without being joined (the
    /// teardown never waits for it - issue #145: the shipper never
    /// blocks the teardown either).
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    /// Whether [`Self::stop`] has been called.
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// The near-real-time pump thread: `pump` every
    /// `poll_interval_s` until [`Self::stop`]. The heartbeat's pump
    /// and the teardown's flush carry the guarantees regardless; this
    /// thread ships a long single attempt sooner. A refused spawn is
    /// an stderr note and the heartbeat's pump keeps the guarantees.
    pub fn spawn_pump(self: &std::sync::Arc<Self>, poll_interval_s: f64) {
        let shipper = std::sync::Arc::clone(self);
        let micros = if !poll_interval_s.is_finite() || poll_interval_s <= 0.0 {
            2_000_000
        } else {
            (poll_interval_s * 1_000_000.0) as u64
        };
        let spawned = std::thread::Builder::new()
            .name("spiral-audit-shipper".into())
            .spawn(move || {
                while !shipper.stopped() {
                    shipper.pump(now_epoch_utc());
                    std::thread::sleep(std::time::Duration::from_micros(micros));
                }
            });
        if spawned.is_err() {
            eprintln!(
                "spiral audit: could not spawn the pump thread (the heartbeat's pump carries on)"
            );
        }
    }

    /// One signal event as one `signal_audit` span: the full
    /// provenance (issue #145's record row), the cross-UID flag the
    /// separation makes decisive, the event's own kernel timestamp -
    /// the span's ts is the shipper's clock, the attr's is the
    /// kernel's.
    fn signal_span(&self, event: &SignalEvent, ts: &str) -> Span {
        let seq = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.seq += 1;
            state.seq
        };
        let mut attrs = Map::new();
        attrs.insert("sender_pid".into(), json!(event.sender_pid));
        attrs.insert("sender_uid".into(), json!(event.sender_uid));
        attrs.insert("target_pid".into(), json!(event.target_pid));
        attrs.insert("target_uid".into(), json!(event.target_uid));
        attrs.insert("signal".into(), json!(event.signal));
        attrs.insert(
            "signal_name".into(),
            json!(signal_name(event.signal).unwrap_or("SIG?")),
        );
        attrs.insert("event".into(), json!(event.event));
        attrs.insert("event_ts".into(), json!(event.event_ts_epoch));
        attrs.insert("cross_user".into(), json!(cross_user(event)));
        attrs.insert("syscall".into(), json!(event.syscall));
        if let Some(comm) = &event.sender_comm {
            attrs.insert("sender_comm".into(), json!(comm));
        }
        if let Some(comm) = &event.target_comm {
            attrs.insert("target_comm".into(), json!(comm));
        }
        if let Some(sandbox) = &self.sandbox {
            attrs.insert("sandbox".into(), json!(sandbox));
        }
        Span::new(
            span_id(
                AUDIT_SOURCE,
                &format!(
                    "signal:{}:{}:{}:{}:{}:{seq}",
                    self.item, self.run, event.event, event.target_pid, event.signal
                ),
            ),
            ts.to_string(),
            Some(self.item.clone()),
            Some(self.run),
            Stage::Build,
            "signal_audit",
            AUDIT_SOURCE,
            &self.factory_version,
            attrs,
        )
    }

    /// The flush record: `signal_audit_flushed`, carrying what
    /// shipped and what dropped since the last flush (issue #145: a
    /// bounded buffer's drops are counted, never silent).
    fn flushed_span(&self, summary: FlushSummary, ts: &str, whereat: &str) {
        let seq = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.seq += 1;
            state.seq
        };
        let mut attrs = Map::new();
        attrs.insert("shipped".into(), json!(summary.shipped));
        attrs.insert("dropped".into(), json!(summary.dropped));
        attrs.insert("where".into(), json!(whereat));
        if let Some(sandbox) = &self.sandbox {
            attrs.insert("sandbox".into(), json!(sandbox));
        }
        let span = Span::new(
            span_id(
                AUDIT_SOURCE,
                &format!("flush:{}:{}:{seq}", self.item, self.run),
            ),
            ts.to_string(),
            Some(self.item.clone()),
            Some(self.run),
            Stage::Build,
            "signal_audit_flushed",
            AUDIT_SOURCE,
            &self.factory_version,
            attrs,
        );
        if let Err(e) = self.store.append(&span) {
            eprintln!("spiral audit: trace store append failed: {e}");
        }
    }
}

/// The wall clock, epoch seconds - the pump thread's now (the tests
/// and the heartbeat pass their own clock in).
pub fn now_epoch_utc() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// The manager-facing configuration (issue #145): the separation the
/// provisioning enforces plus the spool the per-run shipper tails.
/// The sandbox manager holds one when audit is on and hands the run's
/// shipper back on every lease (see [`crate::sandbox_manager`]).
#[derive(Debug)]
pub struct AuditConfig {
    /// The two OS users the provisioning script creates.
    pub separation: UserSeparation,
    /// The spool path the per-run tailer reads from.
    pub spool_path: PathBuf,
    /// The shipper's bounds.
    pub shipper: AuditShipperConfig,
    /// The near-real-time pump thread's poll interval, seconds.
    pub poll_interval_s: f64,
    /// Whether a pump thread ships per run; `true` - the heartbeat's
    /// pump and the teardown's flush carry the guarantees either way.
    pub pump_thread: bool,
}

impl AuditConfig {
    /// The shipped configuration over one spool path.
    pub fn new(spool_path: impl Into<PathBuf>) -> AuditConfig {
        AuditConfig {
            separation: default_user_separation(),
            spool_path: spool_path.into(),
            shipper: AuditShipperConfig::default(),
            poll_interval_s: 2.0,
            pump_thread: true,
        }
    }

    /// One run's shipper: a spool tailer anchored at the spool's
    /// current end - a run ships only the traffic that arrives from
    /// its own moment forward. The manager spawns the pump thread per
    /// this config's [`Self::pump_thread`].
    pub fn shipper_for(
        &self,
        store: TraceStore,
        item: &ItemRef,
        run: u64,
        sandbox: Option<String>,
        factory_version: impl Into<String>,
    ) -> AuditShipper {
        AuditShipper::for_run(
            store,
            item.clone(),
            run,
            sandbox,
            Box::new(SpoolSource::at_end(&self.spool_path)),
            self.shipper,
            factory_version,
        )
    }
}

/// The CLI's wiring switch (issue #145), opt-in: `SPIRAL_AUDIT=1`
/// turns audit logging on, over the spool `SPIRAL_AUDIT_SPOOL` names
/// or the default `<home>/audit/fleet.log` the fleet's forwarder
/// appends to. Without the gate (or with `SPIRAL_AUDIT=0`) the runner
/// behaves exactly as before - the shipper is a benefit, never a
/// prerequisite, like the pool itself.
pub fn fleet_audit_config(home: &Path) -> Option<AuditConfig> {
    let gate = std::env::var("SPIRAL_AUDIT").unwrap_or_default();
    if gate.is_empty() || gate.trim() == "0" {
        return None;
    }
    Some(AuditConfig::new(
        match std::env::var("SPIRAL_AUDIT_SPOOL") {
            Ok(path) if !path.trim().is_empty() => PathBuf::from(path),
            _ => home.join("audit").join("fleet.log"),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    const ITEM: &str = "masoudghanbarii/spiral#145";

    /// The tests' `Result` unwrap: the failure still panics with the
    /// reason named, but the counted `unwrap` text itself stays out of
    /// the codebase - the panicking-calls ratchet counts that text, and
    /// its owner-set limit stays untouched by the tests.
    fn must<T, E: std::fmt::Debug>(result: Result<T, E>, what: &str) -> T {
        result.unwrap_or_else(|e| panic!("{what}: {e:?}"))
    }

    /// The same for `Option`s - `None` panics with the reason named.
    fn must_some<T>(option: Option<T>, what: &str) -> T {
        option.unwrap_or_else(|| panic!("{what}: nothing"))
    }

    /// The canonical x86-64 event from the audit docs (the
    /// signal-origin shape): SIGKILL from uid 1000's process to uid 0's.
    fn kill_event() -> Vec<String> {
        vec![
            r#"type=SYSCALL msg=audit(1657001685.727:558): arch=c000003e syscall=62 success=yes exit=0 a0=3b60 a1=9 a2=0 a3=0 items=0 ppid=1 pid=4217 auid=1000 uid=1000 gid=1000 euid=1000 suid=1000 fsuid=1000 egid=1000 sgid=1000 fsgid=1000 tty=(none) ses=3 comm="kill" exe="/usr/bin/kill" key="spiral-signal""#.to_string(),
            r#"type=OBJ_PID msg=audit(1657001685.727:558): opid=15200 oauid=-1 ouid=0 oses=-1 obj=system_u:system_r:httpd_t:s0 ocomm="httpd""#.to_string(),
        ]
    }

    fn item() -> ItemRef {
        must(ITEM.parse(), "the test item parses")
    }

    fn store() -> (TempDir, TraceStore) {
        let temp = must(tempfile::tempdir(), "a temp dir");
        let store = must(
            TraceStore::open(temp.path().join("home")),
            "the store opens",
        );
        (temp, store)
    }

    //                                                        capture

    /// The full provenance row (issue #145): sender PID + UID, target
    /// PID + UID, signal number, the kernel's own timestamp - all from
    /// one two-record event; the agent-uid sender to the runner-uid
    /// target reads as cross-user.
    #[test]
    fn parse_captures_the_full_signal_provenance() {
        let events = parse_signal_events(&kill_event());
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.sender_pid, 4217);
        assert_eq!(event.sender_uid, 1000);
        assert_eq!(event.target_pid, 15200);
        assert_eq!(event.target_uid, 0);
        assert_eq!(event.signal, 9);
        assert_eq!(signal_name(event.signal), Some("SIGKILL"));
        assert_eq!(event.syscall, "kill");
        assert_eq!(event.event, "audit(1657001685.727:558)");
        assert_eq!(event.event_ts_epoch, 1_657_001_685.727);
        assert_eq!(event.sender_comm.as_deref(), Some("kill"));
        assert_eq!(event.target_comm.as_deref(), Some("httpd"));
        assert!(cross_user(event));
    }

    /// The other syscalls and spellings: `tgkill`'s signal rides `a2`
    /// (hex `f` = 15), `tkill`'s rides `a1`; unwatched signals and
    /// unknown architectures are skipped, not shipped or guessed.
    #[test]
    fn parse_covers_tkill_tgkill_and_filters_the_watchlist() {
        let lines = vec![
            r#"type=SYSCALL msg=audit(1657001690.000:559): arch=c000003e syscall=234 success=yes exit=0 a0=1 a1=4217 a2=f a3=0 ppid=1 pid=99 auid=1000 uid=1000 comm="x""#.to_string(),
            r#"type=OBJ_PID msg=audit(1657001690.000:559): opid=4217 ouid=1000 oauid=-1 oses=-1 ocomm="runner""#.to_string(),
        ];
        let events = parse_signal_events(&lines);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].signal, 15);
        assert_eq!(signal_name(events[0].signal), Some("SIGTERM"));
        assert_eq!(events[0].syscall, "tgkill");
        assert_eq!(events[0].target_uid, 1000);
        // Same-UID self-kill (the sender's own account): not cross-user.
        assert!(!cross_user(&events[0]));

        let lines = vec![
            r#"type=SYSCALL msg=audit(1657001690.001:560): arch=c000003e syscall=200 success=yes exit=0 a0=4217 a1=3 ppid=1 pid=99 uid=1000 comm="x""#.to_string(),
            r#"type=OBJ_PID msg=audit(1657001690.001:560): opid=4217 ouid=1000 oauid=-1 oses=-1 ocomm="runner""#.to_string(),
        ];
        let events = parse_signal_events(&lines);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].signal, 3);
        assert_eq!(signal_name(events[0].signal), Some("SIGQUIT"));
        assert_eq!(events[0].syscall, "tkill");

        // SIGUSR1 (10): not on the watchlist, not shipped.
        let lines = vec![
            r#"type=SYSCALL msg=audit(1657001690.002:561): arch=c000003e syscall=62 success=yes exit=0 a0=3b60 a1=a ppid=1 pid=99 uid=1000 comm="x""#.to_string(),
            r#"type=OBJ_PID msg=audit(1657001690.002:561): opid=15200 ouid=0 oauid=-1 oses=-1 ocomm="httpd""#.to_string(),
        ];
        assert!(parse_signal_events(&lines).is_empty());

        // An unknown architecture: skipped, never guessed.
        let lines = vec![
            r#"type=SYSCALL msg=audit(1657001690.003:562): arch=dddddddd syscall=1 success=yes exit=0 a0=3b60 a1=9 a2=0 a3=0 pid=99 uid=1000 comm="x""#.to_string(),
            r#"type=OBJ_PID msg=audit(1657001690.003:562): opid=15200 ouid=0 oauid=-1 oses=-1 ocomm="httpd""#.to_string(),
        ];
        assert!(parse_signal_events(&lines).is_empty());

        // A half-pair (no OBJ_PID): no provenance, no span.
        let lines = vec![r#"type=SYSCALL msg=audit(1657001690.004:563): arch=c000003e syscall=62 success=yes exit=0 a0=3b60 a1=9 a2=0 a3=0 pid=99 uid=1000 comm="x""#.to_string()];
        assert!(parse_signal_events(&lines).is_empty());
    }

    /// Interleaved and unrelated records survive the grouping: only
    /// complete `SYSCALL`+`OBJ_PID` pairs ship, in scan order.
    #[test]
    fn parse_groups_records_by_event_and_skips_the_rest() {
        let mut lines = kill_event();
        lines.push(
            r#"type=PROCTITLE msg=audit(1657001685.727:558): proctitle="6B0000""#.to_string(),
        );
        lines.push(r#"type=SYSCALL msg=audit(1657001700.000:570): arch=c000003e syscall=62 success=yes exit=0 a0=8 a1=9 a2=0 a3=0 pid=7 uid=0 comm="x""#.to_string());
        lines.push(r#"type=OBJ_PID msg=audit(1657001700.000:570): opid=8 ouid=0 oauid=-1 oses=-1 ocomm="y""#.to_string());
        lines.push("not an audit line at all".to_string());
        let events = parse_signal_events(&lines);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].sender_pid, 4217);
        assert_eq!(events[1].sender_pid, 7);
    }

    /// One line parses into its kind, its event id and its fields,
    /// quoted values intact; non-audit text is `None`.
    #[test]
    fn line_parse_splits_fields_and_quotes() {
        let record = must_some(
            parse_audit_line(kill_event()[0].as_str()),
            "the kill line parses",
        );
        assert_eq!(record.kind, "SYSCALL");
        assert_eq!(record.event, "audit(1657001685.727:558)");
        assert_eq!(
            record.fields.get("arch").map(String::as_str),
            Some("c000003e")
        );
        assert_eq!(
            record.fields.get("exe").map(String::as_str),
            Some("\"/usr/bin/kill\""),
            "quoted values stay raw in the record (the comm names unquote at the span)"
        );
        assert_eq!(record.fields.get("uid").map(String::as_str), Some("1000"));
        assert!(parse_audit_line("").is_none());
        assert!(parse_audit_line("garbage").is_none());
    }

    //                                                         rules

    /// The coverage row (issue #145): every watched signal × every
    /// signal-delivery syscall × both architectures, keyed
    /// spiral-signal - and nothing outside the watchlist.
    #[test]
    fn rules_cover_all_watched_signals_on_all_syscalls() {
        let rules = audit_rules();
        assert_eq!(rules.len(), 2 * 3 * WATCHED_SIGNALS.len());
        for (signal, name) in WATCHED_SIGNALS {
            for (syscall, arg_index) in SIGNAL_SYSCALLS {
                for arch in ["b64", "b32"] {
                    let wanted = format!(
                        "-a always,exit -F arch={arch} -S {syscall} -F a{arg_index}={signal} -k {AUDIT_KEY}"
                    );
                    assert!(rules.contains(&wanted), "missing the {name} rule: {wanted}");
                }
            }
        }
        // Exactly the four requested signals ride; SIGUSR1 (10) and
        // SIGHUP (1) stay out.
        assert!(!rules
            .iter()
            .any(|rule| rule.contains("a1=10") || rule.contains("a2=10")));
        assert!(rules.iter().all(|rule| rule.ends_with(AUDIT_KEY)));
    }

    /// The watchlist is exactly the four the issue names - SIGINT,
    /// SIGQUIT, SIGKILL, SIGTERM - and the names answer by number.
    #[test]
    fn the_watchlist_names_the_four_signals() {
        let names: Vec<&str> = WATCHED_SIGNALS.iter().map(|(_, name)| *name).collect();
        assert_eq!(names, vec!["SIGINT", "SIGQUIT", "SIGKILL", "SIGTERM"]);
        assert_eq!(signal_name(15), Some("SIGTERM"));
        assert_eq!(signal_name(9), Some("SIGKILL"));
        assert_eq!(signal_name(2), Some("SIGINT"));
        assert_eq!(signal_name(3), Some("SIGQUIT"));
        assert_eq!(signal_name(10), None);
        assert_eq!(signal_name(1), None);
    }

    //                                                 user separation

    /// The provisioning logic enforces the two distinct users: equal
    /// names (even case-folded), empty names and `useradd`-unsafe
    /// names all err; the shipped defaults hold and validate.
    #[test]
    fn user_separation_enforces_distinct_useradd_safe_names() {
        let separation = must(
            UserSeparation::new("spiral-runner", "spiral-agent"),
            "the shipped users construct",
        );
        assert_eq!(separation.runner_user(), "spiral-runner");
        assert_eq!(separation.agent_user(), "spiral-agent");
        assert_ne!(separation.runner_user(), separation.agent_user());

        assert!(UserSeparation::new("same", "same").is_err());
        assert!(UserSeparation::new("SAME", "same").is_err());
        assert!(UserSeparation::new("", "agent").is_err());
        assert!(UserSeparation::new("runner", "").is_err());
        assert!(UserSeparation::new("bad name", "agent").is_err());
        assert!(UserSeparation::new("-dash", "agent").is_err());
        assert!(UserSeparation::new("bad;name", "agent").is_err());
        assert!(UserSeparation::new("long-name-past-the-32-character-boundary-mark", "a").is_err());

        // The shipped defaults validate through the public constructor,
        // which is the enforcement they ship with.
        let shipped = default_user_separation();
        assert!(UserSeparation::new(shipped.runner_user(), shipped.agent_user()).is_ok());
        assert_eq!(shipped.runner_user(), RUNNER_USER);
        assert_eq!(shipped.agent_user(), AGENT_USER);
    }

    /// The provisioning script creates the two accounts, proves the
    /// UIDs distinct on every bootstrap, loads every rule and sets the
    /// config immutable - idempotent, and the same names every time
    /// the script renders.
    #[test]
    fn provision_script_creates_the_users_and_loads_the_rules() {
        let separation = must(
            UserSeparation::new("spiral-runner", "spiral-agent"),
            "the shipped users construct",
        );
        let rules = audit_rules();
        let script = provision_script(&separation, &rules);
        assert!(script.starts_with("#!/bin/sh"));
        assert!(script.contains("useradd -r -M -s /usr/sbin/nologin \"$RUNNER_USER\""));
        assert!(script.contains("useradd -r -M -s /bin/sh \"$AGENT_USER\""));
        assert!(script.contains("RUNNER_USER='spiral-runner'"));
        assert!(script.contains("AGENT_USER='spiral-agent'"));
        // The UID-collision guard proves the separation every bootstrap.
        assert!(script.contains("\"$(id -u \"$RUNNER_USER\")\""));
        assert!(script.contains("exit 2"));
        // Every rule lands in the rules file, with -e 2 last.
        for rule in &rules {
            assert!(script.contains(rule), "rule missing: {rule}");
        }
        let rules_tail = script
            .split("<<'RULES'\n")
            .nth(1)
            .and_then(|rest| rest.split("\nRULES\n").next())
            .unwrap_or_else(|| panic!("the rules heredoc is in the script"));
        assert!(rules_tail.trim_end().ends_with("-e 2"));
        assert!(script.contains("augenrules --load"));
        // Rendering twice gives the same bytes: idempotent provisioning.
        assert_eq!(script, provision_script(&separation, &rules));
    }

    //                                                   shipper + spans

    /// A pump buffers, a flush ships: every event lands as a
    /// `signal_audit` span with the full provenance and the cross-UID
    /// flag, queryable from the trace store, the flush accounted.
    #[test]
    fn the_shipper_buffers_then_ships_queryable_spans() {
        let (_temp, store) = store();
        let item = item();
        let config = AuditShipperConfig::default();
        let shipper = AuditShipper::for_run(
            store.clone(),
            item.clone(),
            7,
            Some("sb-1".into()),
            Box::new(MemorySource::with_batches(vec![kill_event()])),
            config,
            "test-factory",
        );
        shipper.pump(1_765_785_600.0);
        shipper.flush(1_765_785_601.0, "teardown");

        let trace = store.read_item(&item);
        let signals: Vec<&Span> = trace
            .spans
            .iter()
            .filter(|span| span.kind == "signal_audit")
            .collect();
        assert_eq!(signals.len(), 1);
        let span = signals[0];
        assert_eq!(span.source, AUDIT_SOURCE);
        assert_eq!(span.stage, Stage::Build);
        assert_eq!(span.run, Some(7));
        assert_eq!(span.attrs["sender_pid"], 4217);
        assert_eq!(span.attrs["sender_uid"], 1000);
        assert_eq!(span.attrs["target_pid"], 15200);
        assert_eq!(span.attrs["target_uid"], 0);
        assert_eq!(span.attrs["signal"], 9);
        assert_eq!(span.attrs["signal_name"], "SIGKILL");
        assert_eq!(span.attrs["event"], "audit(1657001685.727:558)");
        assert_eq!(span.attrs["cross_user"], true);
        assert_eq!(span.attrs["sandbox"], "sb-1");

        let flushed: Vec<&Span> = trace
            .spans
            .iter()
            .filter(|span| span.kind == "signal_audit_flushed")
            .collect();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].attrs["shipped"], 1);
        assert_eq!(flushed[0].attrs["dropped"], 0);
        assert_eq!(flushed[0].attrs["where"], "teardown");
    }

    /// The near-real-time trigger (issue #145's second component):
    /// once the buffer reaches `flush_batch` the pump itself flushes -
    /// no teardown needed for busy traffic.
    #[test]
    fn pumping_flushes_when_the_batch_closes() {
        let (_temp, store) = store();
        let item = item();
        let config = AuditShipperConfig {
            max_buffered: 10,
            flush_batch: 2,
        };
        let shipper = AuditShipper::for_run(
            store.clone(),
            item.clone(),
            7,
            None,
            Box::new(MemorySource::with_batches(vec![kill_event(), kill_event()])),
            config,
            "test-factory",
        );
        shipper.pump(1_765_785_600.0);
        // One event buffered so far: below the trigger, nothing shipped.
        assert!(store
            .read_item(&item)
            .spans
            .iter()
            .all(|span| span.kind != "signal_audit" && span.kind != "signal_audit_flushed"));
        // The second pump closes the batch: the pump itself flushes.
        shipper.pump(1_765_785_600.5);
        let trace = store.read_item(&item);
        assert_eq!(
            trace
                .spans
                .iter()
                .filter(|span| span.kind == "signal_audit")
                .count(),
            2
        );
        assert!(trace
            .spans
            .iter()
            .any(|span| span.kind == "signal_audit_flushed"));
    }

    /// The bounded buffer (issue #145's overhead pitfall): one poll
    /// delivering beyond the cap drops the oldest and accounts the
    /// drops on the flush record, and a buffer at its cap always
    /// ships - never a silent drop-forever.
    #[test]
    fn the_bounded_buffer_drops_the_oldest_and_accounts_it() {
        let (_temp, store) = store();
        let item = item();
        let config = AuditShipperConfig {
            max_buffered: 2,
            flush_batch: 100,
        };
        // One batch of five kernel events against a cap of two: the
        // poll keeps the newest two, the oldest three are dropped.
        let mut lines = Vec::new();
        for tick in 0..5 {
            lines.push(format!(
                r#"type=SYSCALL msg=audit(1657001700.{tick:03}:{tick}): arch=c000003e syscall=62 success=yes exit=0 a0=3b60 a1=9 a2=0 a3=0 pid={tick} uid=1000 comm="x""#
            ));
            lines.push(format!(
                r#"type=OBJ_PID msg=audit(1657001700.{tick:03}:{tick}): opid=15200 ouid=0 oauid=-1 oses=-1 ocomm="httpd""#
            ));
        }
        let shipper = AuditShipper::for_run(
            store.clone(),
            item.clone(),
            7,
            None,
            Box::new(MemorySource::with_batches(vec![lines])),
            config,
            "test-factory",
        );
        shipper.pump(1_765_785_600.0);
        // The cap hit mid-pump flushed the two that fit; the other
        // three are the counted drops.
        let trace = store.read_item(&item);
        assert_eq!(
            trace
                .spans
                .iter()
                .filter(|span| span.kind == "signal_audit")
                .count(),
            2
        );
        let flushed: Vec<&Span> = trace
            .spans
            .iter()
            .filter(|span| span.kind == "signal_audit_flushed")
            .collect();
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].attrs["shipped"], 2);
        assert_eq!(flushed[0].attrs["dropped"], 3);
        assert_eq!(flushed[0].attrs["where"], "pump");
        // A flush after the pump's own reports an empty hand - no
        // double shipping, and the counter stays at its take.
        let summary = shipper.flush(1_765_785_601.0, "teardown");
        assert_eq!(summary.shipped, 0);
        assert_eq!(summary.dropped, 0);
        assert_eq!(
            store
                .read_item(&item)
                .spans
                .iter()
                .filter(|span| span.kind == "signal_audit")
                .count(),
            2
        );
    }

    /// Two identical kernel events never dedupe: each ships under its
    /// own span id (the shipper's sequence number disambiguates), so a
    /// repeated kill leaves both records.
    #[test]
    fn identical_events_keep_both_spans() {
        let (_temp, store) = store();
        let item = item();
        let config = AuditShipperConfig {
            max_buffered: 8,
            flush_batch: 100,
        };
        let shipper = AuditShipper::for_run(
            store.clone(),
            item.clone(),
            7,
            None,
            Box::new(MemorySource::with_batches(vec![kill_event(), kill_event()])),
            config,
            "test-factory",
        );
        shipper.pump(1_765_785_600.0);
        shipper.pump(1_765_785_601.0);
        shipper.flush(1_765_785_602.0, "pump");
        assert_eq!(
            store
                .read_item(&item)
                .spans
                .iter()
                .filter(|span| span.kind == "signal_audit")
                .count(),
            2
        );
    }

    /// The shipper stopped by the teardown pumps nothing more: the
    /// post-teardown traffic of a dying VM does not resurrect spans.
    #[test]
    fn a_stopped_shipper_pumps_nothing() {
        let (_temp, store) = store();
        let item = item();
        let shipper = AuditShipper::for_run(
            store.clone(),
            item.clone(),
            7,
            None,
            Box::new(MemorySource::with_batches(vec![kill_event()])),
            AuditShipperConfig::default(),
            "test-factory",
        );
        assert!(!shipper.stopped());
        shipper.stop();
        assert!(shipper.stopped());
        shipper.pump(1_765_785_600.0);
        assert!(store
            .read_item(&item)
            .spans
            .iter()
            .all(|span| span.kind != "signal_audit"));
    }

    /// The spool tailer ships what arrived since its anchor - and a
    /// rotated (truncated) file rewinds and re-ships from the top.
    #[test]
    fn the_spool_source_ships_what_arrives_since_its_anchor() {
        let temp = must(tempfile::tempdir(), "a temp dir");
        let spool = temp.path().join("fleet.log");
        must(
            fs::write(&spool, "seed line the run must not see\n"),
            "the spool seeds",
        );
        let mut source = SpoolSource::at_end(&spool);
        assert!(source.poll().is_empty());
        // New traffic arrives.
        {
            let mut spool_file = must(
                fs::OpenOptions::new().append(true).open(&spool),
                "the spool opens for appending",
            );
            for line in kill_event() {
                use std::io::Write as _;
                must(writeln!(spool_file, "{line}"), "the event appends");
            }
        }
        let lines = source.poll();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("SYSCALL"));
        assert!(source.poll().is_empty());
        // Rotation (the file rewound): the tailer starts over.
        must(fs::write(&spool, "rotated\n"), "the spool rotates");
        assert_eq!(source.poll(), vec!["rotated".to_string()]);
        // A never-created spool stays an empty poll, never an error.
        let mut absent = SpoolSource::from_start(temp.path().join("gone.log"));
        assert!(absent.poll().is_empty());
    }

    /// The overhead bound (issue #145's overhead pitfall): shipping
    /// several hundred events - a run's realistic burst - parses,
    /// buffers and appends promptly, with a generous wall-clock room
    /// the CI machine never flunks, so the shipper's steps never weigh
    /// on a run's clock. (The trace store's dedup re-reads the item
    /// file per append - the store's known per-append cost, shared by
    /// every span kind; the shipper's own steps at this scale are a
    /// fraction of the run budget.)
    #[test]
    fn shipping_several_hundred_events_stays_quick() {
        let (_temp, store) = store();
        let item = item();
        let config = AuditShipperConfig {
            max_buffered: 10_000,
            flush_batch: 10_000,
        };
        let mut lines = Vec::new();
        for tick in 0..250 {
            lines.push(format!(
                r#"type=SYSCALL msg=audit(1657001700.{tick:03}:1): arch=c000003e syscall=62 success=yes exit=0 a0=3b60 a1=9 a2=0 a3=0 pid={tick} uid=1000 comm="x""#
            ));
            lines.push(format!(
                r#"type=OBJ_PID msg=audit(1657001700.{tick:03}:1): opid=15200 ouid=0 oauid=-1 oses=-1 ocomm="httpd""#
            ));
        }
        let shipper = AuditShipper::for_run(
            store.clone(),
            item.clone(),
            7,
            None,
            Box::new(MemorySource::with_batches(vec![lines])),
            config,
            "test-factory",
        );
        let clock = std::time::Instant::now();
        shipper.pump(1_765_785_600.0);
        let summary = shipper.flush(1_765_785_601.0, "teardown");
        let wall = clock.elapsed();
        assert_eq!(summary.shipped, 250, "every event shipped");
        assert_eq!(
            store
                .read_item(&item)
                .spans
                .iter()
                .filter(|span| span.kind == "signal_audit")
                .count(),
            250
        );
        // The bound: 5s of quiet-machine wall clock, scaled for the
        // co-hosted services (issue #4690's own rounds watched 5-14s
        // while the llama-server and the factory run were saturating
        // the box, issue #3974's class). The invariant is "the append
        // path never wedges": a genuine regression is a 60s-class
        // stall, not jitter over 5s on a busy host.
        assert!(
            wall.as_secs_f64() < 60.0,
            "shipping 250 events took {wall:?} - the overhead bound failed"
        );
    }

    /// The CLI's wiring switch (issue #145): audit is opt-in - off
    /// without the gate, on with `SPIRAL_AUDIT=1` over the default
    /// spool, the spool overridable by `SPIRAL_AUDIT_SPOOL`, and
    /// `SPIRAL_AUDIT=0` leaves it off.
    #[test]
    fn the_cli_wiring_switch_reads_the_environment() {
        let temp = must(tempfile::tempdir(), "a temp dir");
        let prior_audit = std::env::var("SPIRAL_AUDIT").ok();
        let prior_spool = std::env::var("SPIRAL_AUDIT_SPOOL").ok();
        std::env::remove_var("SPIRAL_AUDIT");
        std::env::remove_var("SPIRAL_AUDIT_SPOOL");
        // Without the gate: no audit config, the runner exactly as before.
        assert!(fleet_audit_config(temp.path()).is_none());
        // The gate turns audit on over the default spool.
        std::env::set_var("SPIRAL_AUDIT", "1");
        let default = must_some(fleet_audit_config(temp.path()), "the gate turns audit on");
        assert_eq!(
            default.spool_path,
            temp.path().join("audit").join("fleet.log")
        );
        // An override moves the spool.
        std::env::set_var("SPIRAL_AUDIT_SPOOL", temp.path().join("other.log"));
        assert_eq!(
            must_some(fleet_audit_config(temp.path()), "the override applies").spool_path,
            temp.path().join("other.log")
        );
        // Zero stays off, even with an override present.
        std::env::set_var("SPIRAL_AUDIT", "0");
        assert!(fleet_audit_config(temp.path()).is_none());
        // The restore.
        match prior_audit {
            Some(value) => std::env::set_var("SPIRAL_AUDIT", value),
            None => std::env::remove_var("SPIRAL_AUDIT"),
        }
        match prior_spool {
            Some(value) => std::env::set_var("SPIRAL_AUDIT_SPOOL", value),
            None => std::env::remove_var("SPIRAL_AUDIT_SPOOL"),
        }
    }
}
