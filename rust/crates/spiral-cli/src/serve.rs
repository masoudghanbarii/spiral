//! spiral_cli::serve — thin loopback HTTP server (all I/O lives here).
//!
//! CLI/env options plumbing, loopback-only binding (foreign binds refuse
//! with exit 2), source discovery + tail reads, the GET routes
//! (`/`, `/favicon.png`, `/api/lifecycle`, `/api/workitems`,
//! `/api/scorecards`, `/api/metrics`, `/api/experiments`,
//! `/api/stage_history`, `/api/hooks`), and the one write route of
//! issue #115: `POST /api/runs/{item}/retry` (the `/api/v1/runs/{item}/
//! retry` spelling of the issue is an alias) — re-queues a failed run,
//! guarded against double submissions by an in-memory pending-event
//! set. The pure logic lives in
//! `spiral-core::lifecycle`, `spiral-core::state`,
//! `spiral-core::scorecard`, `spiral-core::metrics`,
//! `spiral-core::stage_history` and `spiral-core::retry` (ADR-0001 D2).
//! Written for issue #7 as
//! the port of the original Python dashboard that issue #56 removed
//! once this server took over.

use crate::metrics::metrics_payload;
use serde_json::json;
use serde_json::Value;
use spiral_core::lifecycle;
use spiral_core::retry::Rejection;
use spiral_core::scorecard::{scorecards, Outcome, Scorecard};
use spiral_core::span::{span_id, ts_key, ItemRef, Span, Stage};
use spiral_core::stage_history::{latest_run_status, parse_stage, RunStatus, CHAIN_DEPTH};
use spiral_core::state::{self, ItemView};
use spiral_store::stage_history as stage_store;
use spiral_store::trace::{spiral_home, TraceStore};
use std::collections::HashMap;
use std::io::{Read, Seek, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const DEFAULT_PORT: i64 = 8321;
pub const LOOPBACK_HOSTS: [&str; 4] = ["", "127.0.0.1", "localhost", "::ffff:127.0.0.1"];
pub const READ_TAIL_BYTES: u64 = 2 * 1024 * 1024; // per-source read cap (logs rotate at 5 MiB)
pub const SERVER_VERSION: &str = "agent-dashboard/1.0";

// -------------------------------------------------------------- retry (#115)

/// The double-submit guard window of the retry endpoint (issue #115): a
/// work item's accepted retry keeps its pending slot this long, and a
/// second POST inside the window is refused with a conflict instead of
/// queueing a duplicate attempt.
pub const RETRY_GUARD_WINDOW_S: f64 = 300.0;
/// The POST-body cap of the retry endpoint (a note, at most — anything
/// larger is refused without reading it).
pub const RETRY_BODY_CAP: usize = 64 * 1024;

pub const USAGE: &str = "usage: spiral serve [--port 8321] [--bind 127.0.0.1]\n           [--ledger <path>] [--logs-dir <dir>] [--daemon-log <path>]\n           [--daemon-dir <dir>]\n\nlocal loopback lifecycle dashboard for the issue-agent daemon\n\nusage: spiral ingest [--daemon-dir <dir>]\n\none ingest pass of the daemon log and ledger into the trace store;\nprints the report as one JSON line (read, appended, duplicates, parse_errors)\n\nusage: spiral intake\n\nthe relay intake (ADR-0001 D1, issue #40): subscribe to the smee.io\nrelay of the GitHub webhook, verify every event's signature, run the\ndeduplicate / trusted-author / anti-loop / cooldown / hourly-cap / queue\ngates and append one span per verdict (event_seen, queued, skipped,\nnotify_only, queue_full_drop; the connection lifecycle as stream_*\nspans); exits 2 unless [modes] intake = \"on\", and takes the relay URL\nand hook secret from [intake] in the spiral home's local.toml (neither\nis ever printed); the capability is off by default\n\nusage: spiral report <issue-number> <phase> [message...]\n\nthe builder's issue comment (issue #41): posts one comment of the\n**Issue agent · run N · phase** shape with the anti-loop marker; the\nrun id, model, repository and marker come from the environment the\nrunner hands the builder (SPIRAL_RUN_ID / SPIRAL_MODEL / SPIRAL_REPO /\nSPIRAL_MARKER, with the daemon's ISSUE_AGENT_* spellings as fallbacks);\nphase is one of queued, start, progress, warn, summary, done, fail;\nexits 0 on a posted comment, otherwise 2\n\nusage: spiral factory check [--root <dir>]\n\nvalidate factory/factory.toml against factory/invariants.toml under <dir>\n(default: the current directory) and print one JSON line: {\"ok\": true,\n\"version\"} with exit 0, or {\"ok\": false, \"errors\"} with exit 2\n\nusage: spiral score [--item owner/repo#n]\n\nprint one JSON line per run scorecard (ADR-0001 F7) — for one item with\n--item, or for every item of the trace store; finished scorecards are\nalso recorded as scorecard spans, and running the command again appends\nnothing\n\nusage: spiral stage-index up|down [--home <dir>]\n\nthe stage-context\nmigration of the trace store (issue #103): up creates or refreshes the\nstage_index artifact of the store home (schema declaration + one index\nfile per pipeline stage), down removes the artifact whole — no orphaned\nschema after a rollback; both print one JSON line\n\nusage: spiral metrics [--last <n>] [--by-factory]\n\nthe fleet metrics of the hill-climbing loop (issue #36) over the\nfinished runs of the trace store, as one JSON object: {\"metrics\":\n{...}}, plus {\"by_factory\": [...]} with --by-factory, the always-on\nintake-source segmentation of issue #106, {\"by_source\": [...]}, and\nthe delivery quality of issue #93; --last <n>\nnarrows the window to the last n items that finished (by item); the\nnumbers are the same as GET /api/metrics reads for the same store\n\nusage: spiral migrate --forward | --reverse\n\nthe store migrations of issue #106, applied to the trace store at\n$SPIRAL_HOME; --forward backfills every span that carries no\nsource_identity with \"unknown\" (historical data classifies under it,\ncreator_identity and origin_ticket stay unset); --reverse strips the\nattribution and cost_scope fields again, including any incorrectly\nassociated records, the data repair a rollback needs; both passes are\nidempotent, rewrite files atomically, never touch span ids or lines\nthey cannot parse, and print one JSON report (mode, files, spans,\nchanged, parse_errors, errors)\n\nusage: spiral experiment list\n\nthe experiment ledger of the hill-climbing loop (issue #38) as one JSON\nline: {\"experiments\": [...]}, in started_ts order — the same list GET\n/api/experiments returns for the same store (issue #38)\n\nusage: spiral update [--check]\n\ncheck for a newer release (--check prints one JSON line with `current`,\n`latest` and `update_available`) or run scripts/install.sh for the latest\nrelease; the running version is what `spiral --version` prints\n\nusage: spiral run [--once] [--interval <seconds>]\n\nthe reactor loop (ADR-0001 D5, issue #26): one pass is load (an invalid\nfactory prints the problems and exits 2), ingest the daemon log and\nGitHub, fold every item, decide, execute each action under its\ncapability's mode, and print one JSON pass line to stderr (ts, items,\nactions, done, shadow, failed); sleeps --interval seconds (default 30)\nbetween passes, or exits after one pass with --once\n\nusage: spiral analyze [--dry-run]\n\none pass of the engine analysis (ADR-0001 D8, issue #37): the failure\nsignatures of the last improve.window_items items (default 30) counted,\nthe candidates under improve.min_count and improve.max_open proposed by\nthe agent chain, and each validated proposal opened as one\nfactory-improvement-labelled issue (or rehearsed, when the improve mode\nis shadow); appends one analysis_run span, the mark spiral run reads —\nanalysis starts at most once per improve.every_hours (default 24);\n--dry-run performs no effect and appends no span\n\nusage: spiral release-check <owner/repo>\n\nprint the release decision of one target (ADR-0001 D7, issue #33) as\none JSON line — {\"decision\":\"ship\", tag, items, notes} or\n{\"decision\":\"hold\", reasons} — read-only: GitHub is read, and no\nrelease is created, no span is appended; a repo that is no factory\ntarget exits 2\n\nusage: spiral automation <verb> [...]\n\nthe declarative automation lifecycle (issue #101): validate a YAML\nautomation document (`validate <file>`), print the plan the document\nwould apply (`plan <file>`, one JSON line with the plan token), apply\nit under that token (`apply <file> --token <token>` — the token is\nre-derived at apply time, so any drift between plan and apply is\nrefused), show the live state (`show`), batch-validate or rotate\ncredentials (`credentials-validate <ref>...` reads the index once for\nany number of refs; `credentials-rotate <id> --fingerprint <f>`\nbumps the credential epoch, never the revision, so in-flight plans\nstay valid), reverse an ownership migration\n(`reverse-owner <name>`), merge freshly-discovered bindings\n(`refresh <file>` — a pinned binding is never touched), or fold an\napi-side view sync (`sync-views <view> <automation>...` — a change\nthe YAML schema cannot express is refused, never dropped); exits 0 on\nsuccess, 1 on I/O or a held row lock, 2 on usage or validation\nfailures, 3 on a refused fold\n\nusage: spiral hooks status
       spiral hooks sync <owner/repo> [--force] [--workspace <id>]\n\nthe webhook lifecycle (issue #108): `status` prints one JSON line\n{\"hooks\": {\"schema\", \"fresh_window_s\", \"repos\": [...]}} — the\nreadiness projection of the hook ledger (state, hook-exists,\nsecret-configured, workspaces, last-delivery freshness of every\nmanaged repository; no secret material anywhere, the boolean only).\n`sync` ensures the workspace's hook on the repository: it shares the\nprovisioned one, adopts a same-url hook GitHub already carries\n(updating its secret), or creates a fresh hook with a fresh signing\nsecret (held encrypted at rest, printed nowhere); --force takes the\nslot past a stale or stuck claim (the manual sync fallback — the\ndisplaced holder is what the sync reports), --workspace <id> names\nthe claiming workspace (default local); failures print a kind name\nonly (gh stderr and every secret stay out of the process's output);\nGET /api/hooks serves the same projection, ?fresh_s=<seconds> is the\ndelivery-freshness window\n\nusage: spiral credproxy add-token <member> <provider> <token> [--key-file <path>]\n       spiral credproxy status\n       spiral credproxy bump <credential-id> <new-token> [--key-file <path>]\n       spiral credproxy revoke <credential-id>\n       spiral credproxy rotate-owner <credential-id> <new-member>\n       spiral credproxy serve <credential-id> [--port <port>] [--key-file <path>]\n\nthe subscription credential proxy (issue #102): add or rotate a\nmember's subscription token in the sealed credential store (at-rest:\nAES-like keystream seal over SHA-256; the key never touches the\ndisk), revoke it (open leases are reclaimed), rotate the credential's\nowner (open leases move to revalidating), print the store's status,\nor serve the loopback proxy the leased agent runs send their provider\ntraffic through (bound to 127.0.0.1 only; the lease id arrives in the\nX-Spiral-Lease header; redirects are refused, bodies are capped, and\nevery response is redacted of the leased token). The master key comes\nfrom SPIRAL_CREDPROXY_KEY or --key-file <path>; it is never printed\nor stored\n\nusage: spiral assignment add <agent-id> --credential <credential-id> [--home <dir>]\n       spiral assignment remove <agent-id> [--home <dir>]\n       spiral assignment reorder <agent-1> <agent-2> ... [--home <dir>]\n       spiral assignment show [--home <dir>]\n\nthe agent-assignment rotation (issue #107): add a member (its\nsubscription must be connected; the credential id is required and\nunique per member), remove one (the roster never empties — the last\nmember stays), reorder the whole roster (the order names every member\nexactly once), or show the state as one JSON line. The runner pins\nevery dequeued run to the rotation's next eligible agent, round-robin,\nand the run's credential lease rides that agent's credential; taskless\nruns reserve the next turn instead of consuming one, and duplicate\ndeliveries never spend a second one. Exits 0 on success, 1 on I/O or\na held row lock (busy is retryable), 2 on usage or validation failures\n\nusage: spiral verify quality capture|check|propose [--root <dir>]\n\nthe ratcheting code-quality budget (issue #116): capture measures the\ncodebase once and writes the `[quality_budget]` into\nfactory/factory.toml — the baseline, lowered but never raised unless\n--allow-raise is given, and every overridden raise is logged as a\nquality_budget_raised span with the old value, the new value and the\ntimestamp; check measures the same way and enforces the budget as one\nJSON report (pass/fail per metric with the value, the budget and the\ndelta; exit 1 on any regression, a skipped pass with no budget), and\nis what `factory check` runs inside CI so regressing a metric fails\nthe factory step; propose is the drift guard — the limits the improved\ncodebase calls for, with the exact section text to capture\n\nusage: spiral ci plan --paths <p1,p2,...> [--item owner/repo#issue]\n           [--record] [--root <dir>] [--store <dir>] [--run <n>]\n\nthe CI pipeline optimizer's plan (issue #118): the changed file paths\nof a pull request classified with the committed [ci] rules and one\nJSON line printed ({\"classification\", \"full_ci\", \"selected\", \"skipped\",\n\"post_merge_manifest_validation\", \"allowlist_hits\", \"mode\",\n\"spans_recorded\"}); config-only changes keep the build and the\nsecurity scans and skip the integration and e2e suites, a workspace\nmanifest touch arms the post-merge manifest validation, and every\nsecurity-allowlist or unclassified path folds to full CI; with --item\nand --record the ci_classified and ci_jobs_selected spans are appended\nto the trace store (only under [modes] optimize != off)\n\nusage: spiral ci manifest [--item owner/repo#issue] [--record]\n           [--root <dir>] [--store <dir>] [--run <n>]\n\nthe post-merge manifest validation (issue #118): the declared check\nidentifiers of the checkout (rust/Cargo.toml workspace members plus\nthe factory definition's frozen paths) resolved against the files that\nexist; prints {\"ok\", \"declared\", \"unresolved\", \"mode\"} and exits 0\nwhen every identifier resolves, 1 with the unresolved list otherwise;\nwith --item and --record the ci_postmerge_verified or\nci_postmerge_failed span is appended (only under [modes] optimize !=\noff)\n\nusage: spiral template register <dir> [--home <dir>]\n       spiral template list [--home <dir>]\n\nthe workspace template registry (issue #128): register validates a\ntemplate directory (`template.toml`, an optional `files/` tree, an\noptional `scripts/` tree) and stamps its content hash — script bytes\nare stored exactly as given, never trimmed; list prints one JSON line\nper registered template\n\nusage: spiral workspace init <template> <name> [--repo <owner/name>]\n           [--base <branch>] [--branch <branch>] [--dest <dir>]\n           [--idempotency-key <key>] [--home <dir>]\n       spiral workspace migrate up|down [--home <dir>]\n\nthe workspace initialization (issue #128): init allocates the name\nunder an advisory lease, materialises the template's files byte-exact,\nruns its script steps in order (`sh -c`; a script-only setup clears no\nmodel or billing gate) and opens the pull request with conflict retry;\nthe same --idempotency-key resumes an interrupted setup without\nrepeating a side effect. migrate is the two artifacts' migration: up\ncreates or refreshes the templates registry and the setups artifact,\ndown removes both whole — no orphaned schema after a rollback\n";

/// Wall-clock seconds since the epoch — the edge-only clock: ADR-0001 D2
/// (the pure core takes time as a parameter; `spiral-cli` owns all I/O,
/// including reading the clock, that the moved server code needs).
pub fn system_now_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// --------------------------------------------------------------------------
// Options plumbing (CLI flags > env overrides > defaults)
// --------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Options {
    pub port: i64,
    pub bind: String,
    pub ledger: String,
    pub logs_dir: String,
    pub daemon_log: String,
    pub daemon_dir: String,
    pub daemon_dir_hint: String,
    /// The trace-store home for `/api/workitems` (ADR-0001 F4): env
    /// `SPIRAL_HOME`, or the `$HOME/.spiral` default. An explicit value
    /// (tests) wins over the default.
    pub home: String,
}

impl Options {
    /// The Python `make_options` test fixture shape (port 0 = ephemeral).
    pub fn empty() -> Options {
        Options {
            port: 0,
            bind: "127.0.0.1".to_string(),
            ledger: String::new(),
            logs_dir: String::new(),
            daemon_log: String::new(),
            daemon_dir: String::new(),
            daemon_dir_hint: String::new(),
            home: String::new(),
        }
    }
}

fn env_get(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key).filter(|v| !v.is_empty())
}

/// CLI flags beat env overrides; missing env falls back to defaults.
/// Env: AGENT_DASHBOARD_PORT|BIND|LEDGER|LOGS_DIR|DAEMON_LOG|DAEMON_DIR
/// (also accepts ISSUE_AGENT_DIR for the daemon home).
pub fn load_options(
    argv: &[String],
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Options, String> {
    let env_port = env_get(env, "AGENT_DASHBOARD_PORT");
    let port: i64 = match env_port {
        Some(v) => v
            .parse()
            .map_err(|_| format!("spiral serve: invalid AGENT_DASHBOARD_PORT {:?}\n", v))?,
        None => DEFAULT_PORT,
    };
    let mut opts = Options {
        port,
        bind: env_get(env, "AGENT_DASHBOARD_BIND").unwrap_or_default(),
        ledger: env_get(env, "AGENT_DASHBOARD_LEDGER").unwrap_or_default(),
        logs_dir: env_get(env, "AGENT_DASHBOARD_LOGS_DIR").unwrap_or_default(),
        daemon_log: env_get(env, "AGENT_DASHBOARD_DAEMON_LOG").unwrap_or_default(),
        daemon_dir: env_get(env, "AGENT_DASHBOARD_DAEMON_DIR")
            .or_else(|| env_get(env, "ISSUE_AGENT_DIR"))
            .unwrap_or_default(),
        daemon_dir_hint: String::new(),
        home: env_get(env, "SPIRAL_HOME").unwrap_or_default(),
    };
    opts.daemon_dir_hint = opts.daemon_dir.clone(); // Python: hint = args.daemon_dir

    let mut i = 0;
    while i < argv.len() {
        let flag = argv[i].as_str();
        if !matches!(
            flag,
            "--port"
                | "--bind"
                | "--ledger"
                | "--logs-dir"
                | "--daemon-log"
                | "--daemon-dir"
                | "--help"
                | "-h"
        ) {
            return Err(format!(
                "spiral serve: error: unrecognized arguments: {}\n",
                flag
            ));
        }
        if matches!(flag, "--help" | "-h") {
            return Err("__usage__".to_string());
        }
        i += 1;
        if i >= argv.len() {
            return Err(format!(
                "spiral serve: error: argument {} requires a value\n",
                flag
            ));
        }
        let val = &argv[i];
        match flag {
            "--port" => {
                opts.port = val
                    .parse()
                    .map_err(|_| format!("spiral serve: error: invalid int value: {:?}\n", val))?
            }
            "--bind" => opts.bind = val.clone(),
            "--ledger" => opts.ledger = val.clone(),
            "--logs-dir" => opts.logs_dir = val.clone(),
            "--daemon-log" => opts.daemon_log = val.clone(),
            "--daemon-dir" => {
                opts.daemon_dir = val.clone();
                opts.daemon_dir_hint = val.clone();
            }
            _ => unreachable!(),
        }
        i += 1;
    }
    Ok(opts)
}

pub fn load_options_from_env(argv: &[String]) -> Result<Options, String> {
    load_options(argv, &|key| std::env::var(key).ok())
}

// --------------------------------------------------------------------------
// Bind policy
// --------------------------------------------------------------------------

/// Map a requested bind host to the loopback address. Refuses anything
/// non-loopback (single-user, local view of private files; never exposes a
/// network listener) — the caller turns the refusal into `SystemExit(2)`
/// parity: `resolve_bind` prints the warning and exits 2, `AgentDashboard::new`
/// reports it as `StartError::ForeignBind` for the binary to exit 2 on.
pub fn refusal_message(host: &str) -> String {
    format!(
        "spiral serve: refusing non-loopback bind {:?} — this dashboard is \
         local-only (use 127.0.0.1 / localhost)\n",
        host
    )
}

#[allow(clippy::result_unit_err)]
pub fn resolve_bind_result(host: &str) -> Result<String, ()> {
    let h = host.trim().to_lowercase();
    if LOOPBACK_HOSTS.contains(&h.as_str()) {
        return Ok("127.0.0.1".to_string());
    }
    Err(())
}

/// Python `resolve_bind` parity: warn on stderr and `SystemExit(2)`.
pub fn resolve_bind(host: &str) -> String {
    match resolve_bind_result(host) {
        Ok(b) => b,
        Err(()) => {
            eprint!("{}", refusal_message(host));
            std::process::exit(2);
        }
    }
}

// --------------------------------------------------------------------------
// Source discovery + reading (the I/O layer)
// --------------------------------------------------------------------------

fn is_file(p: &str) -> bool {
    std::path::Path::new(p).is_file()
}

fn join(a: &str, b: &str) -> String {
    format!("{}/{}", a.trim_end_matches('/'), b)
}

fn parent_of(p: &str) -> String {
    match p.rfind('/') {
        Some(i) => p[..i].to_string(),
        None => String::new(),
    }
}

fn basename_of(p: &str) -> String {
    p.rsplit('/').next().unwrap_or(p).to_string()
}

fn home_expand(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{}/{}", home, rest);
        }
    }
    p.to_string()
}

/// Resolve a daemon home: an explicit hint (`--daemon-dir`), then the
/// `ISSUE_AGENT_DIR` env override, then the two conventional homes — the
/// first candidate that exists as a directory wins. `spiral serve` and
/// `spiral ingest` resolve the daemon directory the same way (ADR-0001 F3).
pub fn resolve_daemon_dir(daemon_dir_hint: &str) -> Option<String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    [
        Some(daemon_dir_hint.to_string()).filter(|s| !s.is_empty()),
        env("ISSUE_AGENT_DIR"),
        Some(home_expand("~/repositories/issue-agent")),
        Some(home_expand("~/issue-agent")),
    ]
    .into_iter()
    .flatten()
    .find(|cand| std::path::Path::new(cand).is_dir())
}

fn find_daemon_home(options: &Options) -> Option<String> {
    resolve_daemon_dir(&options.daemon_dir_hint)
}

/// Files directly under `dir` matching `prefix + * + suffix`
/// (`*` matches the empty string too, like Python's glob).
fn glob_dir(dir: &str, prefix: &str, suffix: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let path = e.path().to_string_lossy().to_string();
            if !name.starts_with(prefix)
                || !name.ends_with(suffix)
                || name.len() < prefix.len() + suffix.len()
            {
                continue;
            }
            if is_file(&path) {
                out.push(path);
            }
        }
    }
    out
}

/// Python: glob(d/"ledger*.json") + glob(d/"*"/"ledger*.json") +
/// glob(d/"*"/*"/"ledger*.json") — one shared sort afterwards at the caller.
fn glob_ledger_leaves(daemon_dir: &str) -> Vec<String> {
    let mut hits = glob_dir(daemon_dir, "ledger", ".json");
    if let Ok(rd) = std::fs::read_dir(daemon_dir) {
        let subdirs: Vec<String> = rd
            .flatten()
            .map(|e| e.path().to_string_lossy().to_string())
            .filter(|p| std::path::Path::new(p).is_dir())
            .collect();
        for sub in &subdirs {
            hits.extend(glob_dir(sub, "ledger", ".json"));
            if let Ok(rd2) = std::fs::read_dir(sub) {
                let sub2s: Vec<String> = rd2
                    .flatten()
                    .map(|e| e.path().to_string_lossy().to_string())
                    .filter(|p| std::path::Path::new(p).is_dir())
                    .collect();
                for sub2 in &sub2s {
                    hits.extend(glob_dir(sub2, "ledger", ".json"));
                }
            }
        }
    }
    hits
}

/// Resolve the daemon-log paths and ledger candidates from options.
/// Returns (log_paths, ledger_sources) where ledger_sources is a list of
/// {path, exists, used} objects (used = the parsed ledger).
pub fn discover_sources(options: &Options) -> (Vec<String>, Vec<Value>) {
    let daemon_dir = if !options.daemon_dir.is_empty() {
        Some(options.daemon_dir.clone())
    } else {
        find_daemon_home(options)
    };
    let mut log_paths: Vec<String> = Vec::new();
    if !options.daemon_log.is_empty() {
        log_paths.push(options.daemon_log.clone());
    } else if !options.logs_dir.is_empty() {
        // Python: sorted(glob("daemon.jsonl*") + glob("daemon*.jsonl*")) —
        // overlapping patterns, duplicates kept (faithful, incl. the file
        // counted twice on this opt-in flag path).
        let mut candidates: Vec<String> = glob_dir(&options.logs_dir, "daemon.jsonl", "")
            .into_iter()
            .chain(
                glob_dir(&options.logs_dir, "daemon", "")
                    .into_iter()
                    .filter(|p| basename_of(p).contains(".jsonl")),
            )
            .collect();
        candidates.sort();
        // Python: [c for c in candidates if os.path.isfile(c)]
        log_paths = candidates.into_iter().filter(|c| is_file(c)).collect();
        let launchd = join(&options.logs_dir, "launchd.out.log");
        if is_file(&launchd) {
            log_paths.push(launchd); // stdout mirror; byte-dupes are deduped
        }
    } else if let Some(dd) = &daemon_dir {
        let logs_dir = join(dd, "logs");
        for c in [
            join(&logs_dir, "daemon.jsonl"),
            join(&logs_dir, "daemon.jsonl.1"),
        ] {
            if is_file(&c) {
                log_paths.push(c);
            }
        }
        let launchd = join(&logs_dir, "launchd.out.log");
        if is_file(&launchd) {
            log_paths.push(launchd);
        }
    }

    // ledger: state/ledger.json is the daemon-truth path (Ledger(LEDGER_PATH));
    // auto-discovery adds ledger*.json candidates under the daemon home.
    let mut candidates: Vec<String> = Vec::new();
    if !options.ledger.is_empty() {
        candidates.push(options.ledger.clone());
    } else if let Some(dd) = &daemon_dir {
        candidates.push(join(&join(dd, "state"), "ledger.json"));
        candidates.extend(
            glob_ledger_leaves(dd)
                .into_iter()
                .filter(|h| !h.ends_with(".tmp")),
        );
    }
    candidates.sort();
    candidates.dedup();
    let ledger_path = candidates.iter().find(|p| is_file(p)).cloned();
    let ledger_sources: Vec<Value> = candidates
        .iter()
        .map(|p| {
            serde_json::json!({
                "path": p,
                "exists": is_file(p),
                "used": ledger_path.as_deref() == Some(p.as_str()),
            })
        })
        .collect();
    (log_paths, ledger_sources)
}

/// Last <= max_bytes of a text file; the first (partial) line is dropped
/// when a seek happened (Python: seek + readline() + read(max_bytes)).
/// Missing/unreadable -> "" (never panics).
pub fn read_text_tail(path: &str, max_bytes: u64) -> String {
    if path.is_empty() || !is_file(path) {
        return String::new();
    }
    let size = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(_) => return String::new(),
    };
    let mut data = Vec::new();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut f = std::fs::File::open(path)?;
        if size > max_bytes {
            use std::io::SeekFrom;
            f.seek(SeekFrom::Start(size - max_bytes))?;
            // drop the partial line at the seek point (readline() parity):
            // discard bytes up to and including the next '\n' — anything in
            // that buffer after the newline is real data, kept (the file
            // position stays linear, so the take() below continues cleanly).
            let mut have = 0usize; // bytes filled into `data` from the buffer
            loop {
                let mut chunk = [0u8; 1024];
                let n = f.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break; // EOF inside the partial line
                }
                if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
                    let tail = &chunk[pos + 1..n];
                    data.extend_from_slice(tail);
                    have += tail.len();
                    break;
                }
                have += n; // whole chunk is the partial line: discard
                if have as u64 >= max_bytes {
                    break;
                }
            }
            let remaining = (max_bytes as usize).saturating_sub(have);
            f.take(remaining as u64).read_to_end(&mut data)
        } else {
            f.take(max_bytes).read_to_end(&mut data)
        }
    }));
    match res {
        Ok(Ok(_)) => String::from_utf8_lossy(&data).to_string(),
        _ => String::new(),
    }
}

fn jbool(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(true)))
}

fn ledger_path_from(ledger_sources: &[Value]) -> Option<String> {
    ledger_sources
        .iter()
        .find(|s| jbool(s.get("used")) && jbool(s.get("exists")))
        .and_then(|s| s.get("path").and_then(|p| p.as_str()))
        .map(|p| p.to_string())
}

fn load_json_file(path: Option<String>) -> Value {
    let path = match path {
        Some(p) if !p.is_empty() => p,
        _ => return serde_json::json!({}),
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => v,
            _ => serde_json::json!({}),
        },
        Err(_) => serde_json::json!({}),
    }
}

/// The daemon's run-log stats by basename (stat = I/O): `size` and
/// `mtime` for every `.log` file of the runs directory.
fn daemon_run_stats(options: &Options) -> std::collections::HashMap<String, Value> {
    let mut runs_dir = options.logs_dir.clone();
    if runs_dir.is_empty() {
        let dd = if !options.daemon_dir.is_empty() {
            Some(options.daemon_dir.clone())
        } else {
            find_daemon_home(options)
        };
        if let Some(dd) = dd {
            runs_dir = join(&join(&dd, "logs"), "runs");
        }
    }
    let mut stats: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    if !runs_dir.is_empty() && std::path::Path::new(&runs_dir).is_dir() {
        if let Ok(rd) = std::fs::read_dir(&runs_dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if !name.ends_with(".log") {
                    continue;
                }
                if let Ok(md) = e.metadata() {
                    let mtime = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    stats.insert(name, serde_json::json!({"size": md.len(), "mtime": mtime}));
                }
            }
        }
    }
    stats
}

/// Attach transcripts/{size,mtime} info by basename (stat = I/O).
fn enrich_run_log_stats(payload: &mut Value, stats: &std::collections::HashMap<String, Value>) {
    if stats.is_empty() {
        return;
    }
    let o = match payload.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    for key in ["recent_runs", "in_flight"] {
        if let Some(arr) = o.get_mut(key).and_then(|v| v.as_array_mut()) {
            for run in arr.iter_mut() {
                let log = run.get("log").and_then(|v| v.as_str()).unwrap_or("");
                let base = basename_of(log);
                if let Some(st) = stats.get(&base) {
                    let ro = run.as_object_mut().unwrap();
                    if let Some(size) = st.get("size") {
                        ro.insert("log_size".into(), size.clone());
                    }
                    if let Some(mtime) = st.get("mtime").and_then(|v| v.as_f64()) {
                        ro.insert(
                            "log_mtime_iso".into(),
                            lifecycle::iso(Some(mtime))
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                    }
                }
            }
        }
    }
}

/// Attach each finished run's snapshot status (issue #117): how ready
/// the run's archived snapshot is, from the store mirror (its presence
/// and the ingest stamp) and — when the daemon's runs dir answered — a
/// direct size comparison, the freshest of the two truths. A live run
/// streams its transcript, so it carries no snapshot key at all; a run
/// whose mirror never landed reads `unavailable`; a mirror still
/// landing (or unknowable — the guess can only ever withhold) reads
/// `pending`; fully landed reads `complete`.
fn enrich_run_snapshots(payload: &mut Value, stats: &std::collections::HashMap<String, Value>) {
    let home = spiral_home().to_string_lossy().to_string();
    let mirror_dir = join(&home, "logs/runs");
    let stamps = load_json_file(Some(join(&home, "cursors/run_logs.json")));
    let o = match payload.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    if let Some(arr) = o.get_mut("recent_runs").and_then(|v| v.as_array_mut()) {
        for run in arr.iter_mut() {
            let in_flight = run
                .get("in_flight")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let finished = [
                run.get("status"),
                run.get("finished_iso"),
                run.get("flagged"),
            ]
            .iter()
            .any(|v| {
                v.and_then(|v| v.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
            });
            if in_flight || !finished {
                continue;
            }
            let name = basename_of(run.get("log").and_then(|v| v.as_str()).unwrap_or(""));
            let mirror = join(&mirror_dir, &name);
            if !std::path::Path::new(&mirror).is_file() {
                if let Some(ro) = run.as_object_mut() {
                    ro.insert("snapshot".into(), Value::String("unavailable".into()));
                }
                continue;
            }
            let mirror_len = std::fs::metadata(&mirror).map(|m| m.len()).unwrap_or(0);
            // The freshest truth is the daemon file itself; the stamp is
            // the fallback (the daemon dir may have rotated away).
            let consumed = {
                let direct = stats
                    .get(&name)
                    .and_then(|s| s.get("size"))
                    .and_then(|v| v.as_u64())
                    .map(|source| mirror_len >= source);
                let stamped = (|| {
                    let entry = stamps.get(&name)?;
                    let landed = entry.get("bytes").and_then(|v| v.as_u64())?;
                    let source = entry.get("source_bytes").and_then(|v| v.as_u64())?;
                    Some(landed >= source && mirror_len == landed)
                })();
                direct.or(stamped)
            };
            let status = spiral_core::run_summary::snapshot_status(
                true,
                spiral_core::run_summary::Snapshot {
                    present: true,
                    consumed,
                },
            );
            if let (Some(ro), Some(status)) = (run.as_object_mut(), status) {
                ro.insert("snapshot".into(), Value::String(status.as_str().into()));
            }
        }
    }
}

/// Read every source on disk and build the lifecycle payload (server layer:
/// all I/O happens here; the pure core only sees data).
pub fn collect_payload(options: &Options) -> Value {
    let now = system_now_f64();
    let (log_paths, ledger_sources) = discover_sources(options);
    let texts: Vec<String> = log_paths
        .iter()
        .map(|p| read_text_tail(p, READ_TAIL_BYTES))
        .collect();
    let ledger_data = load_json_file(ledger_path_from(&ledger_sources));
    let mut payload = lifecycle::build_lifecycle(
        &texts,
        if ledger_data.is_object() {
            Some(&ledger_data)
        } else {
            None
        },
        Some(now),
        Some(Value::Array(ledger_sources)),
        lifecycle::DEFAULT_TAIL,
    );
    if let Some(o) = payload.as_object_mut() {
        o.insert(
            "log_paths".into(),
            Value::Array(log_paths.iter().map(|p| serde_json::json!(p)).collect()),
        );
    }
    let stats = daemon_run_stats(options);
    enrich_run_log_stats(&mut payload, &stats);
    // The finished-run gate (issue #117): a live run has no snapshot key;
    // a finished one says pending / complete / unavailable.
    enrich_run_snapshots(&mut payload, &stats);
    // Issue #93: the delivery-quality rows (the verify-deliveries sweep's
    // spans) surface here — one row per shipped issue, plus the fleet
    // summary.
    if let Ok(store) = TraceStore::open(spiral_home()) {
        let mut spans = Vec::new();
        if let Ok(items) = store.list_items() {
            for item in items {
                spans.extend(store.read_item(&item).spans);
            }
        }
        let rows = spiral_core::delivery::delivery_quality_rows(&spans);
        if let Some(o) = payload.as_object_mut() {
            o.insert(
                "delivery_quality".into(),
                json!({"rows": rows, "summary": spiral_core::delivery::delivery_quality_summary(&rows)}),
            );
        }
    }
    payload
}

// --------------------------------------------------------------------------
// HTTP surface
// --------------------------------------------------------------------------

static FAVICON_BYTES: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

/// favicon candidates: env override, then the repo layout (build-time
/// manifest dir — the binary may run from any cwd), then cwd-relative.
fn favicon_candidates() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(v) = std::env::var("AGENT_DASHBOARD_FAVICON") {
        if !v.is_empty() {
            out.push(v);
        }
    }
    let manifest = env!("CARGO_MANIFEST_DIR"); // .../repo/rust/crates/spiral-cli
    let repo = parent_of(&parent_of(&parent_of(manifest)));
    out.push(join(&repo, "docs/assets/favicon.png"));
    out.push("docs/assets/favicon.png".to_string());
    out
}

/// Cached favicon bytes (empty when the asset is absent — route 404s, never crashes).
pub fn favicon_bytes() -> &'static [u8] {
    FAVICON_BYTES.get_or_init(|| {
        for p in favicon_candidates() {
            if is_file(&p) {
                if let Ok(bytes) = std::fs::read(&p) {
                    return bytes;
                }
            }
        }
        Vec::new()
    })
}

#[derive(Debug, Clone, PartialEq)]
pub enum StartError {
    /// Python-`SystemExit(2)` parity: the binary prints the refusal message
    /// to stderr and exits 2.
    ForeignBind(String),
    /// Python-OSError parity: exit code 1 with the message on stderr.
    OSError(String),
}

/// The in-memory pending-event guard of the retry endpoint (issue #115):
/// the item refs whose retries this server process accepted, each with
/// the wall-clock second it was accepted at. A POST inside
/// [`RETRY_GUARD_WINDOW_S`] of the accepted one is refused with a
/// conflict instead of queueing a duplicate attempt (pitfall:
/// double-submit); every failed request releases its slot, so a failure
/// never leaves a work item stuck with a pending retry (pitfall: the
/// stuck disabled state). The guard is server-process memory — a restart
/// forgets it, which is safe: the slots exist to slow the same process's
/// double submits, not to gate the store.
pub struct RetryGuard {
    slots: Mutex<HashMap<String, f64>>,
}

impl RetryGuard {
    pub fn new() -> RetryGuard {
        RetryGuard {
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// Check-and-reserve in one step (the race-free pair): `Some`
    /// rejects — a slot is pending and frees in that many seconds; `None`
    /// admits — the slot is recorded (or refreshed) under `now`.
    pub fn admit(&self, item: &str, now: f64, window_s: f64) -> Option<f64> {
        let mut slots = self.slots.lock().unwrap();
        if let Some(accepted) = slots.get(item) {
            if now - accepted < window_s {
                return Some((window_s - (now - accepted)).max(1.0));
            }
        }
        slots.insert(item.to_string(), now);
        None
    }

    /// Clear `item`'s slot: after a failed request the retry is
    /// available again immediately (issue #115).
    pub fn release(&self, item: &str) {
        self.slots.lock().unwrap().remove(item);
    }
}

impl Default for RetryGuard {
    fn default() -> Self {
        RetryGuard::new()
    }
}

pub struct AgentDashboard {
    pub listener: TcpListener,
    pub options: Arc<Options>,
    /// The POST routes' pending-event guard (issue #115): the retry
    /// endpoint's double-submit protection.
    pub retry_guard: Arc<RetryGuard>,
}

impl AgentDashboard {
    /// Binds (bind, port) after refusing foreign binds (exit 2).
    pub fn new(bind: &str, port: i64, options: Options) -> Result<AgentDashboard, StartError> {
        let bind =
            resolve_bind_result(bind).map_err(|_| StartError::ForeignBind(bind.to_string()))?;
        if !(0..=65535).contains(&port) {
            return Err(StartError::OSError(format!(
                "[Errno 24] port {} out of range / not available",
                port
            )));
        }
        let mut bound_opts = options.clone(); // Python: self.options = dict(options)
        bound_opts.bind = bind.clone();
        let listener = TcpListener::bind((bind.as_str(), port as u16))
            .map_err(|e| StartError::OSError(format!("{}", e)))?;
        Ok(AgentDashboard {
            listener,
            options: Arc::new(bound_opts),
            retry_guard: Arc::new(RetryGuard::new()),
        })
    }

    pub fn local_port(&self) -> u16 {
        self.listener.local_addr().map(|a| a.port()).unwrap_or(0)
    }

    pub fn local_host(&self) -> String {
        self.listener
            .local_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_else(|_| "127.0.0.1".to_string())
    }

    /// serve_forever: one detached thread per connection (daemon_threads).
    pub fn serve_forever(&self) {
        for stream in self.listener.incoming() {
            match stream {
                Ok(s) => {
                    let opts = Arc::clone(&self.options);
                    let guard = Arc::clone(&self.retry_guard);
                    std::thread::spawn(move || handle_conn(s, &opts, &guard));
                }
                Err(_) => continue,
            }
        }
    }
}

fn http_date(epoch: f64) -> String {
    // RFC 7231 IMF-fixdate, e.g. Thu, 10 Dec 2026 21:56:00 GMT
    // 1970-01-01 fell on a Thursday; weekday derived from days-since-epoch.
    const WDAYS: [&str; 7] = ["Wed", "Thu", "Fri", "Sat", "Sun", "Mon", "Tue"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = epoch.floor() as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (y, mo, d) = {
        let z2 = days + 719468;
        let era = if z2 >= 0 { z2 } else { z2 - 146096 } / 146097;
        let doe = z2 - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let yy = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let dd = doy - (153 * mp + 2) / 5 + 1;
        let mm = if mp < 10 { mp + 3 } else { mp - 9 };
        (if mm <= 2 { yy + 1 } else { yy }, mm, dd)
    };
    let wday = (days.rem_euclid(7) as usize + 3) % 7; // 1970-01-01 = Thursday (idx 1)
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        WDAYS[wday],
        d,
        MONTHS[(mo - 1) as usize],
        y,
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn send(code: u16, body: &[u8], ctype: &str) -> Vec<u8> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Content Too Large",
        422 => "Unprocessable Entity",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.0 {} {}\r\nServer: {}\r\nDate: {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\r\n",
        code,
        reason,
        SERVER_VERSION,
        http_date(system_now_f64()),
        ctype,
        body.len()
    );
    let mut out = head.into_bytes();
    out.extend_from_slice(body);
    out
}

fn payload_error(now: f64, err: &str) -> Value {
    serde_json::json!({
        "generated_ts": lifecycle::iso(Some(now)),
        "in_flight": [],
        "assignments": {},
        "queue": [],
        "queue_drops": [],
        "recent_runs": [],
        "stream": {
            "health": "no-data", "last_open": null,
            "last_error": null, "gap_s": null,
        },
        "daemon": null,
        "ledger_stats": {},
        "ledger_sources": [],
        "log_sources": [],
        "parse_errors": -1,
        "error": err.chars().take(200).collect::<String>(),
    })
}

/// One parsed request line: the method, the raw request target (path
/// with any `?query` on it; the route splits it), and — for a POST — the
/// body as it arrived after the head (capped; `too_large` when the
/// declared `Content-Length` exceeds [`RETRY_BODY_CAP`], the body unread).
pub struct Request {
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
    pub too_large: bool,
}

/// Read the request head (request line + headers) plus a POST's body
/// per its `Content-Length`. Missing/oversized bodies surface in
/// [`Request`]; a GET never reads a body (parity with the previous
/// head-only reader).
fn parse_request(stream: &mut TcpStream) -> Option<Request> {
    let mut buf = [0u8; 8192];
    let mut head = Vec::new();
    loop {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        head.extend_from_slice(&buf[..n]);
        if find_subslice(&head, b"\r\n\r\n").is_some() {
            break;
        }
        if head.len() > 16 * 1024 {
            break;
        }
    }
    let head_end = find_subslice(&head, b"\r\n\r\n")
        .map(|pos| pos + 4)
        .unwrap_or(head.len());
    let text = String::from_utf8_lossy(&head[..head_end]);
    let line_end = text.find("\r\n").unwrap_or(text.len());
    let mut parts = text[..line_end].split_whitespace();
    let method = parts.next()?.to_string();
    let raw_path = parts.next()?.to_string();
    let mut request = Request {
        method,
        path: raw_path,
        body: Vec::new(),
        too_large: false,
    };
    if request.method == "POST" {
        // The declared body length; a malformed header reads as none.
        let declared = text
            .lines()
            .skip(1)
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        if declared > RETRY_BODY_CAP {
            request.too_large = true;
            return Some(request);
        }
        request.body.extend_from_slice(&head[head_end..]);
        while request.body.len() < declared {
            let n = stream.read(&mut buf).ok()?;
            if n == 0 {
                break; // the client stopped early — the body is what it sent
            }
            request.body.extend_from_slice(&buf[..n]);
        }
        request.body.truncate(declared);
    }
    Some(request)
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// GET /api/lifecycle — never crash the server on bad data.
fn api_lifecycle(options: &Options) -> Vec<u8> {
    let now = system_now_f64();
    let payload = match std::panic::catch_unwind(|| collect_payload(options)) {
        Ok(p) => p,
        Err(_) => payload_error(now, "RuntimeError: payload build panicked"),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// GET /api/workitems (ADR-0001 F4) — never crash the server on bad data.
fn api_workitems(options: &Options) -> Vec<u8> {
    let home = options.home.clone();
    let payload = match std::panic::catch_unwind(|| workitems_payload(&home)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "items": [],
            "parse_errors": 0,
            "error": "RuntimeError: workitems build panicked",
        }),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// Read every work item out of the trace store and fold its spans into an
/// [`ItemView`] (ADR-0001 F4). Server layer: all I/O here; the fold is the
/// pure `spiral-core::state::fold`. Response:
/// `{"items": [...], "parse_errors": N}` — newer `last_ts` first, items
/// without a `last_ts` last, ties by `item` for a stable order.
pub fn workitems_payload(home: &str) -> Value {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    let on_error = |message: String| {
        serde_json::json!({
            "items": [],
            "parse_errors": 0,
            "error": message.chars().take(200).collect::<String>(),
        })
    };
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => return on_error(format!("trace store: {e}")),
    };
    let list = match store.list_items() {
        Ok(list) => list,
        Err(e) => return on_error(format!("trace store listing: {e}")),
    };
    /// Chronological sort key of a span timestamp — the tuple
    /// [`spiral_core::span::ts_key`] returns (an alias for bookkeeping).
    type TsKey = (u64, u64, u64, u64, u64, u64, u64);
    let mut parse_errors: usize = 0;
    let mut rows: Vec<(Option<TsKey>, String, Value)> = Vec::new();
    for item in list {
        let trace = store.read_item(&item);
        parse_errors += trace.parse_errors;
        let mut view: ItemView = state::fold(&trace.spans);
        if view.item.is_none() {
            view.item = Some(item); // the store file's item ref is authoritative
        }
        // The pipeline-board card context (issue #103): run count,
        // latest run status and the last finished run's outcome —
        // additive keys on the folded view.
        let latest = latest_run_status(&trace.spans);
        let mut last_outcome: Option<Outcome> = None;
        let mut last_finished: Option<TsKey> = None;
        for card in scorecards(&trace.spans) {
            if card.outcome == Outcome::InFlight {
                continue;
            }
            let finished = card.finished_ts.as_deref().and_then(ts_key);
            let newer = match last_finished {
                None => true,
                Some(prev) => match finished {
                    Some(key) => key >= prev,
                    None => false,
                },
            };
            if newer {
                last_finished = finished;
                last_outcome = Some(card.outcome);
            }
        }
        let label = view
            .item
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let mut row = serde_json::to_value(&view).unwrap_or_default();
        if let Some(obj) = row.as_object_mut() {
            obj.insert("run_count".into(), serde_json::json!(view.runs.len()));
            obj.insert(
                "latest_run_status".into(),
                latest
                    .map(|(_, status)| serde_json::to_value(status).unwrap_or_default())
                    .unwrap_or(Value::Null),
            );
            obj.insert(
                "last_outcome".into(),
                last_outcome
                    .map(|outcome| serde_json::to_value(outcome).unwrap_or_default())
                    .unwrap_or(Value::Null),
            );
            // The retry button's state (issue #115): the pure fold of the
            // same spans — whether a retry is allowed right now, why not,
            // and the pending/attempt linkage of a submitted retry.
            let retry = spiral_core::retry::status(&trace.spans);
            obj.insert(
                "retry".into(),
                serde_json::to_value(retry).unwrap_or(Value::Null),
            );
        }
        rows.push((view.last_ts.as_deref().and_then(ts_key), label, row));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let items: Vec<Value> = rows.into_iter().map(|(_, _, view)| view).collect();
    serde_json::json!({
        "items": items,
        "parse_errors": parse_errors,
    })
}

/// GET /api/scorecards (ADR-0001 F7, issue #17) — never crash the server
/// on bad data.
fn api_scorecards(options: &Options) -> Vec<u8> {
    let home = options.home.clone();
    let payload = match std::panic::catch_unwind(|| scorecards_payload(&home)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "scorecards": [],
            "error": "RuntimeError: scorecards build panicked",
        }),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// GET /api/experiments (ADR-0001 D8 H3, issue #38) — never crash the
/// server on bad data; the list `spiral experiment list` prints.
fn api_experiments(options: &Options) -> Vec<u8> {
    let home = options.home.clone();
    let payload = match std::panic::catch_unwind(|| crate::experiment::experiments_payload(&home)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "experiments": [],
            "error": "RuntimeError: experiments build panicked",
        }),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// Read every work item out of the trace store, score it and return the
/// finished runs' scorecards (ADR-0001 F7): `{"scorecards": [...]}`,
/// newest `finished_ts` first (ties by item, then run), at most 100 —
/// exactly the spec shape, no extra keys.
pub fn scorecards_payload(home: &str) -> Value {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    let on_error = |message: String| {
        serde_json::json!({
            "scorecards": [],
            "error": message.chars().take(200).collect::<String>(),
        })
    };
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => return on_error(format!("trace store: {e}")),
    };
    let list = match store.list_items() {
        Ok(list) => list,
        Err(e) => return on_error(format!("trace store listing: {e}")),
    };
    /// Chronological sort key of a span timestamp (an alias for
    /// bookkeeping here).
    type TsKey = (u64, u64, u64, u64, u64, u64, u64);
    let mut rows: Vec<(Option<TsKey>, String, u64, Scorecard)> = Vec::new();
    for item in list {
        let trace = store.read_item(&item);
        for mut card in scorecards(&trace.spans) {
            if card.outcome == Outcome::InFlight {
                continue; // finished runs only (ADR-0001 F7)
            }
            if card.item.is_none() {
                card.item = Some(item.clone());
            }
            let label = card
                .item
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default();
            rows.push((
                card.finished_ts.as_deref().and_then(ts_key),
                label,
                card.run,
                card,
            ));
        }
    }
    // Newest finish first; ties by item, then run, for a stable order.
    rows.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
    });
    let scorecard_list: Vec<Value> = rows
        .into_iter()
        .take(100)
        .map(|(_, _, _, card)| serde_json::to_value(&card).unwrap_or_default())
        .collect();
    serde_json::json!({
        "scorecards": scorecard_list,
    })
}

/// GET /api/metrics (ADR-0001 D8.2, issue #36) — never crash the server
/// on bad data. The optional `?last=<n>` narrows the window to the n
/// items that finished most recently; an unreadable or last value
/// outside the store means the whole fleet, exactly as the spec's
/// `{"metrics": {...}, "by_factory": [...], "by_source": [...]}` numbers
/// need it. The source dimension is the intake attribution of issue
/// #106.
fn api_metrics(options: &Options, query: &str) -> Vec<u8> {
    let last = parse_last(query);
    let home = options.home.clone();
    let payload = match std::panic::catch_unwind(|| metrics_payload(&home, last, true)) {
        Ok(Ok(payload)) => payload,
        Ok(Err(e)) => serde_json::json!({
            "metrics": Value::Null,
            "by_factory": [],
            "by_source": [],
            "error": e.chars().take(200).collect::<String>(),
        }),
        Err(_) => serde_json::json!({
            "metrics": Value::Null,
            "by_factory": [],
            "by_source": [],
            "error": "RuntimeError: metrics build panicked",
        }),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The `last` parameter of the metrics query string: the value of
/// `last=<n>`, parsed; anything unreadable (absent, non-numeric, zero
/// items) is no window — the whole fleet metrics.
fn parse_last(query: &str) -> Option<usize> {
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("last="))
        .and_then(|value| value.parse::<usize>().ok())
}

/// GET /api/hooks (issue #108) — never crash the server on bad data.
/// The optional `?fresh_s=<seconds>` is the delivery-freshness window;
/// anything unreadable is the default. The payload carries no secret
/// material of any kind — `spiral_core::hooks::RepoReadiness` has no
/// secret field, only the boolean.
fn api_hooks(options: &Options, query: &str) -> Vec<u8> {
    let home = options.home.clone();
    let fresh_s = parse_fresh_s(query).unwrap_or(spiral_core::hooks::DEFAULT_DELIVERY_FRESH_S);
    let payload = match std::panic::catch_unwind(|| hooks_payload(&home, fresh_s)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "hooks": {"schema": 0, "fresh_window_s": 0.0, "repos": []},
            "error": "RuntimeError: hooks build panicked",
        }),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The `fresh_s` parameter of the hooks query string: the value of
/// `fresh_s=<n>`, parsed as a finite, non-negative float; anything
/// unreadable is the default window.
fn parse_fresh_s(query: &str) -> Option<f64> {
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("fresh_s="))
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
}

/// The hook ledger's readiness projection (issue #108):
/// `{"hooks": {"schema": N, "fresh_window_s": X, "repos": [...]}}` —
/// the same shape `spiral hooks status` prints, one row per managed
/// repository in ledger order, with hook-exists, secret-configured (a
/// boolean) and last-delivery freshness. A missing ledger is an empty
/// projection; no secret, ciphertext or url travels in this payload.
pub fn hooks_payload(home: &str, fresh_s: f64) -> Value {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    let on_error = |message: String| {
        serde_json::json!({
            "hooks": {"schema": 0, "fresh_window_s": fresh_s, "repos": []},
            "error": message.chars().take(200).collect::<String>(),
        })
    };
    let store = match spiral_store::hooks::HookStore::open(&home) {
        Ok(store) => store,
        Err(e) => return on_error(format!("hook ledger: {e}")),
    };
    let ledger = store.read();
    let projection = spiral_core::hooks::readiness(&ledger, system_now_f64(), fresh_s);
    serde_json::json!({ "hooks": projection })
}

/// GET /api/stage_history (issue #103) — stage-scoped run visibility:
/// never crash the server on bad data, like every other route.
fn api_stage_history(options: &Options, query: &str) -> Vec<u8> {
    let home = options.home.clone();
    let payload = match std::panic::catch_unwind(|| stage_history_payload(&home, query)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "stage": Value::Null,
            "runs": [],
            "error": "RuntimeError: stage history build panicked",
        }),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The query string as key/value pairs; a key without `=` carries an
/// empty value. No percent-decoding — the stage and status vocabulary is
/// punctuation-free, and `stageq` values are percent-encoded by the page.
fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (key.to_string(), value.to_string()),
            None => (pair.to_string(), String::new()),
        })
        .collect()
}

fn query_param(params: &[(String, String)], key: &str) -> Option<String> {
    params
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.clone())
}

/// The stage-history query's limits: page bound and chain depth.
const STAGE_HISTORY_LIMIT: usize = 20;
const STAGE_HISTORY_MAX_LIMIT: usize = 200;
const STAGE_HISTORY_MAX_CHAIN: usize = 50;

/// Every stage-scoped run of one stage: reads the trace store live, and
/// answers `{"stage", "status", "filter", "limit", "total",
/// "next_cursor", "parse_errors", "runs"}` — the runs newest first with
/// their predecessor chains. A missing or unreadable `stage` parameter
/// answers with an `error` and no runs; a corrupt cursor restarts page
/// 1 (pagination restarts, never errors).
pub fn stage_history_payload(home: &str, query: &str) -> Value {
    let params = parse_query(query);
    let stage = query_param(&params, "stage").and_then(|s| parse_stage(&s));
    let Some(stage) = stage else {
        return serde_json::json!({
            "stage": Value::Null,
            "runs": [],
            "total": 0,
            "next_cursor": Value::Null,
            "error": "stage parameter is required — one of intake, plan, \
                      build, verify, merge, release, deploy, run, improve",
        });
    };
    let status = query_param(&params, "status")
        .filter(|s| !s.is_empty())
        .map(|s| (s.clone(), RunStatus::parse(&s)));
    let status = match status {
        Some((_, Some(status))) => Some(status),
        Some((text, None)) => {
            return serde_json::json!({
                "stage": stage,
                "runs": [],
                "total": 0,
                "next_cursor": Value::Null,
                "error": format!("unknown status filter {text:?} — one of in_flight, success, failed"),
            })
        }
        None => None,
    };
    let limit = query_param(&params, "limit")
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|l| *l > 0)
        .unwrap_or(STAGE_HISTORY_LIMIT)
        .min(STAGE_HISTORY_MAX_LIMIT);
    let chain_depth = query_param(&params, "chain_depth")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(CHAIN_DEPTH)
        .min(STAGE_HISTORY_MAX_CHAIN);
    let cursor = query_param(&params, "cursor").filter(|c| !c.is_empty());
    let filter = query_param(&params, "filter");

    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    let on_error = |message: String| {
        serde_json::json!({
            "stage": stage,
            "runs": [],
            "total": 0,
            "next_cursor": Value::Null,
            "error": message.chars().take(200).collect::<String>(),
        })
    };
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => return on_error(format!("trace store: {e}")),
    };
    match stage_store::stage_history(
        &store,
        stage,
        status,
        filter.as_deref(),
        cursor.as_deref(),
        limit,
        chain_depth,
    ) {
        Ok(page) => serde_json::json!({
            "stage": serde_json::to_value(page.stage).unwrap_or_default(),
            "status": page
                .status_filter
                .map(|s| serde_json::to_value(s).unwrap_or_default())
                .unwrap_or(Value::Null),
            "filter": page.query,
            "limit": page.limit,
            "total": page.total,
            "next_cursor": page.next_cursor,
            "parse_errors": page.parse_errors,
            "runs": page.runs,
        }),
        Err(e) => on_error(format!("trace store listing: {e}")),
    }
}

// -------------------------------------------------------- retry API (#115)

/// The work item a POST path names (`/api/runs/{item}/retry`, and the
/// issue's `/api/v1/runs/{item}/retry` spelling), percent-decoded; `None`
/// for any other POST path.
fn retry_item(path: &str) -> Option<String> {
    let rest = path
        .strip_prefix("/api/v1/runs/")
        .or_else(|| path.strip_prefix("/api/runs/"))?;
    let encoded = rest.strip_suffix("/retry")?;
    (!encoded.is_empty()).then(|| percent_decode(encoded))
}

/// Percent-decode a request-target fragment (the dashboard sends the item
/// ref encoded: `owner%2Frepo%23115`). Invalid escapes keep their text —
/// the item parser rejects the mess with 400.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' if at + 2 < bytes.len() => {
                let hi = (bytes[at + 1] as char).to_digit(16);
                let lo = (bytes[at + 2] as char).to_digit(16);
                match (hi, lo) {
                    (Some(hi), Some(lo)) => {
                        out.push((hi * 16 + lo) as u8);
                        at += 3;
                    }
                    _ => {
                        out.push(bytes[at]);
                        at += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The retry endpoint of issue #115: `POST /api/runs/{item}/retry` re-queues
/// a failed run. The checks are the pure `spiral_core::retry::plan` — the
/// item must be failed, no run of it may be in flight, and the failed
/// run's root `run_started` span must still be on file. The effect is the
/// `retry_initiated` span appended to the store, linked to the same work
/// item (every span of the failed attempt stays readable in place); the
/// state fold reads it back as a re-queue, so the next reactor pass
/// schedules the item. The double-submit guard is process memory with a
/// TTL ([`RETRY_GUARD_WINDOW_S`]); every refused request releases its
/// slot, so a failure never leaves the button permanently stuck.
///
/// Body: empty, or one JSON object — an object's string `note` rides the
/// span's attrs, anything else is refused. Responses are one JSON object
/// with `ok` (accepted) or `error` + `message` (refused):
/// 200 accepted, 400 bad item/body, 409 not failed / in flight / pending,
/// 413 oversized body, 422 root event missing, 500 the store failed.
fn api_retry(options: &Options, guard: &RetryGuard, item_text: &str, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    // Body shape: a JSON object at most; an oversized one is refused
    // unread, an unparsable one refused before any effect.
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the retry endpoint's size cap"}),
        );
    }
    let note = if request.body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(Value::Object(map)) => map
                .get("note")
                .and_then(Value::as_str)
                .filter(|note| !note.trim().is_empty())
                .map(|note| note.trim().chars().take(200).collect::<String>()),
            Ok(_) => None,
            Err(_) => {
                return json(
                    400,
                    serde_json::json!({"error": "bad_body",
                        "message": "the retry body must be empty or one JSON object"}),
                )
            }
        }
    };
    // The item ref in canonical spelling governs (the same text decodes
    // to one store item, whatever the request spelled).
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        Err(e) => {
            return json(
                400,
                serde_json::json!({"error": "bad_item", "message": format!("{item_text}: {e}")}),
            )
        }
    };
    let key = item.to_string();
    // Double-submit guard (the TTL window): a second POST inside the
    // window of an accepted one stops here.
    let now = system_now_f64();
    if let Some(wait_s) = guard.admit(&key, now, RETRY_GUARD_WINDOW_S) {
        return json(
            409,
            serde_json::json!({"error": "pending_retry",
                "message": "a retry of this work item was already accepted — wait for its re-queue to be picked up",
                "retry_in_s": wait_s.round()}),
        );
    }
    let refused = |code: u16, value: Value| {
        guard.release(&key);
        json(code, value)
    };
    let home = if options.home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(&options.home)
    };
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return refused(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
            )
        }
    };
    let trace = store.read_item(&item);
    match spiral_core::retry::plan(&trace.spans) {
        Ok(plan) => {
            // The restart signal: one new span, linked to the same work
            // item — the failed run's spans are never rewritten.
            let mut attrs = serde_json::Map::new();
            attrs.insert(
                spiral_core::retry::OF_RUN_ATTR.into(),
                serde_json::json!(plan.of_run),
            );
            if let Some(failed_ts) = plan.failed_ts {
                attrs.insert("failed_ts".into(), serde_json::json!(failed_ts));
            }
            if let Some(note) = &note {
                attrs.insert("note".into(), serde_json::json!(note));
            }
            let span = Span::new(
                span_id("spiral", &format!("retry:{key}:{}:{now}", plan.of_run)),
                lifecycle::iso(Some(now)).unwrap_or_else(|| now.to_string()),
                Some(item.clone()),
                None,
                Stage::Run,
                spiral_core::retry::RETRY_KIND,
                "spiral",
                "unknown",
                attrs,
            );
            match store.append(&span) {
                Ok(_) => json(
                    200,
                    serde_json::json!({"ok": true, "item": key,
                        "of_run": plan.of_run, "span": span.id,
                        "state": "queued"}),
                ),
                Err(e) => refused(
                    500,
                    serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                ),
            }
        }
        Err(rejection) => {
            let (code, value) = match &rejection {
                // A live attempt or a non-failed item: the request fights
                // with reality — conflict.
                Rejection::AttemptInFlight { .. } | Rejection::NotFailed { .. } => (
                    409,
                    serde_json::json!({"error": rejection.code(),
                        "message": rejection.message()}),
                ),
                // The source event of the failed run is gone: the retry
                // would fail silently, and the API says how.
                Rejection::RootMissing { .. } => (
                    422,
                    serde_json::json!({"error": rejection.code(),
                        "message": rejection.message()}),
                ),
            };
            refused(code, value)
        }
    }
}

fn handle_conn(mut stream: TcpStream, options: &Options, retry_guard: &RetryGuard) {
    let Some(request) = parse_request(&mut stream) else {
        return;
    };
    // The path routes, the query string parameterises (`/api/metrics`,
    // issue #36); every other route ignores it as before.
    let (path, query) = match request.path.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (request.path.clone(), String::new()),
    };
    let resp = if request.method == "POST" {
        // The write routes (issue #115): the retry of a failed run. Any
        // other POST is Python-parity 501.
        match retry_item(&path) {
            Some(item) => api_retry(options, retry_guard, &item, &request),
            None => send(
                501,
                b"{\"error\": \"unsupported method\"}",
                "application/json; charset=utf-8",
            ),
        }
    } else if request.method != "GET" {
        // Python's BaseHTTPRequestHandler: unsupported method -> 501
        send(
            501,
            b"{\"error\": \"unsupported method\"}",
            "application/json; charset=utf-8",
        )
    } else if path == "/" || path == "/index.html" {
        send(
            200,
            crate::page::PAGE.as_bytes(),
            "text/html; charset=utf-8",
        )
    } else if path == "/favicon.png" || path == "/favicon.ico" {
        let body = favicon_bytes();
        if !body.is_empty() {
            send(200, body, "image/png")
        } else {
            send(404, b"favicon not found", "text/plain; charset=utf-8")
        }
    } else if path == "/api/lifecycle" {
        api_lifecycle(options)
    } else if path == "/api/workitems" {
        api_workitems(options)
    } else if path == "/api/scorecards" {
        api_scorecards(options)
    } else if path == "/api/experiments" {
        api_experiments(options)
    } else if path == "/api/metrics" {
        api_metrics(options, &query)
    } else if path == "/api/stage_history" {
        api_stage_history(options, &query)
    } else if path == "/api/hooks" {
        api_hooks(options, &query)
    } else {
        send(
            404,
            b"{\"error\":\"not_found\"}",
            "application/json; charset=utf-8",
        )
    };
    let _ = stream.write_all(&resp);
    let _ = stream.flush();
}
