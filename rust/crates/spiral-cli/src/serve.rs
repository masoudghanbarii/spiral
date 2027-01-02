//! spiral_cli::serve - thin loopback HTTP server (all I/O lives here).
//!
//! CLI/env options plumbing, loopback-only binding (foreign binds refuse
//! with exit 2), source discovery + tail reads, the GET routes
//! (`/`, `/favicon.png`, `/api/lifecycle`, `/api/workitems`,
//! `/api/scorecards`, `/api/metrics`, `/api/experiments`,
//! `/api/stage_history`, `/api/hooks`, `/api/notifications`,
//! `/api/dora`,
//! `/api/integrations`, `/metrics`), and the write routes of
//! issues #115, #141 and #1595: `POST /api/runs/{item}/retry` (the
//! `/api/v1/runs/{item}/retry` spelling of the issue is an alias) -
//! re-queues a failed run, `POST /api/runs/{item}/force-start`
//! (the alias spelling likewise) - queues a manual run of an invokable
//! item past the pre-analysis gates, guarded against double
//! submissions by an in-memory pending-event
//! set, and `POST /api/runs/{item}/rename`
//! (the alias spelling likewise) - appends the owner-side `title_renamed`
//! span the fleet view's inline title editor (issue #1595) writes
//! through, under the same optimistic lock every JSON API mutation
//! carries. The pure logic lives in
//! `spiral-core::lifecycle`, `spiral-core::state`,
//! `spiral-core::scorecard`, `spiral-core::metrics`,
//! `spiral-core::stage_history`, `spiral-core::retry` and
//! `spiral-core::force_start` (ADR-0001 D2).
//! Written for issue #7 as
//! the port of the original Python dashboard that issue #56 removed
//! once this server took over.

use crate::client_bundle;
use crate::client_bundle::ClientState;
use crate::dora::dora_payload;
use crate::failure_log::{self, FailureMetadata};
use crate::metrics::metrics_payload;
use crate::observe;
use serde_json::json;
use serde_json::Value;
use spiral_core::action_catalog::{ActionCatalog, CATALOG_SCHEMA};
use spiral_core::authz::{
    collect_resources, collect_scopes, scopes_allow, strip_provenance, websocket_accept,
    ws_parse_frame, ws_text_frame, Credential, FIELD_SCOPE,
};
use spiral_core::branch_status::BranchStatus;
use spiral_core::credential_session::{
    format_rfc3339_utc_secs, parse_bearer, parse_rfc3339_utc_secs, seal_digest, session_cookie_set,
    session_token_eq, BearerForm, CredentialStore, SessionManager, SessionToken, TokenRejection,
    MAX_TTL_SECONDS,
};
use spiral_core::display;
use spiral_core::factory::MergeGateMode;
use spiral_core::lifecycle;
use spiral_core::merge_gate;
use spiral_core::operations::{
    AdapterFn, AdapterTable, OperationClass, OperationError, OperationRegistry, OperationState,
};
use spiral_core::owners::{Account as OwnerAccount, AccountDirectory as OwnerAccountDirectory};
use spiral_core::pipeline::{live_loops, PipelineDefinition};
use spiral_core::retry::Rejection;
use spiral_core::run_control::ControlAction;
use spiral_core::run_events::{
    Acquired, DrainOutcome, RunEventHub, RunEventPipeline, RunStreamWriter, Transport,
    EVENT_HEALTH_TICKS, EVENT_WATCH_POLL_MS, KIND_HEALTH, KIND_RESYNC, KIND_SPAN, KIND_STATE,
    KIND_WORKTREE,
};
use spiral_core::runner::RUN_WORKTREE_KIND;
use spiral_core::scheduler::{self as scheduler, SchedItem, SchedulingConfig};
use spiral_core::scorecard::{scorecards, Outcome, Scorecard};
use spiral_core::span::{span_id, ts_key, ItemRef, Span, Stage};
use spiral_core::stage_history::{latest_run_status, parse_stage, RunStatus, CHAIN_DEPTH};
use spiral_core::state::{self, ItemState, ItemView};
use spiral_core::sync_plan::{SyncAttemptId, SyncPlanError};
use spiral_core::task_chat::{
    action_verb, bind, binding_mode, classify_action, derived_request_id, intake_request,
    message_entry_id, message_span, observe_reply, raise_class, request_entry_id, revalidate,
    Intake, LifecycleClass, PendingQuestion, Policy, RequestStatus, RunBinding, ATTR_BOUND_RUN,
    ATTR_CLASS, ATTR_REQUEST_ID,
};
use spiral_core::trigger_engine::{EventKind, TriggerAction, TriggerRule};
use spiral_exec::approval_gate::{epoch_now, GateDecision, GateManager, GatePrompt};
use spiral_exec::dispatcher::RunDispatcher;
use spiral_store::alias_store::{AliasSetOutcome, AliasStore};
use spiral_store::audit::{self, RemovalError};
use spiral_store::chat_store::{AppendStatus, ChatEntry, ChatState, ChatStore, ChatStoreError};
use spiral_store::credentials::KeySource;
use spiral_store::credentials_secure::{migrate_legacy_api_credentials, SecureCredentialStore};
use spiral_store::journal_fault;
use spiral_store::pipeline_store;
use spiral_store::run_logs;
use spiral_store::run_registry::{RunRegistry, RunState};
use spiral_store::session_cache::SessionCache;
use spiral_store::stage_history as stage_store;
use spiral_store::sync_plan::new_sync_attempt_id;
use spiral_store::trace::{expand_tilde, spiral_home, TraceStore, TraceStoreReader};
use spiral_store::trigger_state;
use spiral_store::user_state::{UpsertOutcome, UserStateError, UserStateStore};

use crate::batch;
use crate::pr;
use spiral_core::run_lifecycle::{self, Slot};
use spiral_exec::github::GhCli;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Once};
use std::time::Duration;

pub const DEFAULT_PORT: i64 = 8321;
pub const LOOPBACK_HOSTS: [&str; 4] = ["", "127.0.0.1", "localhost", "::ffff:127.0.0.1"];
pub const READ_TAIL_BYTES: u64 = 2 * 1024 * 1024; // per-source read cap (logs rotate at 5 MiB)
pub const SERVER_VERSION: &str = "agent-dashboard/1.0";

/// The embedded client table (issue #1644): the dashboard page is the
/// bundled client, represented as a const table for the packager and
/// verifier. The favicon stays a runtime-read asset, excluded from the
/// embedded client.
pub const EMBEDDED_CLIENT_FILES: &[(&str, &[u8])] = &[("index.html", crate::page::PAGE.as_bytes())];

/// Resolve the client state (issue #1644): embedded manifest+files →
/// legacy → supplied dir → unavailable.
pub fn client_state(options: &Options) -> ClientState {
    if !EMBEDDED_CLIENT_FILES.is_empty() {
        return match client_bundle::manifest_from_table(EMBEDDED_CLIENT_FILES) {
            Ok(entries) => ClientState::Verified {
                version: client_bundle::version_stamp(&entries),
                files: entries,
            },
            Err(problem) => ClientState::Unavailable { reason: problem },
        };
    }
    let dir = options.client_dir.trim();
    if !dir.is_empty() {
        return match client_bundle::load_supplied(dir) {
            Ok(state) => state,
            Err(reason) => ClientState::Unavailable { reason },
        };
    }
    ClientState::Unavailable {
        reason: "no client available".to_string(),
    }
}

/// The per-read socket deadline of one connection's request phase
/// (issue #255's serving hardening): a client that opens a socket and
/// then never speaks - or dribbles the request in byte at a time -
/// releases the thread's window to this deadline instead of pinning it
/// forever. Cleared once `parse_request` has the request on hand:
/// the stream route's WebSocket takes the socket over for its own
/// long-lived session and must stay unbounded, and the JSON handlers
/// never read the socket again (their answer is one bounded write).
pub const CONN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

// -------------------------------------------------------------- retry (#115)

/// The double-submit guard window of the retry endpoint (issue #115): a
/// work item's accepted retry keeps its pending slot this long, and a
/// second POST inside the window is refused with a conflict instead of
/// queueing a duplicate attempt.
pub const RETRY_GUARD_WINDOW_S: f64 = 300.0;
/// The POST-body cap of the retry endpoint (a note, at most - anything
/// larger is refused without reading it).
pub const RETRY_BODY_CAP: usize = 64 * 1024;

/// The janitor tick (issue #176): how often the server's in-memory
/// run-slot retention fires. The interval is unconditional - it exists
/// precisely so pruning never depends on a count or a single signal.
pub const SLOT_PRUNE_INTERVAL_S: std::time::Duration = std::time::Duration::from_secs(60);

// -------------------------------------------------------- force-start (#141)

/// The double-submit guard window of the manual-run endpoint (issue
/// #141): a work item's accepted force-start keeps its pending slot
/// this long and a second POST inside the window is refused with a
/// conflict instead of queueing a duplicate attempt - the process-
/// memory belt under the span-level `run_already_pending` check, which
/// holds across restarts and processes.
pub const FORCE_START_GUARD_WINDOW_S: f64 = 300.0;

pub const USAGE: &str = "usage: spiral serve [--port 8321] [--bind 127.0.0.1]\n           [--ledger <path>] [--logs-dir <dir>] [--daemon-log <path>]\n           [--daemon-dir <dir>] [--observability <file>]\n\nlocal loopback lifecycle dashboard for the issue-agent daemon\n--observability <file> points at an observability catalog (issue #209):\nthe fan-out of state-fold events to its webhook destinations plus\nGET /api/integrations and the /metrics exposition; empty defers to\nSPIRAL_OBSERVABILITY_CATALOG, then the cwd observability.toml\n\nusage: spiral ingest [--daemon-dir <dir>]\n\none ingest pass of the daemon log and ledger into the trace store;\nprints the report as one JSON line (read, appended, duplicates, parse_errors)\n\nusage: spiral intake\n\nthe relay intake (ADR-0001 D1, issue #40): subscribe to the smee.io\nrelay of the GitHub webhook, verify every event's signature, run the\ndeduplicate / loop-guard / trusted-author / anti-loop / count-ceiling /\ncooldown / hourly-cap / queue gates and append one span per verdict\n(event_seen, queued, skipped, notify_only, queue_full_drop,\nloop_guard_rejection, unmatched_webhook; the connection lifecycle as\nstream_* spans); exits 2 unless [modes] intake = \"on\", and takes the\nrelay URL and hook secret from [intake] in the spiral home's local.toml\n(neither is ever printed); the capability is off by default\n\nusage: spiral owner add <email> --id <opaque-id> [--name <display-name>]\n           [--type human|bot|service] [--status active|inactive]\n           [--disconnected] [--home <dir>]\n       spiral owner remove <email> [--home <dir>]\n       spiral owner show [--home <dir>]\n\nthe account directory of the owner identity resolution (issue #126): the\naccounts a target's `owner` validates against â one row per account,\nkeyed by the email the factory speaks (the portable spelling; an opaque\ninternal id is never accepted as an owner, by add, export or intake).\n`add` records one account (a duplicate email or id is refused) with its\ntype (default human; only a human may own work), its membership (default\nactive) and its subscription connection (default connected;\n--disconnected records it unconnected); `remove` takes one out by email;\n`show` prints the directory as one JSON line. The directory lives in the\nspiral home's owner_directory/ (--home redirects it); a target whose\nowner is missing, not active, not human or disconnected fails the intake\nwith the named reason â the other targets' events queue unaffected.\nExits 0 on success, 1 on I/O or a held row lock (busy is retryable), 2\non usage or validation failures\n\nusage: spiral outbox dispatch [--root <dir>] [--home <dir>]\n           spiral outbox notify --item <item> --event <event> [--body <text>]\n           [--home <dir>] [--root <dir>]\n       spiral outbox status [--home <dir>]\n       spiral outbox pair --owner <email> --channel <channel>\n           --destination <dest> [--home <dir>]\n       spiral outbox pairings [--home <dir>]\n\nthe owner notification delivery (issue #1594): a durable JSONL outbox\nwith deterministic per-post ids, so a retry, a replay or a restart\nposts exactly once. `dispatch` folds every trace item, enqueues the\nparked/failed ones and (mode `on` only) delivers the pending backlog\nthrough the configured connector - mode `off` records nothing, `shadow`\nrecords the resolved destination and payload without sending, and a\nlater `on` pass delivers the shadow backlog safely. `notify` enqueues\none message explicitly (mode-independent). `status` prints the\npending/sent/dead-letter counts and the per-item delivery history;\n`pair`/`pairings` manage the owner's channel connections. Feishu and\nTelegram are real senders (the webhook URL and the bot token come from\nthe environment, never from factory.toml or any span); iMessage is\nstubbed behind the same transport seam. Exits 0 on success, 1 on\nI/O or store failures, 2 on usage or validation failures\n\nusage: spiral report <issue-number> <phase> [message...]\n\nthe builder's issue comment (issue #41): posts one comment of the\n**Issue agent Â· run N Â· phase** shape with the anti-loop marker; the\nrun id, model, repository and marker come from the environment the\nrunner hands the builder (SPIRAL_RUN_ID / SPIRAL_MODEL / SPIRAL_REPO /\nSPIRAL_MARKER, with the daemon's ISSUE_AGENT_* spellings as fallbacks);\nphase is one of queued, start, progress, warn, summary, done, fail;\nexits 0 on a posted comment, otherwise 2\n\nusage: spiral factory check [--root <dir>]\n\nvalidate factory/factory.toml against factory/invariants.toml under <dir>\n(default: the current directory) and print one JSON line: {\"ok\": true,\n\"version\"} with exit 0, or {\"ok\": false, \"errors\"} with exit 2; a\ndeclared target owner (issue #126) must also resolve against the\naccount directory of the spiral home (active membership, a human\naccount, a connected subscription) â every unresolved target is one\nerror; a target with no owner is never checked\n\nusage: spiral factory export [--root <dir>]\n\nthe factory definition under <dir> (default: the current directory)\nserialised back to factory.toml text on stdout (issue #126): the\nemail-only round-trip â a target's owner serialises as the email the\nfactory carries, never an opaque account id, and an owner-less target\ncarries no owner line; exit 0 with the text, 2 when the definition\ndoes not load\n\nusage: spiral score [--item owner/repo#n]\n\nprint one JSON line per run scorecard (ADR-0001 F7) â for one item with\n--item, or for every item of the trace store; finished scorecards are\nalso recorded as scorecard spans, and running the command again appends\nnothing\n\nusage: spiral stage-index up|down [--home <dir>]\n\nthe stage-context\nmigration of the trace store (issue #103): up creates or refreshes the\nstage_index artifact of the store home (schema declaration + one index\nfile per pipeline stage), down removes the artifact whole â no orphaned\nschema after a rollback; both print one JSON line\n\nusage: spiral stage <move|actions|view> [flags]\n\nthe stage-action catalog (issue #188): move a work item between\nstages (`move --item owner/repo#n --to staged --run R [--from staged]\n[--reason text] [--urgent] [--scopes \"move:owner/repo,move:*\"]\n[--root dir] [--home dir]`; the merge is only the guarded one, a raw\nmerge spells nowhere), print the generated catalog (`actions`) or one\nitem's stage facts (`view --item owner/repo#n`); every move plans\nthrough the pure checks â the caller's authority (the item's active\nrun and its move scope), the `[modes] stage` capability gate\n(off/shadow/on; shadow records the decision without folding it), the\noptimistic from-stage, the guarded merge gate and the per-item\n`[budgets]` cooldown â then appends one transition span under the\nitem's per-active-run state lock; a held lock is the 409-style\nconflict (exit 3), never a wait; exits 0 on a move/`actions`/`view`,\n2 on usage, 3 on a conflict (held lock, superseded run), 4 on a\nrefusal (mode off, authority, merge gate, cooldown), 1 on store\nfailures\n\nusage: spiral models plan [--root <dir>] [--model <text>]\n\nthe resolved dispatch plan of a factory's model configuration (issue\n#254): the declared models.chain as the runs walk it â priority order,\nevery entry printed once, stamped with the funding route it dispatches\nthrough (subscription/hosted/byok, default for the empty entry) and\nits origin (primary/fallback, or explicit with --model <text>: the\none selection that stands, the chain not walked; a legacy name with\nno alias is an error, never a silent fallback); one JSON line\n({\"ok\", \"version\", \"explicit\", \"plan\"}), a definition that loads not\nor a chain that does not resolve as {\"ok\": false, \"errors\": [...]} at\nexit 2 (the factory check shape), read-only\n\nusage: spiral models switch --item owner/repo#n (--model <text> | --clear)\n           [--root <dir>] [--store <dir>]\n\npin one idle or waiting work item to a model of the active\nmodels.chain for its later runs (issue #4984): the pinned model heads\nthat item's chain, the other entries stay its fallbacks, factory.toml\nis left alone and --clear removes the pin; an item a run holds or one\nthat is finished is refused with the reason; one model_switched span\nis appended to the item's trail (none when nothing changes) and one\nJSON line printed ({\"ok\", \"item\", \"model\", \"previous\", \"changed\"});\nexits 0 on success, 2 on usage or a refusal, 1 on a store failure\n\nusage: spiral metrics [--last <n>] [--by-factory]\n\nthe fleet metrics of the hill-climbing loop (issue #36) over the\nfinished runs of the trace store, as one JSON object: {\"metrics\":\n{...}}, plus {\"by_factory\": [...]} with --by-factory, the always-on\nintake-source segmentation of issue #106, {\"by_source\": [...]}, and\nthe delivery quality of issue #93; --last <n>\nnarrows the window to the last n items that finished (by item); the\nnumbers are the same as GET /api/metrics reads for the same store\n\nusage: spiral migrate --forward | --reverse\n\nthe store migrations of issue #106, applied to the trace store at\n$SPIRAL_HOME; --forward backfills every span that carries no\nsource_identity with \"unknown\" (historical data classifies under it,\ncreator_identity and origin_ticket stay unset); --reverse strips the\nattribution and cost_scope fields again, including any incorrectly\nassociated records, the data repair a rollback needs; both passes are\nidempotent, rewrite files atomically, never touch span ids or lines\nthey cannot parse, and print one JSON report (mode, files, spans,\nchanged, parse_errors, errors)\n\nusage: spiral experiment list\n\nthe experiment ledger of the hill-climbing loop (issue #38) as one JSON\nline: {\"experiments\": [...]}, in started_ts order â the same list GET\n/api/experiments returns for the same store (issue #38)\n\nusage: spiral update [--check]\n\ncheck for a newer release (--check prints one JSON line with `current`,\n`latest` and `update_available`) or run scripts/install.sh for the latest\nrelease; the running version is what `spiral --version` prints\n\nusage: spiral run [--once] [--interval <seconds>]\n\nthe reactor loop (ADR-0001 D5, issue #26): one pass is load (an invalid\nfactory prints the problems and exits 2), ingest the daemon log and\nGitHub, fold every item, decide, execute each action under its\ncapability's mode, and print one JSON pass line to stderr (ts, items,\nactions, done, shadow, failed); sleeps --interval seconds (default 30)\nbetween passes, or exits after one pass with --once\n\nusage: spiral analyze [--dry-run]\n\none pass of the engine analysis (ADR-0001 D8, issue #37): the failure\nsignatures of the last improve.window_items items (default 30) counted,\nthe candidates under improve.min_count and improve.max_open proposed by\nthe agent chain, and each validated proposal opened as one\nfactory-improvement-labelled issue (or rehearsed, when the improve mode\nis shadow); appends one analysis_run span, the mark spiral run reads â\nanalysis starts at most once per improve.every_hours (default 24);\n--dry-run performs no effect and appends no span\n\nusage: spiral release-check <owner/repo>\n\nprint the release decision of one target (ADR-0001 D7, issue #33) as\none JSON line â {\"decision\":\"ship\", tag, items, notes} or\n{\"decision\":\"hold\", reasons} â read-only: GitHub is read, and no\nrelease is created, no span is appended; a repo that is no factory\ntarget exits 2\n\nusage: spiral automation <verb> [...]\n\nthe declarative automation lifecycle (issue #101): validate a YAML\nautomation document (`validate <file>`), print the plan the document\nwould apply (`plan <file>`, one JSON line with the plan token), apply\nit under that token (`apply <file> --token <token>` â the token is\nre-derived at apply time, so any drift between plan and apply is\nrefused), show the live state (`show`), batch-validate or rotate\ncredentials (`credentials-validate <ref>...` reads the index once for\nany number of refs; `credentials-rotate <id> --fingerprint <f>`\nbumps the credential epoch, never the revision, so in-flight plans\nstay valid), reverse an ownership migration\n(`reverse-owner <name>`), merge freshly-discovered bindings\n(`refresh <file>` â a pinned binding is never touched), or fold an\napi-side view sync (`sync-views <view> <automation>...` â a change\nthe YAML schema cannot express is refused, never dropped); exits 0 on\nsuccess, 1 on I/O or a held row lock, 2 on usage or validation\nfailures, 3 on a refused fold\n\nusage: spiral hooks status\n       spiral hooks sync <owner/repo> [--force] [--workspace <id>]\n\nthe webhook lifecycle (issue #108): `status` prints one JSON line\n{\"hooks\": {\"schema\", \"fresh_window_s\", \"repos\": [...]}} â the\nreadiness projection of the hook ledger (state, hook-exists,\nsecret-configured, workspaces, last-delivery freshness of every\nmanaged repository; no secret material anywhere, the boolean only).\n`sync` ensures the workspace's hook on the repository: it shares the\nprovisioned one, adopts a same-url hook GitHub already carries\n(updating its secret), or creates a fresh hook with a fresh signing\nsecret (held encrypted at rest, printed nowhere); --force takes the\nslot past a stale or stuck claim (the manual sync fallback â the\ndisplaced holder is what the sync reports), --workspace <id> names\nthe claiming workspace (default local); failures print a kind name\nonly (gh stderr and every secret stay out of the process's output);\nGET /api/hooks serves the same projection, ?fresh_s=<seconds> is the\ndelivery-freshness window\n\nusage: spiral credproxy add-token <member> <provider> <token> [--key-file <path>]\n       spiral credproxy status\n       spiral credproxy bump <credential-id> <new-token> [--key-file <path>]\n       spiral credproxy revoke <credential-id>\n       spiral credproxy rotate-owner <credential-id> <new-member>\n       spiral credproxy serve <credential-id> [--port <port>] [--key-file <path>]\n\nthe subscription credential proxy (issue #102): add or rotate a\nmember's subscription token in the sealed credential store (at-rest:\nAES-like keystream seal over SHA-256; the key never touches the\ndisk), revoke it (open leases are reclaimed), rotate the credential's\nowner (open leases move to revalidating), print the store's status,\nor serve the loopback proxy the leased agent runs send their provider\ntraffic through (bound to 127.0.0.1 only; the lease id arrives in the\nX-Spiral-Lease header; redirects are refused, bodies are capped, and\nevery response is redacted of the leased token). The master key comes\nfrom SPIRAL_CREDPROXY_KEY or --key-file <path>; it is never printed\nor stored\n\nusage: spiral assignment add <agent-id> --credential <credential-id> [--home <dir>]\n       spiral assignment remove <agent-id> [--home <dir>]\n       spiral assignment reorder <agent-1> <agent-2> ... [--home <dir>]\n       spiral assignment show [--home <dir>]\n\nthe agent-assignment rotation (issue #107): add a member (its\nsubscription must be connected; the credential id is required and\nunique per member), remove one (the roster never empties â the last\nmember stays), reorder the whole roster (the order names every member\nexactly once), or show the state as one JSON line. The runner pins\nevery dequeued run to the rotation's next eligible agent, round-robin,\nand the run's credential lease rides that agent's credential; taskless\nruns reserve the next turn instead of consuming one, and duplicate\ndeliveries never spend a second one. Exits 0 on success, 1 on I/O or\na held row lock (busy is retryable), 2 on usage or validation failures\n\nusage: spiral verify quality capture|check|propose [--root <dir>]\n\nthe ratcheting code-quality budget (issue #116): capture measures the\ncodebase once and writes the `[quality_budget]` into\nfactory/factory.toml â the baseline, lowered but never raised unless\n--allow-raise is given, and every overridden raise is logged as a\nquality_budget_raised span with the old value, the new value and the\ntimestamp; check measures the same way and enforces the budget as one\nJSON report (pass/fail per metric with the value, the budget and the\ndelta; exit 1 on any regression, a skipped pass with no budget), and\nis what `factory check` runs inside CI so regressing a metric fails\nthe factory step; propose is the drift guard â the limits the improved\ncodebase calls for, with the exact section text to capture\n\nusage: spiral ci plan --paths <p1,p2,...> [--item owner/repo#issue]\n           [--record] [--root <dir>] [--store <dir>] [--run <n>]\n\nthe CI pipeline optimizer's plan (issue #118): the changed file paths\nof a pull request classified with the committed [ci] rules and one\nJSON line printed ({\"classification\", \"full_ci\", \"selected\", \"skipped\",\n\"post_merge_manifest_validation\", \"allowlist_hits\", \"mode\",\n\"spans_recorded\"}); config-only changes keep the build and the\nsecurity scans and skip the integration and e2e suites, a workspace\nmanifest touch arms the post-merge manifest validation, and every\nsecurity-allowlist or unclassified path folds to full CI; with --item\nand --record the ci_classified and ci_jobs_selected spans are appended\nto the trace store (only under [modes] optimize != off)\n\nusage: spiral ci manifest [--item owner/repo#issue] [--record]\n           [--root <dir>] [--store <dir>] [--run <n>]\n\nthe post-merge manifest validation (issue #118): the declared check\nidentifiers of the checkout (rust/Cargo.toml workspace members plus\nthe factory definition's frozen paths) resolved against the files that\nexist; prints {\"ok\", \"declared\", \"unresolved\", \"mode\"} and exits 0\nwhen every identifier resolves, 1 with the unresolved list otherwise;\nwith --item and --record the ci_postmerge_verified or\nci_postmerge_failed span is appended (only under [modes] optimize !=\noff)\n\nusage: spiral ci poll --repo <owner/repo> --pr <n> [--expected <name,...>]\n           [--grace-s <s>] [--elapsed-s <s>] [--interval-s <s>]\n           [--item owner/repo#issue] [--record] [--store <dir>] [--run <n>]\n\nthe CI check poll (issue #233): the CI-wait step the daemon calls\nevery interval after opening the pull request - one bounded gh read\nof the status rollup folded into the dependency-aware grace rule and\nprinted as one JSON line; while a prerequisite check is pending or in\nprogress the grace clock is reset to zero, so an aggregator check\nwhose prerequisite jobs are still running can never expire the\nwindow; the clock only burns once everything registered is terminal,\nan expiry records the ci_grace_expired span and marks the run failed\nwith the reason \"grace period expired while waiting for dependent\ncheck registration\"; exits 0 ready to merge, 1 failed, 3 keep\npolling, 2 on usage or gh errors\n\n\nusage: spiral ci feedback --item owner/repo#issue [--check] [--log-file <path>]\n           [--record] [--store <dir>] [--run <n>] [--max-rounds <n>]\n           [--tail-lines <n>]\n\nthe CI failure feedback loop (issue #212): the item's newest failing\nci_completed fact evaluated against the feedback rounds its pull request\nalready spent, one JSON line printed (decision no_failure, in_flight,\nretried or exhausted â a round for a SHA already queued and\nunanswered is the per-PR lock, the exhausted line is recorded once\nand escalates to a human); with --record the ci_feedback_retried span\n(or the once-only ci_feedback_exhausted one) is appended, the span-id\ndedup serializing concurrent requeues per PR; --log-file cuts the\ntail from a failing log (last tail-lines lines, then a character\nceiling, the most recent kept); the round limit and tail length come\nfrom the factory's [ci_feedback] table and flag overrides; --check\nevaluates without touching the store\n\nusage: spiral ci repair --repo <owner/name> --branch <name> --head <sha>\n           [--default-branch <name>] [--max-open <n>] [--open-window-s <s>]\n           [--name <check-name>] [--log-file <path>] [--check] [--record]\n           [--root <dir>] [--store <dir>]\n\nthe main-branch CI-failure repair intake (issue #202): the step the\ndaemon calls when the default branch's checks go red - there is no\npull request for the feedback loop to follow, so the intake records\nthe failure as a repair; the store's open intake spans decide one\nJSON line (decision nothing_failed, wrong_branch, already_tracked,\nrepo_limit or created â the origin-based dedup is one repair per\n(branch, head), the live ceiling default 2 with a one-week openness\nwindow the aged intakes age out of), the created (or, once per head,\nthe capped) span is appended under --record and the span-id dedup\nserializes concurrent intakes per origin\n\n\nusage:  template register <dir> [--home <dir>]\n       spiral template list [--home <dir>]\n\nthe workspace template registry (issue #128): register validates a\ntemplate directory (`template.toml`, an optional `files/` tree, an\noptional `scripts/` tree) and stamps its content hash â script bytes\nare stored exactly as given, never trimmed; list prints one JSON line\nper registered template\n\nusage: spiral workspace init <template> <name> [--repo <owner/name>]\n           [--base <branch>] [--branch <branch>] [--dest <dir>]\n           [--idempotency-key <key>] [--home <dir>]\n       spiral workspace migrate up|down [--home <dir>]\n\nthe workspace initialization (issue #128): init allocates the name\nunder an advisory lease, materialises the template's files byte-exact,\nruns its script steps in order (`sh -c`; a script-only setup clears no\nmodel or billing gate) and opens the pull request with conflict retry;\nthe same --idempotency-key resumes an interrupted setup without\nrepeating a side effect. migrate is the two artifacts' migration: up\ncreates or refreshes the templates registry and the setups artifact,\ndown removes both whole â no orphaned schema after a rollback\n\nusage: spiral batch submit (--items <ref1,ref2,...> | --file <items.json>)\n           [--concurrency <n>] [--timeout-secs <s>] [--retry-limit <n>]\n           [--max-prs-per-repo <n>] [--window-secs <s>] [--batch-id <id>]\n           [--worktree-root <dir>] [--home <dir>]\n       spiral batch status <batch-id> [--now <unix-seconds>] [--home <dir>]\n       spiral batch export <batch-id> [--now <unix-seconds>] [--home <dir>]\n\nthe batch job orchestrator (issue #264): submit queues a list of work\nitems (owner/repo#n references, or a JSON file of reference strings\nand/or {\"id\",\"repo\"} descriptors) as one batch; status prints the\nbatch's counts and per-task states as one JSON line; export prints the\nbulk result export as one JSON object per line (status, duration,\nretry count, failure reason). The concurrency limit gates dispatch,\nevery attempt provisions a fresh worktree at <worktree-root>/<batch>/<task>-attempt-<n>, timeouts kill the agent process, and a\nrepository at its sliding-window PR cap is dispatched around; record\nthe executor's callbacks against <state>/<batch-id>.json (complete_task,\nfail_task, record_pr mutate nothing else). POST /api/batch, GET\n/api/batch/{id}, GET /api/batch/{id}/export and GET /api/batch serve\nthe same state from the dashboard; --home redirects the spiral home\nboth edges read. Exits 0 on success, 1 on I/O, 2 on usage or\nvalidation failures\n\n\nusage: spiral sync up|down [--home <dir>]\n       spiral sync binding <owner/name> --credential <key-id> [--actor <login>] [--drop-actor <login>] [--remove] [--home <dir>]\n       spiral sync status [<owner/name>] [--home <dir>]\n       spiral sync actors <owner/name> list|eligible|credential [--members <m1,m2,...>] [--home <dir>]\n       spiral sync enqueue <owner/name> --delivery <id> [--event <type>] [--action <name>] [--head <sha>] [--body-file <path>]\n       spiral sync coalesce <owner/name> [--home <dir>]\n       spiral sync reconcile [--repo <owner/name>] [--force] [--limit <n>] [--home <dir>]\n\nthe durable Git sync source (issue #182): up creates or refreshes the\nsync artifact (schema, bindings, source records, reconcile state, the\nmkdir locks in the annotated binding-then-source order) and scaffolds\nthe factory targets' bindings, down removes it whole - no orphans\nafter a rollback; binding is the definition's one locked write (the\ncredential reference by key id, never a secret; the service-actor\nregistry is the filter credential lookups, member counts and token\nresolutions read); status prints the versioned source records\n(generation, cursor, claim, inbox) as one JSON line; enqueue is the\nbatched receipt of one webhook event (the burst path one committed\nwrite covers); coalesce runs the push coalescing once; reconcile runs\none bounded pass of the open PR rows off the checkout's factory\n(idempotent, position-paged, rate-limit aware, serialized across\nreplicas - a deleted repository or a removed PR surfaces as a named\nsync_error row, never a closure). exits 0 on success, 1 on I/O or a\nheld lock (busy is retryable), 2 on usage\n\nusage: spiral factory validate [--root <dir>] [--strict]\n\nthe schema-first pipeline-definition check (issue #215): the same load,\nquality-budget enforcement and owner resolution `factory check` runs,\nplus the cross-field warnings of the parked sections - a section\nconfigured while the capability that reads it stands off (an [ci] table\nwith [modes] optimize = \"off\", an [intake_routing] table with intake =\n\"off\"). Every error names its full field path and a concrete example of\na valid value, every warning names the section, the gating mode and\nwhat would light it up; the JSON line carries `ok`, `version`, `errors`\nand `warnings` - a parked section is never itself a failure, and\n--strict makes it one (the CI or pre-restart gate that wants the whole\ndefinition honest). Exit 0 when only warnings stand, 2 with --strict\nor on any error\n\nusage: spiral factory diff --against <path> [--root <dir>]\n\nthe upgrade diff of the pipeline definition (issue #215): the local\nfactory/factory.toml under <dir> compared leaf-path by leaf-path\nagainst the reference definition at <path> (a factory.toml file, a\nfactory/ directory, or a checkout root holding one - the reference may\ncome from another Spiral version's checkout, the schemas may disagree,\nthe value trees do not care) and one JSON line printed: {\"ok\", \"same\",\n\"added\" (paths only the reference carries - the new defaults),\n\"removed\" (paths only the local definition carries), \"changed\" (paths\nboth carry with different values - every entry names both sides)}.\nExits 0 when the definitions agree, 1 when they differ (the diff(1)\ncontract), 2 when either side cannot be read\n\nusage: spiral factory merge --against <path> [--root <dir>]\n           [--out <file>] [--force]\n\nthe upgrade merge of the pipeline definition (issue #215): the\nreference's new defaults applied into the local definition with every\nlocal customization preserved - the applied paths are listed, the\npaths the local value kept are flagged as `preserved` (both values\nnamed, the manual-review list), and paths only the local definition\ncarries are carried through and flagged (`local_only`); the merged\ndefinition is written to --out when given (an existing file needs\n--force; nothing is overwritten silently) or printed as the\n`merged_toml` text; exits 2 when either side cannot be read or the\nmerged document cannot be serialised - never a partial document\n\nusage: spiral factory sync [--live <file>] [--write] [--seed] [--root <dir>]\n           [--out <file>] [--force]\n\nthe live settings sync (issue #196): the definition's reapplication\nagainst the live workspace settings - the concurrency, the review\nthresholds and the fleet memberships the runtime actually holds, read\nfrom the canonical settings text of <file>. The dry-run (default)\nprints the report as one JSON line - every declared setting a\n`written` entry, everything the definition does not declare a\n`preserved` one - and writes nothing. --write (which needs --live)\nrewrites the live file in the canonical settings text and ONLY when\nthe report moves something: a no-op plan writes nothing, so a\nsettings file the definition declares no thresholds for stays\nbyte-identical on disk. --seed is the first-load direction: the live\nvalues materialize into the fields the definition lacks (the\nconcurrency, the thresholds, the fleets) and the seeded definition\nprints as factory.toml text on stdout (--out writes it; an existing\nfile needs --force), never overwriting the configuration silently.\nExits 0 on success, 2 on usage, a definition that loads not or an\nunreadable live file\n\nusage: spiral factory spec <op> <body.json> [--home <dir>]\n\nthe factory-spec lifecycle's CLI edge (issue #299): <op> runs one\nlifecycle operation over the JSON API â install (preflight, then\npersist the spec), preflight (the pure impact report, install or\nupdate shape), preview (the update's impact assessment, carrying the\nconfirmation token when the update is destructive), apply (the\nupdate; a destructive one refuses with confirmation_required until\nthe preview's token is presented), delete (explicit confirm: true\nonly; removes the spec alone and every outcome stream it wrote stays\nqueryable under its id) â reading the JSON body from <body.json> (`-`\nfor stdin) and printing the same JSON line POST /api/factory/specs\nanswers; GET /api/factory/specs lists the installed specs and GET\n/api/factory/outcomes reads the streams; exits 0 on success, 1 on a\nnamed refusal, 2 on usage\n\nusage: spiral factory config-diff [--root <dir>]\n\nthe release's default configuration against the user's local one (issue #163): `factory/factory.toml` under <dir> (default: the current directory) compared with `$SPIRAL_HOME/local.toml`, one JSON line classifying every dotted key added (only the local file carries it), removed (only the defaults carry it) or changed (both, different values) - the silent-misconfiguration visibility an upgrade needs; exits 0 when the two documents agree everywhere, 2 on divergence or when either side cannot be read\n\nusage: spiral factory config-merge [--root <dir>]\n\nthe same two documents merged (issue #163): the release defaults with the local values written on top - every local value preserved, every default the local file does not carry filled in, nothing clobbered; one JSON verdict line (`ok`, `merged`, `added_defaults`) then the merged TOML on stdout, exit 0 on success, 2 on a load or parse error\n\nusage: spiral pr import [--repo <owner/name>] [--line <owner/name>]\n           [--limit <n>] [--dry-run] [--root <dir>] [--home <dir>]\n\nthe pull-request import of the factory's line targets (issue #196):\nthe open pull requests of the factory targets (one repository with\n--repo, which must be a declared target; every target without) are\nplanned through the owner's line selection â --line names the owning\nline (a definition declaring exactly one line needs no pick), and a\nplan without a declared route is refused - named, never defaulted\n(an unknown line, an ambiguous definition, an automation id whose\n{{placeholders}} do not render) â and landed, without --dry-run, as\nthe queued span the state fold's own enqueue spelling builds, so an\nimported item enters the pipeline exactly as the intake's events do,\nthe pr, branch, head sha, author and rendered line automation id\nstamped on it. --dry-run plans everything and appends nothing and\nthe report names each import with its item, line and rendered\nautomation id; every refusal is named in the same report. Exits 0\nwhen every import planned (and applied), 1 on a store write failure,\n2 on usage, a definition that loads not or a GitHub read that\nfailed; the dashboard serves the same pass at POST /api/pr_import\n(the JSON body carries repo, line, limit, dry_run)";

/// Wall-clock seconds since the epoch - the edge-only clock: ADR-0001 D2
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
    /// The observability catalog file (issue #209): the explicit
    /// `--observability <file>` value; empty defers to the documented
    /// resolution chain (the `SPIRAL_OBSERVABILITY_CATALOG` override,
    /// then the cwd `observability.toml`).
    pub observability: String,
    /// Opt-in bearer-token gate (issue #296): env
    /// `AGENT_DASHBOARD_AUTH_TOKEN`. Empty (the default) leaves the
    /// dashboard unauthenticated so existing contract tests keep
    /// passing; a non-empty value requires every request to present
    /// `Authorization: Bearer <token>` matching this value, in
    /// constant time. Env-only by design: no CLI flag, so the token
    /// never lands in the process argv.
    pub auth_token: String,
    /// The factory declarations' repo root (issue #162): the
    /// subscription-runner flag gate reads the fleets this root
    /// declares. Empty (the default) is the process' cwd, exactly
    /// where the daemon runs from; an explicit value is the test seam
    /// that points the gate at a checkout's root.
    pub factory_root: String,
    /// The launcher-supplied client directory (issue #1644): a client
    /// dist directory plus manifest the server verifies with the same
    /// rules as an embedded one. Env `SPIRAL_CLIENT_DIR` or `--client-dir`.
    pub client_dir: String,
    /// Explicit user-requested port (issue #1496): when non-zero, the
    /// server must bind this exact port or fail with a clear error.
    /// Zero means ephemeral/automatic port selection.
    pub requested_port: i64,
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
            observability: String::new(),
            auth_token: String::new(),
            factory_root: String::new(),
            client_dir: String::new(),
            requested_port: 0,
        }
    }

    /// The factory root the declarations load from (issue #1561):
    /// the explicit option, else the process' cwd - the same
    /// resolution every factory-reading route uses.
    pub fn factory_root_path(&self) -> PathBuf {
        if self.factory_root.is_empty() {
            PathBuf::from(".")
        } else {
            PathBuf::from(&self.factory_root)
        }
    }
}

fn env_get(env: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    env(key).filter(|v| !v.is_empty())
}

/// Read the persisted dashboard port from settings (issue #1496).
/// Returns `None` when no port is saved or settings can't be read.
fn read_persisted_port(home: &Path) -> Option<u16> {
    use spiral_core::serde_json;
    let settings_path = home.join("settings.json");
    let text = std::fs::read_to_string(settings_path).ok()?;
    let settings: serde_json::Value = serde_json::from_str(&text).ok()?;
    settings
        .get("dashboard_port")
        .and_then(|v| v.as_u64())
        .and_then(|p| u16::try_from(p).ok())
}

/// Persist the dashboard port to settings (issue #1496).
/// Best-effort: a failed write is a warning, and a settings file that
/// cannot be parsed is left as it is (issue #5280).
fn write_persisted_port(home: &Path, port: u16) {
    let written = spiral_store::settings_file::update(home, |fields| {
        fields.insert("dashboard_port".to_string(), port.into());
    });
    if written.is_err() {
        // Log copy boundary: fixed message + closed metadata only.
        failure_log::log_failure(&FailureMetadata::new("serve.settings", -1, 0, 0));
    }
}

/// CLI flags beat env overrides; missing env falls back to defaults.
/// Env: AGENT_DASHBOARD_PORT|BIND|LEDGER|LOGS_DIR|DAEMON_LOG|DAEMON_DIR
/// (also accepts ISSUE_AGENT_DIR for the daemon home), plus
/// AGENT_DASHBOARD_AUTH_TOKEN for the opt-in bearer-token gate (#296)
/// and SPIRAL_HOME for the trace-store home.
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
        home: env_get(env, "SPIRAL_HOME")
            .map(|raw| expand_tilde(&raw, env_get(env, "HOME").as_deref()))
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
        observability: String::new(),
        auth_token: env_get(env, "AGENT_DASHBOARD_AUTH_TOKEN").unwrap_or_default(),
        factory_root: String::new(),
        client_dir: env_get(env, "SPIRAL_CLIENT_DIR").unwrap_or_default(),
        requested_port: 0,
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
                | "--client-dir"
                | "--observability"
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
                let p = val
                    .parse()
                    .map_err(|_| format!("spiral serve: error: invalid int value: {:?}\n", val))?;
                opts.port = p;
                opts.requested_port = p; // explicit user request (issue #1496)
            }
            "--bind" => opts.bind = val.clone(),
            "--ledger" => opts.ledger = val.clone(),
            "--logs-dir" => opts.logs_dir = val.clone(),
            "--daemon-log" => opts.daemon_log = val.clone(),
            "--daemon-dir" => {
                opts.daemon_dir = val.clone();
                opts.daemon_dir_hint = val.clone();
            }
            "--client-dir" => opts.client_dir = val.clone(),
            "--observability" => opts.observability = val.clone(),
            _ => unreachable!(),
        }
        i += 1;
    }

    // Issue #1496: if no --port flag was given, check persisted settings.
    // Precedence: flag > env > settings > default.
    if opts.requested_port == 0 {
        let home = resolve_home(&opts);
        if let Some(saved_port) = read_persisted_port(&home) {
            opts.port = saved_port as i64;
            opts.requested_port = saved_port as i64;
        }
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
/// network listener) - the caller turns the refusal into `SystemExit(2)`
/// parity: `resolve_bind` prints the warning and exits 2, `AgentDashboard::new`
/// reports it as `StartError::ForeignBind` for the binary to exit 2 on.
pub fn refusal_message(host: &str) -> String {
    format!(
        "spiral serve: refusing non-loopback bind {:?} - this dashboard is \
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
/// `ISSUE_AGENT_DIR` env override, then the two conventional homes - the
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
/// glob(d/"*"/*"/"ledger*.json") - one shared sort afterwards at the caller.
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
        // Python: sorted(glob("daemon.jsonl*") + glob("daemon*.jsonl*")) -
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
    try_read_text_tail(path, max_bytes).unwrap_or_default()
}

/// [`read_text_tail`] that says why a file could not be read; a path that
/// names no file is still "".
fn try_read_text_tail(path: &str, max_bytes: u64) -> std::io::Result<String> {
    if path.is_empty() || !is_file(path) {
        return Ok(String::new());
    }
    let size = std::fs::metadata(path)?.len();
    let mut data = Vec::new();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut f = std::fs::File::open(path)?;
        if size > max_bytes {
            use std::io::SeekFrom;
            f.seek(SeekFrom::Start(size - max_bytes))?;
            // drop the partial line at the seek point (readline() parity):
            // discard bytes up to and including the next '\n' - anything in
            // that buffer after the newline is real data, kept (the file
            // position stays linear, so the take() below continues cleanly).
            let mut have = 0usize; // bytes filled into `data` from the buffer
            loop {
                let mut chunk = [0u8; 1024];
                let n = f.read(&mut chunk)?;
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
        Ok(Ok(_)) => Ok(String::from_utf8_lossy(&data).to_string()),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(std::io::ErrorKind::Other.into()),
    }
}

/// The ledger's document, or why it cannot be used. A missing ledger is an
/// empty one. An array (the legacy shape the ingest takes) reads as empty
/// here, as before.
fn load_ledger(path: Option<&str>) -> Result<Value, &'static str> {
    let empty = serde_json::json!({});
    let Some(path) = path.filter(|p| !p.is_empty()) else {
        return Ok(empty);
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(empty),
        Err(e) => return Err(journal_fault::io_reason(&e)),
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(doc) if doc.is_object() => Ok(doc),
        Ok(Value::Array(_)) => Ok(empty),
        Ok(_) => Err(journal_fault::WRONG_SHAPE),
        Err(_) => Err(journal_fault::INVALID_JSON),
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
/// and the ingest stamp) and - when the daemon's runs dir answered - a
/// direct size comparison, the freshest of the two truths. A live run
/// streams its transcript, so it carries no snapshot key at all; a run
/// whose mirror never landed reads `unavailable`; a mirror still
/// landing (or unknowable - the guess can only ever withhold) reads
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
    let (log_paths, mut ledger_sources) = discover_sources(options);
    // A journal that cannot be read gives nothing to the view, which says
    // so (issue #6057).
    let mut faults: Vec<Value> = Vec::new();
    let mut fault = |path: &str, reason: &'static str| {
        journal_fault::report(Path::new(path), reason);
        faults.push(json!({"path": path, "reason": reason}));
    };
    let texts: Vec<String> = log_paths
        .iter()
        .map(|p| {
            try_read_text_tail(p, READ_TAIL_BYTES).unwrap_or_else(|e| {
                fault(p, journal_fault::io_reason(&e));
                String::new()
            })
        })
        .collect();
    let ledger_path = ledger_path_from(&ledger_sources);
    let ledger_data = load_ledger(ledger_path.as_deref()).unwrap_or_else(|reason| {
        let path = ledger_path.as_deref().unwrap_or_default();
        fault(path, reason);
        for source in &mut ledger_sources {
            if source["path"] == path {
                source["used"] = json!(false);
                source["unreadable"] = json!(reason);
            }
        }
        json!({})
    });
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
        if !faults.is_empty() {
            o.insert("journal_errors".into(), Value::Array(faults));
        }
        // Secrets-directory hardening (issue #3154): fold the newest
        // `secrets_hardened` trace span into the daemon info section so
        // the dashboard's daemon panel shows the recorded state.
        let fleet_spans =
            spiral_store::trace::TraceStoreReader::open(spiral_store::trace::spiral_home())
                .fleet_spans();
        let mut newest: Option<(&str, spiral_core::secrets::SecretsHardening)> = None;
        for span in &fleet_spans {
            if let Some(h) = spiral_core::secrets::SecretsHardening::from_span(span) {
                let newer = newest
                    .as_ref()
                    .is_none_or(|(ts, _)| span.ts.as_str() >= *ts);
                if newer {
                    newest = Some((span.ts.as_str(), h));
                }
            }
        }
        if let Some((_, hardening)) = newest {
            if let Some(daemon) = o.get_mut("daemon").and_then(Value::as_object_mut) {
                daemon.insert(
                    "secrets_hardening".into(),
                    serde_json::to_value(hardening).unwrap_or(Value::Null),
                );
            }
        }
    }
    let stats = daemon_run_stats(options);
    enrich_run_log_stats(&mut payload, &stats);
    // The finished-run gate (issue #117): a live run has no snapshot key;
    // a finished one says pending / complete / unavailable.
    enrich_run_snapshots(&mut payload, &stats);
    // The thread-lease map (issue #4689): the fleet stream folds into
    // per-thread lease views - served next to the work-item states, the
    // same payload the JSON API and the dashboard read. A home that
    // cannot open degrades to the empty map, never an error row.
    if let Ok(store) = TraceStore::open(spiral_home()) {
        let leases = spiral_core::lease::fold_leases(&store.reader().fleet_spans());
        if let Some(o) = payload.as_object_mut() {
            o.insert(
                "leases".into(),
                serde_json::to_value(&leases).unwrap_or(Value::Null),
            );
        }
    }
    // Issue #1673: the per-repo display aliases ride on the lifecycle
    // payload next to the raw identities they alias - queue rows, the
    // assignment map, the run snapshots and the work items all gain an
    // additive `alias` key. The raw issue ID always stays alongside.
    let aliases = load_aliases(options);
    enrich_aliases(&mut payload, &aliases);
    enrich_workitems_aliases(&mut payload, &aliases);
    // Issue #93: the delivery-quality rows (the verify-deliveries sweep's
    // spans) surface here - one row per shipped issue, plus the fleet
    // summary. The batch fetch reads the whole fleet in one pass (issue
    // #179); a store that cannot list contributes nothing, exactly as
    // the per-item scan it replaced degraded.
    if let Ok(store) = TraceStore::open(spiral_home()) {
        let spans = match store.read_all_items() {
            Ok(batch) => batch
                .into_spans()
                .0
                .into_values()
                .flatten()
                .collect::<Vec<Span>>(),
            Err(_) => Vec::new(),
        };
        let rows = spiral_core::delivery::delivery_quality_rows(&spans);
        if let Some(o) = payload.as_object_mut() {
            o.insert(
                "delivery_quality".into(),
                json!({"rows": rows, "summary": spiral_core::delivery::delivery_quality_summary(&rows)}),
            );
        }
    }
    // The intake's pending reconnect (issue #4674) and supervisor state
    // (issue #4681), from the newest fleet days of its stream spans.
    if let Ok(store) = TraceStore::open(spiral_home()) {
        let dates = store.fleet_dates();
        let spans: Vec<Span> = dates
            .iter()
            .skip(dates.len().saturating_sub(2))
            .flat_map(|date| store.read_fleet(date).spans)
            .collect();
        if let Some(phase) = spiral_core::intake::stream_reconnect_phase(&spans, now) {
            if let Some(stream) = payload.get_mut("stream").and_then(Value::as_object_mut) {
                stream.insert("reconnect".into(), phase);
            }
        }
        if let Some(state) = spiral_core::intake::stream_supervisor_state(&spans) {
            if let Some(stream) = payload.get_mut("stream").and_then(Value::as_object_mut) {
                stream.insert("supervisor".into(), state);
            }
        }
    }
    // The host log export's state (issue #194): the validated offer's
    // scope - the pointer the operator walks from a run or work item
    // to the host logs an unexpected stop is reconstructed from - plus
    // the honestly-marked retention state, read off the spiral home.
    if let Some(o) = payload.as_object_mut() {
        o.insert("log_export".into(), log_export_payload(&options.home));
    }
    // The negotiated run-journal mode (issue #2031): the JSON API answer
    // for which journal mode the store declared and negotiated -
    // `journal-v1`/`journal-v2` served, or the snapshot fallback with
    // its visible warning; a silent downgrade is exactly what this
    // field exists to prevent.
    if let Some(o) = payload.as_object_mut() {
        o.insert("journal".into(), journal_mode_payload(&options.home));
    }
    if let Some(stream) = payload
        .get_mut("stream")
        .and_then(|stream| stream.as_object_mut())
    {
        stream.insert("journal".into(), journal_mode_payload(&options.home));
    }
    // The trace store's maintenance health (issue #4680): the last
    // bounded pass's outcome and the scheduler's next cadence, read off
    // the store home's maintenance.json - the additive key the
    // dashboard's daemon panel renders. Maintenance never run reads as
    // `maintenance: null`.
    if let Some(o) = payload.as_object_mut() {
        o.insert("maintenance".into(), maintenance_payload(&options.home));
    }
    payload
}

/// The negotiated run-journal mode record (issue #2031), read off the
/// store home's `journal/mode.json` the negotiation writes: the mode
/// the store serves (or `snapshot`, with the fallback's warning) - the
/// stream health's journal field and the JSON API share this shape.
pub fn journal_mode_payload(home: &str) -> Value {
    let path = (if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home.to_string())
    })
    .join(spiral_store::run_journal::JOURNAL_DIR)
    .join(spiral_store::run_journal::MODE_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or(serde_json::json!({
            "mode": "snapshot",
            "warning": "the negotiation record is unreadable",
        })),
        Err(_) => serde_json::json!({ "mode": null, "warning": null }),
    }
}

/// The trace store's maintenance record (issue #4680), read off the
/// store home's `maintenance.json` - the scheduler's cadence, the last
/// bounded pass's outcome and the compacted files' fingerprints, exactly
/// the shape `spiral_store::trace_maintenance` writes. A home without a
/// pass reads as `null` (the dashboard's never-ran line); a wrecked
/// record reads as `null` too (the next pass rewrites it - a cache, not
/// a contract).
pub fn maintenance_payload(home: &str) -> Value {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    spiral_store::trace_maintenance::maintenance_value(&home)
}

/// The host log export's JSON state (issue #194), read off the spiral
/// home's `local.toml` `log_export` table and the recorded retention
/// proof (`log_export/retention.json`, written by a verification pass
/// that observed both survivals). The shapes:
///
///   - export off or no home: `{"enabled": false}` - the state the
///     pre-#194 payloads carried;
///   - enabled but refused (no service account, no speakable scope):
///     `{"enabled": false, "refused": <clear problem>}` - pitfall 3's
///     refusal, never a silent enable;
///   - enabled and valid: `{"enabled": true, "provider", "log_scope",
///     "retention", "retention_note", "retention_verified_at"?}` -
///     `retention` is `unverified` until a proof for the current
///     configuration's fingerprint exists (pitfall 6).
///
/// Never crashes the payload on bad data, like every other route. No
/// secret ever rides: the credential stays an environment name.
fn log_export_payload(home: &str) -> Value {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    let home_text = std::fs::read_to_string(home.join("local.toml")).unwrap_or_default();
    let export = match spiral_core::runner_log::prepared_log_export(&home_text, |env| {
        std::env::var(env)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    }) {
        Ok(None) => return json!({"enabled": false}),
        Err(problem) => {
            return json!({"enabled": false, "refused": problem});
        }
        Ok(Some(export)) => export,
    };
    // The recorded proof (issue #194, pitfall 6): a verification pass's
    // `{"reboot_observed", "deletion_observed", "at", "fingerprint"}` -
    // unreadable or absent means unverified.
    let proof_text =
        std::fs::read_to_string(home.join("log_export").join("retention.json")).unwrap_or_default();
    let proof = serde_json::from_str::<Value>(&proof_text)
        .ok()
        .and_then(|v| {
            Some(spiral_core::runner_log::RetentionProof {
                reboot_observed: v.get("reboot_observed")?.as_bool()?,
                deletion_observed: v.get("deletion_observed")?.as_bool()?,
                at: v.get("at")?.as_str()?.to_string(),
                fingerprint: v.get("fingerprint")?.as_str()?.to_string(),
            })
        });
    let fingerprint = spiral_core::runner_log::config_fingerprint(&export.config);
    let mut obj = serde_json::Map::new();
    obj.insert("enabled".into(), json!(true));
    obj.insert("provider".into(), json!(export.config.provider));
    obj.insert(
        spiral_core::runner_log::ATTR_LOG_SCOPE.into(),
        json!(export.scope),
    );
    for (name, value) in spiral_core::runner_log::retention_attrs(&fingerprint, proof.as_ref()) {
        obj.insert(name.into(), value);
    }
    Value::Object(obj)
}

// --------------------------------------------------------------------------
// HTTP surface
// --------------------------------------------------------------------------

/// Read the alias table for the enrichment paths (issue #1673). A broken or
/// missing table is not a lifecycle failure: the payload ships without
/// aliases and the raw identities still render.
fn load_aliases(options: &Options) -> std::collections::BTreeMap<String, String> {
    let home = options.home.clone();
    std::panic::catch_unwind(move || {
        let store = match AliasStore::open(std::path::Path::new(&home)) {
            Ok(s) => s,
            Err(_) => return std::collections::BTreeMap::new(),
        };
        store.list().unwrap_or_default()
    })
    .unwrap_or_default()
}

/// Attach the alias (issue #1673) to every identity-carrying section of the
/// lifecycle payload: queue rows, the assignment map and the run snapshots
/// (queue/in_flight/recent_runs). Additive only - the raw `issue`/`repo`
/// keys stay untouched; a missing alias leaves `alias` null.
fn enrich_aliases(payload: &mut Value, aliases: &std::collections::BTreeMap<String, String>) {
    let alias_of = |repo: &Value, issue: &Value| -> Value {
        // The alias table keys on the ItemRef display form `repo#issue`;
        // the payload's `issue` may be a JSON number, so py_str is the
        // identity-faithful stringification (38 -> "38").
        let key = format!("{}#{}", lifecycle::py_str(repo), lifecycle::py_str(issue));
        match aliases.get(&key) {
            Some(a) => json!(a),
            None => Value::Null,
        }
    };
    let o = match payload.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    for section in ["queue", "in_flight", "recent_runs"] {
        if let Some(arr) = o.get_mut(section).and_then(|v| v.as_array_mut()) {
            for row in arr.iter_mut() {
                if let Some(row) = row.as_object_mut() {
                    let alias = alias_of(
                        row.get("repo").unwrap_or(&Value::Null),
                        row.get("issue").unwrap_or(&Value::Null),
                    );
                    row.insert("alias".into(), alias);
                }
            }
        }
    }
    if let Some(map) = o.get_mut("assignments").and_then(|v| v.as_object_mut()) {
        for (_key, entry) in map.iter_mut() {
            if let Some(entry) = entry.as_object_mut() {
                let alias = alias_of(
                    entry.get("repo").unwrap_or(&Value::Null),
                    entry.get("issue").unwrap_or(&Value::Null),
                );
                entry.insert("alias".into(), alias);
            }
        }
    }
}

/// Attach the alias (issue #1673) to the `/api/workitems` rows, keyed by the
/// same `owner/repo#issue` identity the alias table uses. The rows serialize
/// the folded `ItemView`, whose `item` field is the ItemRef's Display form.
fn enrich_workitems_aliases(
    payload: &mut Value,
    aliases: &std::collections::BTreeMap<String, String>,
) {
    let items = match payload.get("items").and_then(|v| v.as_array()) {
        Some(items) => items.clone(),
        None => return,
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let mut item = item;
        if let Some(o) = item.as_object_mut() {
            let alias = match o.get("item").and_then(|v| v.as_str()) {
                Some(key) => match aliases.get(key) {
                    Some(a) => json!(a),
                    None => Value::Null,
                },
                None => Value::Null,
            };
            o.insert("alias".into(), alias);
        }
        out.push(item);
    }
    if let Some(o) = payload.as_object_mut() {
        o.insert("items".into(), Value::Array(out));
    }
}

static FAVICON_BYTES: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

/// favicon candidates: env override, then the repo layout (build-time
/// manifest dir - the binary may run from any cwd), then cwd-relative.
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

/// Cached favicon bytes (empty when the asset is absent - route 404s, never crashes).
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
    /// Port bind failure with a user-requested explicit port (issue #1496):
    /// exits 1 with a clear error naming the port and the reason.
    PortBindFailed { port: i64, reason: String },
}

impl StartError {
    /// The one line a failed start prints (issue #5246): plain words, no
    /// variant or type name.
    /// Closed-set metadata for failure logs (issue #5375); `message()`
    /// remains the unchanged user-facing copy.
    pub fn failure_log_metadata(&self) -> FailureMetadata {
        FailureMetadata::new("serve.start", self.exit_code(), 0, 0)
    }

    pub fn message(&self) -> String {
        match self {
            StartError::ForeignBind(host) => refusal_message(host).trim_end().to_string(),
            StartError::OSError(why) => format!("spiral serve: {why}"),
            StartError::PortBindFailed { port, reason } => format!(
                "spiral serve: failed to bind to port {port}: {reason} \
                 (the port may be in use or require elevated privileges)"
            ),
        }
    }

    /// The exit code launchers key off; the words may change, this may not.
    pub fn exit_code(&self) -> i32 {
        match self {
            StartError::ForeignBind(_) => 2,
            StartError::OSError(_) | StartError::PortBindFailed { .. } => 1,
        }
    }
}

/// The in-memory pending-event guard of the retry endpoint (issue #115):
/// the item refs whose retries this server process accepted, each with
/// the wall-clock second it was accepted at. A POST inside
/// [`RETRY_GUARD_WINDOW_S`] of the accepted one is refused with a
/// conflict instead of queueing a duplicate attempt (pitfall:
/// double-submit); every failed request releases its slot, so a failure
/// never leaves a work item stuck with a pending retry (pitfall: the
/// stuck disabled state). The guard is server-process memory - a restart
/// forgets it, which is safe: the slots exist to slow the same process's
/// double submits, not to gate the store.
///
/// The slots are also the server's longest-lived in-memory run entries
/// (issue #176): every accepted retry, force-start, archive and restore
/// writes one, and - without a retention pass - every one of them would
/// outlive its window forever, the map growing by every served work
/// item for the process's whole life. The entries now carry their last
/// update ([`Slot::updated_s`]) and the pure policy
/// ([`spiral_core::run_lifecycle::prune`]) decides the eviction; the
/// janitor thread in [`AgentDashboard::serve_forever`] drives it on the
/// fixed [`SLOT_PRUNE_INTERVAL_S`] schedule, so an abandoned slot - the
/// accepted retry no third POST ever revisits, the completion no
/// release observed - leaves on the next tick by the time fallback
/// alone.
pub struct RetryGuard {
    slots: Mutex<HashMap<String, Slot>>,
}

impl RetryGuard {
    pub fn new() -> RetryGuard {
        RetryGuard {
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// Check-and-reserve in one step (the race-free pair): `Some`
    /// rejects - a slot is pending and frees in that many seconds; `None`
    /// admits - the slot is recorded (or refreshed) under `now`. (The
    /// guard never marks its slots terminal - a release removes its
    /// slot at once (issue #115) - so the pending check reads only the
    /// stamp, and the janitor's prune rides [`Slot::updated_s`].)
    pub fn admit(&self, item: &str, now: f64, window_s: f64) -> Option<f64> {
        let mut slots = self.slots.lock().unwrap();
        if let Some(slot) = slots.get(item) {
            if now - slot.updated_s < window_s {
                return Some((window_s - (now - slot.updated_s)).max(1.0));
            }
        }
        slots.insert(item.to_string(), Slot::fresh(now));
        None
    }

    /// Clear `item`'s slot: after a failed request the retry is
    /// available again immediately (issue #115).
    pub fn release(&self, item: &str) {
        self.slots.lock().unwrap().remove(item);
    }

    /// The lifecycle prune (issue #176): drop every slot whose window
    /// has elapsed - the retention policy the janitor drives, and the
    /// only eviction an abandoned slot (a run completed externally, no
    /// release of its own) ever gets. Returns the count removed. The
    /// per-entry predicates are the pure policy's; nothing here gates
    /// on a count, a lease read or any other single condition.
    pub fn prune(&self, now: f64, window_s: f64) -> usize {
        let mut slots = self.slots.lock().unwrap();
        run_lifecycle::prune(&mut slots, now, window_s)
    }
}

impl Default for RetryGuard {
    fn default() -> Self {
        RetryGuard::new()
    }
}

// ---------------------------------------------------------------------
// Desktop-control channel (issue #1695)
//
// The loopback `serve` process owns one pull-based control channel for
// opening folders on the operator's desktop. There is deliberately no
// second IPC mechanism: the desktop app is a host that registers over
// this same listener, polls for pending commands, executes them in the
// foreground and reports the result. The server validates every path,
// records request and delivery spans, and returns a delivery status -
// a request never "succeeds" in the background (the issue's pitfall).
// ---------------------------------------------------------------------

/// One registered desktop host.
#[derive(Debug, Clone)]
pub struct DesktopHost {
    /// Stable id the host chose at registration.
    pub id: String,
    /// Human-readable host name (machine name at registration).
    pub name: String,
    /// Wall-clock second of the last heartbeat (registration or poll).
    pub seen_at: f64,
}

/// A queued open-folder command.
#[derive(Debug, Clone)]
pub struct DesktopCommand {
    pub id: String,
    /// Absolute path the operator asked to open.
    pub path: String,
    /// Operator identity recorded on the spans.
    pub operator: String,
    /// The item the request is bound to, when there is one.
    pub item: Option<String>,
    /// Wall-clock second the command was queued.
    pub queued_at: f64,
    /// Set once a poll has handed the command to a host (issue #1695):
    /// the command is claimed, so a later poll does not re-deliver it,
    /// and the host's result report finishes it.
    pub claimed: bool,
}

/// Server-side memory of the channel: hosts and pending commands.
#[derive(Default)]
pub struct DesktopRegistry {
    hosts: Mutex<Vec<DesktopHost>>,
    commands: Mutex<Vec<DesktopCommand>>,
}

/// A host is considered live for this many seconds after its last
/// registration or poll.
const HOST_LIVENESS_S: f64 = 90.0;

/// Commands older than this are dropped when handed out: a host that
/// never polled for this long is not coming back for the command.
const COMMAND_TTL_S: f64 = 120.0;

impl DesktopRegistry {
    pub fn new() -> DesktopRegistry {
        DesktopRegistry {
            hosts: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
        }
    }

    /// Register (or re-register, heartbeating) a host.
    pub fn register(&self, id: &str, name: &str, now: f64) {
        let mut hosts = self.hosts.lock().unwrap();
        match hosts.iter_mut().find(|host| host.id == id) {
            Some(host) => {
                host.name = name.to_string();
                host.seen_at = now;
            }
            None => hosts.push(DesktopHost {
                id: id.to_string(),
                name: name.to_string(),
                seen_at: now,
            }),
        }
    }

    /// The live hosts, oldest first. A host whose last heartbeat is
    /// older than [`HOST_LIVENESS_S`] is gone and filtered out.
    pub fn live_hosts(&self, now: f64) -> Vec<DesktopHost> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .filter(|host| now - host.seen_at <= HOST_LIVENESS_S)
            .cloned()
            .collect()
    }

    /// Re-stamp every registered host's liveness (issue #1695): a poll
    /// is a heartbeat, so a host that keeps polling never ages out.
    pub fn heartbeat_all(&self, now: f64) {
        let mut hosts = self.hosts.lock().unwrap();
        for host in hosts.iter_mut() {
            host.seen_at = now;
        }
    }

    /// Queue one open-folder command; returns its id.
    pub fn enqueue(&self, command: DesktopCommand) -> String {
        let id = command.id.clone();
        self.commands.lock().unwrap().push(command);
        id
    }

    /// Hand the first pending command to a polling host (FIFO, one per
    /// poll so the host reports the result before the next one);
    /// expired commands are dropped and their ids returned for logging.
    /// The command stays pending until the host reports its result, so
    /// the result route can still recognize it, but it is marked
    /// claimed: a later poll does not re-deliver it.
    pub fn claim_for_poll(&self, now: f64) -> (Vec<DesktopCommand>, Vec<String>) {
        let mut commands = self.commands.lock().unwrap();
        let mut dropped = Vec::new();
        commands.retain(|command| {
            if now - command.queued_at > COMMAND_TTL_S {
                dropped.push(command.id.clone());
                false
            } else {
                true
            }
        });
        let claimed = commands
            .iter_mut()
            .find(|command| !command.claimed)
            .map(|command| {
                command.claimed = true;
                command.clone()
            })
            .into_iter()
            .collect::<Vec<_>>();
        (claimed, dropped)
    }

    /// Drop a command after a host reported its execution result, and
    /// return the command it dropped so the delivery span can carry
    /// the item the request was bound to (issue #1695). `None` means
    /// the command was already finished or expired - the result route
    /// answers that as a conflict.
    pub fn finish_known(&self, command_id: &str) -> Option<DesktopCommand> {
        let mut commands = self.commands.lock().unwrap();
        commands
            .iter()
            .position(|command| command.id == command_id)
            .map(|index| commands.remove(index))
    }
}

// --------------------------------------------------- the session vault (#296)

/// The dashboard's session vault (issue #296): the credential and
/// session security layer's serve-side state.
///
/// It holds the configured master token (from
/// `AGENT_DASHBOARD_AUTH_TOKEN`, compared to presented bearers in
/// constant time through [`session_token_eq`]) and the
/// [`SessionManager`] of the minted session tokens. The session manager
/// is pure - time arrives as RFC 3339 parameters from the serve edge's
/// clock; the vault is the I/O-adjacent harness around it.
///
/// Master-key derivation for the sealed credential store
/// ([`SecureCredentialStore`]): no second environment variable is
/// introduced - the store's master key is a salted hash of the same
/// bearer token, so one configured secret governs both the wire gate
/// and the at-rest seal. Documented consequence: rotating the dashboard
/// token orphans entries sealed under the old one (the store reports
/// un-openable records, never a leak), and a fresh start of the
/// migration re-seals from the legacy registry if it is still readable.
pub struct SessionVault {
    /// The configured master token; empty when the gate is off.
    master: String,
    /// The minted session tokens.
    manager: std::sync::Mutex<SessionManager>,
    /// The process-global mint counter - one leg of the new session
    /// ids' entropy (the `RandomState` legs come from
    /// [`SessionVault::entropy_hex`]).
    mint_counter: std::sync::atomic::AtomicU64,
}

impl SessionVault {
    /// A vault over the (possibly empty) configured token.
    pub fn new(auth_token: &str) -> Self {
        Self {
            master: auth_token.to_string(),
            manager: std::sync::Mutex::new(SessionManager::new()),
            mint_counter: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Whether the bearer gate is armed.
    pub fn enabled(&self) -> bool {
        !self.master.is_empty()
    }

    /// The constant-time compare of a presented master value.
    pub fn master_matches(&self, presented: &str) -> bool {
        session_token_eq(presented, &self.master)
    }

    /// Whether this request carries the master token on the
    /// `Authorization` header (the mint/revoke endpoints answer only
    /// the master - a session cannot mint sessions).
    pub fn presents_master(&self, request: &Request) -> bool {
        match parse_bearer(request.header("authorization")) {
            BearerForm::Master(value) => self.master_matches(value),
            _ => false,
        }
    }

    /// The sealed store's master key (the salted hash of the vault's
    /// token - see the type's documentation for the consequence).
    pub fn sealed_store_key(&self) -> [u8; 32] {
        secrure_store_master_key(&self.master)
    }

    /// Mint one session token: `ttl_seconds` of life from `now` (RFC
    /// 3339 UTC), sealed store-side as the SHA-256 digest of a fresh
    /// opaque secret (the caller receives the secret exactly once).
    /// Returns the token (with seal applied) and the plaintext secret.
    /// The id and the secret are independent draws - an observer who
    /// sees the id (the cookie carries it) derives nothing about the
    /// secret.
    pub fn mint(&self, ttl_seconds: u64, now: &str) -> (SessionToken, String) {
        let counter = self
            .mint_counter
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let id_entropy = self.entropy_hex(counter, 1);
        let secret_entropy = self.entropy_hex(counter, 2);
        let mut manager = self.manager.lock().expect("the session manager");
        let issued = manager
            .issue_with_id(
                &format!("sess-{id_entropy}-{counter}"),
                &seal_digest(&secret_entropy),
                now,
                ttl_seconds,
            )
            .expect("a mint with a valid now instant and capped ttl");
        // The manager holds the seal; the caller hands the plaintext
        // secret to its client exactly once.
        (issued, secret_entropy)
    }

    /// Revoke one minted token by id. Returns whether it was found.
    pub fn revoke(&self, token_id: &str) -> bool {
        self.manager
            .lock()
            .expect("the session manager")
            .revoke(token_id)
    }

    /// The session manager's current generation (the vault bumps it
    /// with credential movements).
    pub fn generation(&self) -> u64 {
        self.manager
            .lock()
            .expect("the session manager")
            .generation()
    }

    /// Validate a presented (id, plaintext secret) pair against `now`
    /// the gate's session half: present the digest, compare in
    /// constant time inside the manager.
    pub fn session_rejection(
        &self,
        token_id: &str,
        secret: &str,
        now: &str,
    ) -> Option<TokenRejection> {
        let manager = self.manager.lock().expect("the session manager");
        manager.validate(token_id, &seal_digest(secret), now).err()
    }

    /// The manager's sealed record set (for introspection in tests).
    pub fn minted_records(&self) -> Vec<(String, String, String, String, u64, bool)> {
        self.manager
            .lock()
            .expect("the session manager")
            .sealed_records()
    }

    /// Two hex strings of combined `RandomState` entropy and the
    /// sequence counter - the session id and secret's randomness
    /// without any randomness crate (`RandomState` seeds from the
    /// thread's address-space state; two draws differ). `domain` keeps
    /// the id and secret draws independent of each other.
    fn entropy_hex(&self, counter: u64, domain: u64) -> String {
        use std::hash::{BuildHasher, Hasher};
        let state = std::collections::hash_map::RandomState::new();
        let mut first = state.build_hasher();
        first.write_u64(
            counter
                .rotate_left(17)
                .wrapping_add(domain.wrapping_mul(0x9E37_79B9_7F4A_7C15)),
        );
        let a = first.finish();
        let mut second = state.build_hasher();
        second.write_u64(counter.wrapping_mul(0x517C_C1B7_2722_0A95) ^ a ^ domain.rotate_left(9));
        let b = second.finish();
        format!("{a:016x}{b:016x}")
    }
}

/// The bearer gate (issue #296): with the dashboard's auth token
/// configured, every permitted (routed) request answers `401` unless
/// the `Authorization` header carries either the master token or a
/// valid `(sess-…, secret)` session pair. Returns the refusal body, or
/// `None` when the request is authenticated.
fn bearer_gate(sessions: &SessionVault, request: &Request) -> Option<Vec<u8>> {
    if !sessions.enabled() {
        return None;
    }
    let now = format_rfc3339_utc_secs(system_now_f64().floor() as u64);
    match parse_bearer(request.header("authorization")) {
        BearerForm::Master(presented) => {
            if sessions.master_matches(presented) {
                None
            } else {
                Some(unauthorized_401(
                    "unknown",
                    "the bearer credential does not match the dashboard's token",
                ))
            }
        }
        BearerForm::Session { token_id, secret } => sessions
            .session_rejection(token_id, secret, &now)
            .map(|rejection| unauthorized_401(rejection.code(), "the bearer session was refused")),
        BearerForm::Missing => Some(unauthorized_401(
            "missing",
            "no Authorization header - the dashboard requires `Authorization: Bearer <token>`",
        )),
        BearerForm::Malformed => Some(unauthorized_401(
            "malformed",
            "the Authorization header is not a usable `Bearer <token>` value",
        )),
    }
}

/// The bearer gate's refusal body: the API error shape plus a stable
/// `reason` code for audit trails (missing | malformed | unknown |
/// expired | revoked | stale_generation).
fn unauthorized_401(reason: &str, message: &str) -> Vec<u8> {
    send(
        401,
        json!({"error": "unauthorized", "reason": reason, "message": message})
            .to_string()
            .as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The master key of the sealed credential store: a salted hash of the
/// dashboard's bearer token (the derivation
/// [`SessionVault::sealed_store_key`] exposes).
fn secrure_store_master_key(auth_token: &str) -> [u8; 32] {
    let mut input = Vec::with_capacity(25 + auth_token.len());
    input.extend_from_slice(b"spiral/secure-credentials");
    input.push(0);
    input.extend_from_slice(auth_token.as_bytes());
    spiral_store::credentials::sha256(&input)
}

/// The startup migration (issue #296): when the gate is armed, the
/// legacy plaintext registry is sealed into the secure store and the
/// plaintext file is deleted. Failures are logged, never a refusal to
/// serve: the registry stays plaintext until the next start re-attempts
/// (the sealed store's generation only moves when sealing succeeds).
fn migrate_legacy_credentials_once(options: &Options) {
    if options.auth_token.is_empty() {
        return;
    }
    let home = resolve_home(options);
    let key = KeySource::Key(secrure_store_master_key(&options.auth_token));
    match migrate_legacy_api_credentials(&home, &key) {
        Ok(report) if report.missing => {}
        Ok(report) => {
            eprintln!(
                "spiral serve: credential migration: sealed {} entr{}, deleted the plaintext registry (generation {})",
                report.sealed,
                if report.sealed == 1 { "y" } else { "ies" },
                report.generation
            );
        }
        Err(_) => {
            failure_log::log_failure(&FailureMetadata::new("serve.credentials", -1, 0, 0));
        }
    }
}

/// The sealed store's answer for one presented `x-spiral-key`: the
/// post-migration resolution path (issue #296). The legacy registry
/// file resolves first (the pre-#296 behavior); when it does not hold
/// the key and the gate is armed, the sealed index answers. An
/// unusable store (no entries, a wrong key) is a miss - the caller's
/// existing 401 stands.
fn sealed_registry_credential(options: &Options, key: &str) -> Option<Credential> {
    if options.auth_token.is_empty() {
        return None;
    }
    let home = if options.home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(&options.home)
    };
    let store = SecureCredentialStore::new(
        &home,
        KeySource::Key(secrure_store_master_key(&options.auth_token)),
    );
    let payload = match store.retrieve(key) {
        Ok(Some(payload)) => payload,
        _ => return None,
    };
    let document: Value = serde_json::from_str(&payload).ok()?;
    Credential::parse(&document).ok()
}

/// POST /api/auth/sessions (issue #296): mint a session token from the
/// master token. The body may name `{"ttl_seconds": N}` (capped to the
/// 15-minute ceiling); the answer names the token id, its secret (the
/// only time the secret is visible), its instants, and hands the same
/// id out as the session cookie (HttpOnly, SameSite=Strict, capped
/// Max-Age) - the cookie is a convenience, never an authentication
/// (the middleware requires the bearer header regardless).
fn api_auth_session_mint(sessions: &SessionVault, request: &Request) -> Vec<u8> {
    if !sessions.presents_master(request) {
        return unauthorized_401(
            "master_required",
            "minting a session requires the dashboard's master token",
        );
    }
    let ttl = match serde_json::from_slice::<Value>(&request.body) {
        Ok(document) => document
            .get("ttl_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(MAX_TTL_SECONDS),
        Err(_) => {
            if request.body.is_empty() {
                MAX_TTL_SECONDS
            } else {
                return send(
                    400,
                    json!({"ok": false, "error": "invalid_body",
                        "message": "the session mint body must be JSON"})
                    .to_string()
                    .as_bytes(),
                    "application/json; charset=utf-8",
                );
            }
        }
    };
    let now = format_rfc3339_utc_secs(system_now_f64().floor() as u64);
    let (token, secret) = sessions.mint(ttl, &now);
    let ttl_effective = parse_rfc3339_utc_secs(&token.expires_at).unwrap_or(0)
        - parse_rfc3339_utc_secs(&token.issued_at).unwrap_or(0);
    let body = json!({
        "token_id": token.token_id,
        "secret": secret,
        "issued_at": token.issued_at,
        "expires_at": token.expires_at,
        "ttl_seconds": ttl_effective,
    });
    send_extra(
        200,
        body.to_string().as_bytes(),
        "application/json; charset=utf-8",
        &format!(
            "Set-Cookie: {}\r\n",
            session_cookie_set(&token.token_id, ttl_effective)
        ),
    )
}

/// POST /api/auth/sessions/revoke (issue #296): revoke one minted
/// session (the master token only; the body carries
/// `{"token_id": …}`).
fn api_auth_session_revoke(sessions: &SessionVault, request: &Request) -> Vec<u8> {
    if !sessions.presents_master(request) {
        return unauthorized_401(
            "master_required",
            "revoking a session requires the dashboard's master token",
        );
    }
    let token_id = serde_json::from_slice::<Value>(&request.body)
        .ok()
        .and_then(|document| {
            document
                .get("token_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let Some(token_id) = token_id else {
        return send(
            400,
            json!({"ok": false, "error": "invalid_body",
                "message": "the revoke body must carry a token_id"})
            .to_string()
            .as_bytes(),
            "application/json; charset=utf-8",
        );
    };
    send(
        200,
        json!({"ok": true, "revoked": sessions.revoke(&token_id), "token_id": token_id})
            .to_string()
            .as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The state of a pending reply (issue #1605): the four states of the
/// correlation-key fold - sending, confirmed, failed, superseded.
#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum PendingState {
    /// The reply is in flight, waiting for the host's confirmation.
    Sending,
    /// The host confirmed the reply (correlation key matched).
    Confirmed,
    /// The reply timed out without confirmation (30s stuck in Sending).
    Failed,
    /// The reply was superseded by a newer submission to the same target.
    Superseded,
}

impl PendingState {
    pub fn as_str(self) -> &'static str {
        match self {
            PendingState::Sending => "sending",
            PendingState::Confirmed => "confirmed",
            PendingState::Failed => "failed",
            PendingState::Superseded => "superseded",
        }
    }
}

/// One pending reply record (issue #1605): the correlation-key fold's
/// unit. The id is monotonic (`p1`, `p2`, ...), the correlation key is
/// `corr-{id}`, and the state tracks the fold's progress.
#[derive(Debug, Clone)]
pub struct PendingRecord {
    /// The monotonic record id (p1, p2, ...).
    pub id: String,
    /// The reply content (the text the operator submitted).
    pub content: String,
    /// The target this reply is addressed to (the correlation target).
    pub target: String,
    /// When the record was created (unix timestamp).
    pub created_ts: f64,
    /// The current state of the fold.
    pub state: PendingState,
}

impl PendingRecord {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "content": self.content,
            "target": self.target,
            "created_ts": self.created_ts,
            "state": self.state.as_str(),
        })
    }
}

/// The pending-replies store (issue #1605): tracks queued reply
/// submissions with correlation-key fold, timeout→failed, and retry-by-id.
///
/// Design:
/// - Monotonic id counter (p1, p2, ...) with correlation keys (corr-p1, ...).
/// - In-flight target map: one sending record per target; resubmit supersedes.
/// - Lazy timeout sweep (PENDING_TIMEOUT_S = 30.0): stuck-sending records
///   become failed on the next snapshot read; no background thread.
/// - Retry reuses the same record id and correlation key - no duplicate.
pub struct PendingReplies {
    /// All records, keyed by id.
    records: Mutex<HashMap<String, PendingRecord>>,
    /// The in-flight targets: target → record id currently sending.
    in_flight: Mutex<HashMap<String, String>>,
    /// The monotonic id counter (p1, p2, ...).
    next_id: Mutex<u64>,
}

const PENDING_TIMEOUT_S: f64 = 30.0;

impl PendingReplies {
    pub fn new() -> Self {
        PendingReplies {
            records: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
            next_id: Mutex::new(1),
        }
    }

    /// Submit a new reply. Returns the record id and correlation key.
    /// If the target already has an in-flight record, that record is
    /// superseded and the new one takes its place.
    pub fn submit(&self, target: &str, content: &str) -> (String, String) {
        let mut records = self.records.lock().unwrap();
        let mut in_flight = self.in_flight.lock().unwrap();
        let mut next_id = self.next_id.lock().unwrap();

        // Supersede any in-flight record for this target.
        if let Some(old_id) = in_flight.get(target) {
            if let Some(old_record) = records.get_mut(old_id) {
                old_record.state = PendingState::Superseded;
            }
        }

        let id = format!("p{}", *next_id);
        *next_id += 1;

        let record = PendingRecord {
            id: id.clone(),
            content: content.to_string(),
            target: target.to_string(),
            created_ts: system_now_f64(),
            state: PendingState::Sending,
        };

        records.insert(id.clone(), record);
        in_flight.insert(target.to_string(), id.clone());

        let correlation_key = format!("corr-{}", id);
        (id, correlation_key)
    }

    /// Settle a record by correlation key. Returns true if the record
    /// was found and settled, false otherwise.
    pub fn settle(&self, correlation_key: &str) -> bool {
        let mut records = self.records.lock().unwrap();
        let mut in_flight = self.in_flight.lock().unwrap();

        // Parse the correlation key to get the record id.
        let Some(id) = correlation_key.strip_prefix("corr-") else {
            return false;
        };

        if let Some(record) = records.get_mut(id) {
            if record.state == PendingState::Sending {
                record.state = PendingState::Confirmed;
                in_flight.remove(&record.target);
                return true;
            }
        }
        false
    }

    /// Retry a failed record by id. Returns the correlation key if the
    /// record was found and retried, None otherwise. The retry reuses
    /// the same id and correlation key - no duplicate content.
    pub fn retry(&self, id: &str) -> Option<String> {
        let mut records = self.records.lock().unwrap();
        let mut in_flight = self.in_flight.lock().unwrap();

        if let Some(record) = records.get_mut(id) {
            if record.state == PendingState::Failed {
                record.state = PendingState::Sending;
                record.created_ts = system_now_f64();
                in_flight.insert(record.target.clone(), id.to_string());
                return Some(format!("corr-{}", id));
            }
        }
        None
    }

    /// Snapshot all records, applying the lazy timeout sweep.
    pub fn snapshot(&self) -> Vec<Value> {
        let mut records = self.records.lock().unwrap();
        let now = system_now_f64();

        // Lazy timeout sweep: stuck-sending records become failed.
        for record in records.values_mut() {
            if record.state == PendingState::Sending && now - record.created_ts > PENDING_TIMEOUT_S
            {
                record.state = PendingState::Failed;
            }
        }

        records.values().map(|r| r.to_json()).collect()
    }
}

impl Default for PendingReplies {
    fn default() -> Self {
        Self::new()
    }
}

pub struct AgentDashboard {
    pub listener: TcpListener,
    pub options: Arc<Options>,
    /// The POST routes' pending-event guard (issue #115): the retry
    /// endpoint's double-submit protection.
    pub retry_guard: Arc<RetryGuard>,
    /// The desktop-control channel's host registry and command queue
    /// (issue #1695), shared with every connection.
    pub desktop_registry: Arc<DesktopRegistry>,
    /// The isolated-desktop provider manager (issue #1561): the
    /// startup detection, the factory's budgets, the live handles and
    /// the persisted state behind `GET /api/desktop` - and the
    /// reaper's owner across restarts.
    pub desktop_manager: Arc<crate::desktop::DesktopManager>,
    /// The per-item row locks (issue #2115): the single serialization
    /// point between an archival's guard evaluation and a manual
    /// start's append - one mutex per item, grown on demand, held only
    /// across the read-plan-append of each write.
    pub row_locks: Arc<RowLocks>,
    /// Per-agent-role error slot registry (issue #334): each agent's
    /// error is stored independently, preventing overwrite collisions.
    pub error_slots: Arc<crate::error_slots::ErrorSlotRegistry>,
    /// The bearer/session vault (issue #296): armed when the dashboard
    /// runs with `AGENT_DASHBOARD_AUTH_TOKEN`, inert otherwise.
    pub sessions: Arc<SessionVault>,
    /// The run event hub (issue #2029): one bounded pipeline per streamed
    /// work item, fed by the watcher and drained by the live streams.
    pub events: Arc<RunEventHub>,
    /// The client state (issue #1644): the resolved client bundle state
    /// (verified, unverified, or unavailable) with its version stamp.
    pub client: Arc<ClientState>,
    /// The pending-replies store (issue #1605): tracks queued reply
    /// submissions with correlation-key fold, timeout→failed, and retry-by-id.
    pub pending_replies: Arc<PendingReplies>,
    /// The operation registry (issue #1599): the in-memory record store
    /// behind the operation-handle API - enqueue returns a handle, the
    /// caller polls until the state settles.
    pub operations: Arc<OperationRegistry>,
    /// The typed payload adapters (issue #1599): one builder per
    /// operation class, registered once and shared by every worker.
    pub adapters: Arc<AdapterTable>,
    /// Boots the event watcher exactly once, on the first accept loop.
    watch_once: Once,
}

/// The per-item row locks (issue #2115). The archival's idle-work
/// guards are only honest when they are evaluated inside the same lock
/// a manual start takes for its own read-plan-append: without the
/// lock, a passing guard can race a force-start that begins the same
/// instant. The map grows per item string; each item's mutex is
/// clonable so one waiter holds the item and nobody else.
pub struct RowLocks {
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl RowLocks {
    pub fn new() -> RowLocks {
        RowLocks {
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// The item's lock, taken for the critical section the caller
    /// guards with the returned `MutexGuard`.
    pub fn lock(&self, key: &str) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().unwrap();
        locks
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

impl Default for RowLocks {
    fn default() -> Self {
        RowLocks::new()
    }
}

/// The runner image registry's startup check (issue #282): read
/// `<home>/runner_images.json` when it exists, refuse a malformed or
/// incomplete manifest (the OSError-parity startup refusal), and
/// return the model-catalog discovery warnings - one per provider the
/// pinned CLI version falls below the catalog minimum for. An absent
/// manifest is an empty registry: no warnings, no refusal.
pub fn runner_image_startup(home: &Path) -> Result<Vec<String>, String> {
    let path = home.join("runner_images.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(Vec::new()); // absent registry: nothing pinned yet
    };
    let manifest = spiral_core::version_registry::parse_manifest(&text)
        .map_err(|error| format!("runner_images.json: {error}"))?;
    Ok(spiral_core::version_registry::catalog_warnings(&manifest))
}

impl AgentDashboard {
    /// Binds (bind, port) after refusing foreign binds (exit 2).
    pub fn new(bind: &str, port: i64, options: Options) -> Result<AgentDashboard, StartError> {
        let bind =
            resolve_bind_result(bind).map_err(|_| StartError::ForeignBind(bind.to_string()))?;
        if !(0..=65535).contains(&port) {
            return Err(StartError::OSError(format!(
                "port {} is out of range (use 0 to 65535)",
                port
            )));
        }
        let mut bound_opts = options.clone(); // Python: self.options = dict(options)
        bound_opts.bind = bind.clone();
        // The runner image registry's startup check (issue #282): a
        // malformed manifest refuses the start, discovery warnings are
        // printed once at startup.
        let warnings =
            runner_image_startup(&resolve_home(&bound_opts)).map_err(StartError::OSError)?;
        for warning in &warnings {
            eprintln!("{warning}");
        }
        let listener = match TcpListener::bind((bind.as_str(), port as u16)) {
            Ok(l) => l,
            Err(e) => {
                // Issue #1496: when the user explicitly requested a port,
                // a bind failure is a hard error naming the port and reason,
                // never a silent fallback to ephemeral.
                if bound_opts.requested_port != 0 {
                    return Err(StartError::PortBindFailed {
                        port: bound_opts.requested_port,
                        reason: e.to_string(),
                    });
                }
                // Ephemeral/default path: fall through to OSError as before.
                return Err(StartError::OSError(format!("{}", e)));
            }
        };

        // Issue #1496: persist the port when it was explicitly requested.
        // This allows the port to survive restarts without requiring the flag.
        if bound_opts.requested_port != 0 {
            let home = resolve_home(&bound_opts);
            if let Ok(actual_port) = listener.local_addr() {
                write_persisted_port(&home, actual_port.port());
            }
        }

        // The credential/session security layer (issue #296): the
        // vault is built whether or not the gate is armed (it stays
        // inert until a token is configured), and the legacy plaintext
        // registry migrates exactly once per start - sealed into the
        // secure store, the plaintext file deleted - before any
        // request can read it.
        let sessions = Arc::new(SessionVault::new(&bound_opts.auth_token));
        migrate_legacy_credentials_once(&bound_opts);
        // The isolated-desktop provider manager (issue #1561): the
        // budgets come from the factory root's definitions (the
        // fail-soft path - a factory that cannot load - falls back to
        // the factory defaults), the startup detection runs once per
        // daemon start and is logged verbatim, and every VM the store
        // still remembers from a previous life is reaped.
        let desktop_manager = desktop_manager_for(&bound_opts);
        // The guarded store initialization (issue #290): where a store
        // home already stands (an explicitly configured one - the
        // deployment exports SPIRAL_HOME; an empty option means the
        // store is opened lazily per request, exactly as before),
        // open it and run the schema migrations under startup
        // recovery - a stale schema is classified, backed up and
        // rebuilt exactly once, so the daemon serves where the bare
        // open would leave it down. A failure is logged, never a
        // refusal to serve: the degraded routes read what they can.
        if !bound_opts.home.is_empty() {
            let store_home = std::path::PathBuf::from(&bound_opts.home);
            if store_home.join("traces").exists() {
                match spiral_store::startup_recovery::guarded_open(&store_home) {
                    Ok(startup) => {
                        if let Some(report) = startup.recovered {
                            eprintln!(
                                "spiral serve: startup-recovery: {}",
                                serde_json::json!({
                                    "reset": true,
                                    "original_error": report.original_error,
                                    "backup": report.backup.display().to_string(),
                                    "salvaged": report.salvaged,
                                    "salvage_errors": report.salvage_errors,
                                })
                            );
                        }
                    }
                    Err(_) => {
                        failure_log::log_failure(&FailureMetadata::new("serve.store", -1, 0, 0));
                    }
                }
            }
        }
        Ok(AgentDashboard {
            listener,
            options: Arc::new(bound_opts.clone()),
            retry_guard: Arc::new(RetryGuard::new()),
            desktop_registry: Arc::new(DesktopRegistry::new()),
            desktop_manager,
            row_locks: Arc::new(RowLocks::new()),
            error_slots: Arc::new(crate::error_slots::ErrorSlotRegistry::new()),
            sessions,
            events: Arc::new(RunEventHub::new()),
            client: Arc::new(client_state(&bound_opts)),
            pending_replies: Arc::new(PendingReplies::new()),
            operations: Arc::new(OperationRegistry::new()),
            adapters: Arc::new(build_adapter_table(&bound_opts)),
            watch_once: Once::new(),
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

    /// serve_forever: one detached thread per connection (daemon_threads),
    /// plus the run-slot janitor (issue #176): a thread on the fixed
    /// [`SLOT_PRUNE_INTERVAL_S`] schedule whose tick prunes the guard's
    /// in-memory run slots unconditionally - never gated on an
    /// expired-lease count or any other single metric - so entries
    /// their run completed externally (no release ever arrived) leave
    /// by the time fallback and the process's memory tracks the work it
    /// is serving, not every entry it has ever served.
    pub fn serve_forever(&self) {
        let guard = Arc::clone(&self.retry_guard);
        let _ = std::thread::Builder::new()
            .name("serve/janitor".to_string())
            .spawn(move || loop {
                std::thread::sleep(SLOT_PRUNE_INTERVAL_S);
                let pruned = guard.prune(system_now_f64(), RETRY_GUARD_WINDOW_S);
                if pruned > 0 {
                    eprintln!("spiral serve: the janitor pruned {pruned} expired run slot(s)");
                }
            });
        // The run event watcher (issue #2029): boots once, publishes the
        // tracked items' state-fold and span events to the live streams.
        // The worktree watcher (issue #1567) boots on the same guard: it
        // scans each live run's worktree raw and publishes the debounced
        // write batch as one KIND_WORKTREE event to that run's stream.
        self.watch_once.call_once(|| {
            let hub = Arc::clone(&self.events);
            std::thread::spawn(move || run_event_watcher(hub));
            let hub = Arc::clone(&self.events);
            std::thread::spawn(move || worktree_watch_thread(hub));
        });
        for stream in self.listener.incoming() {
            match stream {
                Ok(s) => {
                    let opts = Arc::clone(&self.options);
                    let guard = Arc::clone(&self.retry_guard);
                    let registry = Arc::clone(&self.desktop_registry);
                    let row_locks = Arc::clone(&self.row_locks);
                    let sessions = Arc::clone(&self.sessions);
                    let events = Arc::clone(&self.events);
                    let client = Arc::clone(&self.client);
                    let pending_replies = Arc::clone(&self.pending_replies);
                    let operations = Arc::clone(&self.operations);
                    let adapters = Arc::clone(&self.adapters);
                    let desktop_manager = Arc::clone(&self.desktop_manager);
                    std::thread::spawn(move || {
                        handle_conn(
                            s,
                            &opts,
                            &guard,
                            &registry,
                            &row_locks,
                            &sessions,
                            events,
                            &client,
                            &pending_replies,
                            &operations,
                            &adapters,
                            &desktop_manager,
                        )
                    });
                }
                Err(_) => continue,
            }
        }
    }
}

/// Issue #304: the response-boundary redaction - free-form text bodies
/// (`application/json`, `text/plain`) that decode as UTF-8 are scanned
/// for secret-shaped tokens; everything else (binary, encoded, other
/// charsets) passes through byte-identical. The token charsets exclude
/// `"` and `\`, so redacting already-serialised JSON text cannot break
/// the document.
fn redact_body(body: &[u8], ctype: &str) -> Vec<u8> {
    redact_body_with(body, ctype, None)
}

/// `redact_body` plus live filled-value scrubbing: `None` scrubs with the
/// process-wide live registry (production `spiral serve`), `Some` scrubs
/// with a caller-supplied matcher (keeps unit tests off global state).
fn redact_body_with(
    body: &[u8],
    ctype: &str,
    scrubber: Option<&spiral_core::filled_values::Scrubber>,
) -> Vec<u8> {
    let is_json = ctype.starts_with("application/json");
    let is_text = ctype.starts_with("text/plain");
    if !(is_json || is_text) {
        return body.to_vec();
    }
    match std::str::from_utf8(body) {
        Ok(text) => {
            let redacted = spiral_core::redact::redact(text);
            let clean = match scrubber {
                Some(s) => s.scrub(&redacted),
                None => spiral_core::filled_values::scrub_live(&redacted),
            };
            clean.into_bytes()
        }
        Err(_) => body.to_vec(),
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

// ------------------------------------------------- approval gates (#3370)

fn options_home_path(options: &Options) -> PathBuf {
    if options.home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(&options.home)
    }
}

fn gate_api_json(code: u16, value: Value) -> Vec<u8> {
    send(
        code,
        value.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

fn gate_body_object(request: &Request) -> Result<serde_json::Map<String, Value>, Vec<u8>> {
    if request.too_large {
        return Err(gate_api_json(
            413,
            serde_json::json!({"error": "body_too_large", "message": "request body is over the size cap"}),
        ));
    }
    match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(gate_api_json(
            400,
            serde_json::json!({"error": "bad_body", "message": "body must be one JSON object"}),
        )),
    }
}

fn gate_work_item_of(map: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["work_item", "item", "key"] {
        if let Some(v) = map.get(key) {
            if let Some(s) = v.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
            if let (Some(o), Some(r), Some(i)) = (
                v.get("owner").and_then(Value::as_str),
                v.get("repo").and_then(Value::as_str),
                v.get("issue").and_then(Value::as_u64),
            ) {
                return Some(format!("{o}/{r}#{i}"));
            }
        }
    }
    if let (Some(o), Some(r), Some(i)) = (
        map.get("owner").and_then(Value::as_str),
        map.get("repo").and_then(Value::as_str),
        map.get("issue").and_then(Value::as_u64),
    ) {
        return Some(format!("{o}/{r}#{i}"));
    }
    None
}

/// GET `/api/approvals` (and `/api/gates`): pending gate requests plus
/// every live registry entry, with `awaiting-approval`, `stale` and
/// `stop-pending` lists broken out for the dashboard.
fn api_approvals(options: &Options) -> Vec<u8> {
    let home = options_home_path(options);
    let gates = GateManager::new(&home).list_pending();
    let entries: Vec<spiral_store::run_registry::RunEntry> = RunRegistry::shared(&home)
        .map(|r| r.list_fresh())
        .unwrap_or_default();
    let runs: Vec<Value> = entries
        .iter()
        .filter(|e| e.state != RunState::Stopped)
        .map(spiral_store::run_registry::RunEntry::to_json)
        .collect();
    let awaiting: Vec<Value> = entries
        .iter()
        .filter(|e| e.state == RunState::AwaitingApproval)
        .map(spiral_store::run_registry::RunEntry::to_json)
        .collect();
    let stop_pending: Vec<Value> = entries
        .iter()
        .filter(|e| e.stop_pending)
        .map(spiral_store::run_registry::RunEntry::to_json)
        .collect();
    let stale: Vec<Value> = entries
        .iter()
        .filter(|e| e.stale)
        .map(spiral_store::run_registry::RunEntry::to_json)
        .collect();
    gate_api_json(
        200,
        serde_json::json!({
            "approvals": gates,
            "awaiting_approval": awaiting,
            "runs": runs,
            "stop_pending": stop_pending,
            "stale": stale,
        }),
    )
}

/// GET `/api/run-registry`: full run-slot view including stop-pending and stale.
fn api_run_registry(options: &Options) -> Vec<u8> {
    match RunDispatcher::for_home(options_home_path(options)) {
        Ok(d) => gate_api_json(200, d.fleet_view()),
        Err(e) => gate_api_json(
            500,
            serde_json::json!({"error": "registry_error", "message": e.to_string()}),
        ),
    }
}

/// POST `/api/approvals/decision` — body `{ "item": "owner/repo#N",
/// "decision": "approve"|"deny", "reason"?: "..." }` (also accepts
/// `work_item` or `gate_id`). Writes the decision into the gate's unique
/// answers file and records the `gate-resume`/`gate-deny` span so the
/// work-item fold moves to `building` or `failed` immediately even if the
/// polling gate lives in another process.
fn api_approval_decision(options: &Options, request: &Request) -> Vec<u8> {
    let map = match gate_body_object(request) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let decision = map
        .get("decision")
        .or_else(|| map.get("action"))
        .and_then(Value::as_str)
        .and_then(GateDecision::parse)
        .or_else(|| {
            map.get("approved").and_then(Value::as_bool).map(|b| {
                if b {
                    GateDecision::Approve
                } else {
                    GateDecision::Deny
                }
            })
        });
    let Some(decision) = decision else {
        return gate_api_json(
            400,
            serde_json::json!({"error": "bad_decision", "message": "decision must be 'approve' or 'deny'"}),
        );
    };
    let gate_id = map
        .get("gate_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let item = gate_work_item_of(&map);
    let target = gate_id.clone().or_else(|| item.clone());
    let Some(target) = target else {
        return gate_api_json(
            400,
            serde_json::json!({"error": "item_required", "message": "item or gate_id is required"}),
        );
    };
    let note = map
        .get("reason")
        .or_else(|| map.get("note"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let home = options_home_path(options);
    let mgr = GateManager::new(&home);
    let found_gate = mgr.find_gate(&target).ok().flatten();
    let delivered = mgr.submit_decision(&target, decision, note.as_deref());

    // Also record the span transition immediately (deduped with the gate's
    // own wake-up span by deterministic id).
    let work_item_str = found_gate
        .as_ref()
        .map(|g| g.work_item.clone())
        .or_else(|| item.clone())
        .unwrap_or_default();
    let mut recorded_span = false;
    if ItemRef::parse(&work_item_str).is_ok() {
        if let Ok(store) = TraceStore::open(&home) {
            let run = found_gate.as_ref().and_then(|g| g.run);
            let prompt = GatePrompt {
                work_item: work_item_str.clone(),
                run,
                reason: note.clone().unwrap_or_default(),
                pattern: None,
                timeout: None,
            };
            recorded_span = spiral_exec::approval_gate::append_gate_decision_span(
                &store,
                &prompt,
                decision,
                note.as_deref(),
                found_gate
                    .as_ref()
                    .map(|g| g.gate_id.as_str())
                    .unwrap_or("manual-decision"),
            );
        }
    }

    if let Ok(registry) = RunRegistry::shared(&home) {
        match decision {
            GateDecision::Approve => {
                let _ = registry.set_state(
                    &work_item_str,
                    RunState::Running,
                    Some("approved".to_string()),
                    epoch_now(),
                );
            }
            GateDecision::Deny => {
                let _ = registry.set_state(
                    &work_item_str,
                    RunState::Failed,
                    Some("approval-denied".to_string()),
                    epoch_now(),
                );
                let _ = registry.release(&work_item_str);
            }
        }
    }

    match delivered {
        Ok(true) => gate_api_json(
            200,
            serde_json::json!({
                "ok": true,
                "delivered_to_gate": true,
                "span_recorded": recorded_span,
                "decision": decision.as_str(),
            }),
        ),
        Ok(false) if recorded_span => gate_api_json(
            200,
            serde_json::json!({
                "ok": true,
                "delivered_to_gate": false,
                "span_recorded": true,
                "decision": decision.as_str(),
            }),
        ),
        Ok(false) => gate_api_json(
            404,
            serde_json::json!({"error": "gate_not_found", "message": "no pending approval gate matched this item"}),
        ),
        Err(e) => gate_api_json(
            500,
            serde_json::json!({"error": "io_error", "message": e.to_string()}),
        ),
    }
}

fn gate_confirm_stop(options: &Options, request: &Request) -> Vec<u8> {
    let map = match gate_body_object(request) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(item) = gate_work_item_of(&map) else {
        return gate_api_json(
            400,
            serde_json::json!({"error": "item_required", "message": "item or work_item is required"}),
        );
    };
    match RunRegistry::shared(options_home_path(options)).and_then(|r| r.confirm_stop(&item)) {
        Ok(cleared) => gate_api_json(
            200,
            serde_json::json!({"ok": true, "cleared": cleared, "work_item": item}),
        ),
        Err(e) => gate_api_json(
            500,
            serde_json::json!({"error": "io_error", "message": e.to_string()}),
        ),
    }
}

fn gate_request_stop(options: &Options, request: &Request, acknowledge: bool) -> Vec<u8> {
    let map = match gate_body_object(request) {
        Ok(m) => m,
        Err(resp) => return resp,
    };
    let Some(item) = gate_work_item_of(&map) else {
        return gate_api_json(
            400,
            serde_json::json!({"error": "item_required", "message": "item or work_item is required"}),
        );
    };
    let registry = match RunRegistry::shared(options_home_path(options)) {
        Ok(r) => r,
        Err(e) => {
            return gate_api_json(
                500,
                serde_json::json!({"error": "registry_error", "message": e.to_string()}),
            )
        }
    };
    let res = if acknowledge {
        registry.acknowledge_stop(&item, epoch_now())
    } else {
        registry.request_stop(&item, epoch_now())
    };
    match res {
        Ok(Some(entry)) => {
            gate_api_json(200, serde_json::json!({"ok": true, "run": entry.to_json()}))
        }
        Ok(None) => gate_api_json(
            404,
            serde_json::json!({"error": "run_not_found", "message": "no run entry for this work item"}),
        ),
        Err(e) => gate_api_json(
            500,
            serde_json::json!({"error": "io_error", "message": e.to_string()}),
        ),
    }
}

fn send(code: u16, body: &[u8], ctype: &str) -> Vec<u8> {
    send_extra(code, body, ctype, "")
}

fn send_extra(code: u16, body: &[u8], ctype: &str, extra_headers: &str) -> Vec<u8> {
    // Issue #304: the response-boundary redaction - free-form text
    // bodies (`application/json`, `text/plain`) that decode as UTF-8
    // are scanned for secret-shaped tokens before anything else reads
    // the body; everything else (binary, encoded, other charsets)
    // passes through byte-identical. The token charsets exclude `"` and
    // `\`, so redacting an already-serialised JSON document cannot
    // break it - the sealed envelope below (issue #292) then parses the
    // redacted document exactly as a client would.
    let body = redact_body(body, ctype);
    // The response envelope (issue #292): every JSON body this server
    // answers carries its schema version - sealed here, at the one
    // funnel every route shares, so a client can always read what it is
    // talking to. A body that already names a version (the manifest
    // exchange keeps its negotiated stamp) is left exactly as it is; a
    // body that is not JSON or not object-shaped passes through
    // untouched (fail-soft: the envelope never invents a parse failure
    // the route did not make, and non-object bodies keep their shape).
    let body: std::borrow::Cow<[u8]> = if ctype.starts_with("application/json") {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => match serde_json::to_vec(&spiral_core::contract::seal(value)) {
                Ok(sealed) => std::borrow::Cow::Owned(sealed),
                Err(_) => std::borrow::Cow::Borrowed(&body),
            },
            Err(_) => std::borrow::Cow::Borrowed(&body),
        }
    } else {
        std::borrow::Cow::Borrowed(&body)
    };
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Content Too Large",
        422 => "Unprocessable Entity",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        // The user-state store's busy (issue #297): a lock held by
        // another writer is a retryable service state, not an error.
        503 => "Service Unavailable",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.0 {} {}\r\nServer: {}\r\nDate: {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{}\r\n",
        code,
        reason,
        SERVER_VERSION,
        http_date(system_now_f64()),
        ctype,
        body.len(),
        extra_headers,
    );
    let mut out = head.into_bytes();
    out.extend_from_slice(&body);
    out
}

/// The classified answer for a refused resource reference (issue #282):
/// the API error classification layer maps a malformed or unknown
/// reference to the not-found status - never a 500 and no longer a
/// plain 400 - with the stable `error` code the dashboards aggregate
/// on (`invalid_key`, `not_found`, `internal`).
fn classified_error_response(error: &spiral_core::api_error::ApiError) -> Vec<u8> {
    let status = spiral_core::api_error::classify(error);
    send(
        status.status,
        serde_json::json!({"error": status.code, "message": status.message})
            .to_string()
            .as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The fallback page served when no client is available (issue #1644):
/// loud and distinguishable, never a silent empty serve.
fn client_unavailable_page(reason: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<title>spiral · client unavailable</title>
<style>
:root{{--bg:#0d1117;--panel:#161b22;--line:#21262d;--txt:#c9d1d9;--dim:#8b949e;--warn:#d29922}}
body{{margin:0;background:var(--bg);color:var(--txt);font:14px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",Helvetica,Arial,sans-serif}}
main{{max-width:40rem;margin:18vh auto;padding:2rem;background:var(--panel);border:1px solid var(--line);border-radius:8px}}
h1{{font-size:1.2rem;margin:0 0 .75rem;color:var(--warn)}}
code{{background:var(--bg);padding:.1rem .3rem;border-radius:4px}}
.dim{{color:var(--dim)}}
</style></head>
<body><main>
<h1>client unavailable</h1>
<p>This server was built without an embedded web client and none was supplied.</p>
<p class="dim">Reason: <code>{}</code></p>
<p class="dim">The API is still served: <code>GET /api/lifecycle</code>,
<code>GET /api/client</code> (reports <code>client: unavailable</code>).</p>
</main></body></html>
"#,
        reason
    )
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
/// with any `?query` on it; the route splits it), and - for a POST - the
/// body as it arrived after the head (capped; `too_large` when the
/// declared `Content-Length` exceeds [`RETRY_BODY_CAP`], the body unread).
pub struct Request {
    pub method: String,
    pub path: String,
    pub body: Vec<u8>,
    pub too_large: bool,
    /// Every header line of the request head, in order, names
    /// lowercased (issue #124): repeated header names appear once per
    /// occurrence - the authz scope collection reads them all, never
    /// only the first.
    pub headers: Vec<(String, String)>,
}

impl Request {
    /// Every occurrence of one header (names compared ASCII-case
    /// insensitively), values as-sent: the merge rule of
    /// `spiral-core::authz` applies over these.
    pub fn header_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    /// The first occurrence of a header (handshake tokens like
    /// `Sec-WebSocket-Key` are single-valued).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.header_all(name).into_iter().next()
    }

    /// Was this request a WebSocket upgrade (an `Upgrade: websocket`
    /// header, RFC 6455 §4.2.1)? The stream route answers 400 without
    /// the handshake tokens.
    pub fn websocket_upgrade(&self) -> bool {
        self.header_all("upgrade")
            .iter()
            .any(|value| value.eq_ignore_ascii_case("websocket"))
    }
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
    // A head cut short is refused: the headers that name a foreign page
    // could be the ones missing.
    let head_end = find_subslice(&head, b"\r\n\r\n")? + 4;
    let text = String::from_utf8_lossy(&head[..head_end]);
    let line_end = text.find("\r\n").unwrap_or(text.len());
    let mut parts = text[..line_end].split_whitespace();
    let method = parts.next()?.to_string();
    let raw_path = parts.next()?.to_string();
    // Every header line in order (issue #124): names lowercased, values
    // trimmed. Repeated names stay - the scope collection reads them all.
    let headers: Vec<(String, String)> = text[line_end..]
        .lines()
        .skip(1)
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
        })
        .collect();
    let mut request = Request {
        method,
        path: raw_path,
        body: Vec::new(),
        too_large: false,
        headers,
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
                break; // the client stopped early - the body is what it sent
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

/// GET /api/lifecycle - never crash the server on bad data. With
/// `?group_by=owner` the payload's `recent_runs` / `in_flight` / `queue`
/// arrive as owner sections (issue #360), resolved in ONE batched lookup
/// against the account directory; anything else (including no param)
/// groups by status - zero owner lookups.
fn api_lifecycle(options: &Options, query: &str, client: &Arc<ClientState>) -> Vec<u8> {
    let now = system_now_f64();
    let payload = match std::panic::catch_unwind(|| collect_payload(options)) {
        Ok(p) => p,
        Err(_) => payload_error(now, "RuntimeError: payload build panicked"),
    };
    let params = parse_query(query);
    let group_by = query_param(&params, "group_by").unwrap_or_default();
    let payload = if group_by == "owner" {
        group_payload_by_owner(options, payload)
    } else {
        // The fallback flag is stamped without any owner work - the
        // status grouping (the payload's native shape) needs no lookup.
        let mut p = payload;
        if let Some(o) = p.as_object_mut() {
            o.insert("grouped_by".into(), Value::String("status".into()));
            o.insert("client".into(), client.to_json());
        }
        p
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The owner-grouped variant of the lifecycle payload (issue #360): the
/// account directory of the spiral home is read once, and the DISTINCT
/// owner ids of the payload are resolved in a single batched pass. An
/// id the directory cannot resolve reads back as the raw id string; a
/// home that cannot be read at all degrades every id the same way - the
/// grouping still ships, items are never dropped.
fn group_payload_by_owner(options: &Options, payload: Value) -> Value {
    let home = if options.home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(&options.home)
    };
    let accounts: Vec<OwnerAccount> =
        match spiral_store::owner_directory::OwnerDirectory::open(&home) {
            Ok(directory) => directory.accounts().unwrap_or_default(),
            Err(_) => Vec::new(),
        };
    let directory = OwnerAccountDirectory::build(accounts).ok();
    // The batched pass: one call, every distinct id at once. An
    // unresolved id keeps its raw spelling (the caller's fallback).
    let lookup = move |ids: &[String]| -> Vec<String> {
        ids.iter()
            .map(|id| match &directory {
                Some(directory) => directory
                    .resolve(id)
                    .map(|identity| {
                        let name = directory
                            .account_by_email(&identity.email)
                            .map(|a| a.display_name.clone())
                            .unwrap_or_else(|| identity.email.clone());
                        spiral_core::lifecycle::with_self_suffix(&name, None)
                    })
                    .unwrap_or_else(|_| id.clone()),
                None => id.clone(),
            })
            .collect()
    };
    spiral_core::lifecycle::group_lifecycle(payload, "owner", &lookup)
}

/// GET /api/running_agents (issue #1709) - the single source of truth for
/// the live active-agent count. One fold of the lifecycle payload's
/// `in_flight` runs and `stream.health` plus the work-item state fold's
/// running states, stamped with a monotonically increasing revision, so
/// the egui count indicator, the agent sheet, and the CLI in-flight tables
/// all read the same snapshot and can never disagree (pitfall 1). Never
/// crash the server on bad data.
fn api_running_agents(options: &Options) -> Vec<u8> {
    let now = system_now_f64();
    let body = match std::panic::catch_unwind(|| running_agents_payload(options, now)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "revision": 0,
            "count": 0,
            "agents": [],
            "stream_health": "unknown",
            "built_at": now,
            "error": "RuntimeError: running-agents build panicked",
        }),
    };
    send(
        200,
        body.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// Fold the lifecycle payload and the work-item states into the running
/// snapshot (issue #1709). Server layer: all I/O here; the fold is the
/// pure [`spiral_core::running::RunningAgentSource::snapshot`]. The
/// revision is served per-process from a single shared source so the
/// endpoint's revision sequence is monotonic for every client.
fn running_agents_payload(options: &Options, now: f64) -> Value {
    use std::sync::atomic::{AtomicU64, Ordering};
    static REVISION: AtomicU64 = AtomicU64::new(0);
    let revision = REVISION.fetch_add(1, Ordering::Relaxed) + 1;

    let lifecycle = collect_payload(options);
    // The work-item states: fold each item's spans (the same read
    // /api/workitems does) and keep only the running ones.
    let mut states: Vec<(String, String)> = Vec::new();
    if let Ok(store) = TraceStore::open(spiral_home()) {
        if let Ok(items) = store.list_items() {
            for item in items {
                let trace = store.read_item(&item);
                let view = spiral_core::state::fold(&trace.spans);
                let Some(state) = view.state else { continue };
                let Some(phase) = spiral_core::running::phase_of_state(state) else {
                    continue;
                };
                let Some(agent_id) = view.item.as_ref().map(ToString::to_string) else {
                    continue;
                };
                states.push((agent_id, phase.to_string()));
            }
        }
    }
    let snapshot = spiral_core::running::RunningAgentSource::new()
        .snapshot_with_revision(revision, now, &lifecycle, &states);
    let mut body = snapshot.to_json();
    if let Some(o) = body.as_object_mut() {
        o.insert(
            "owners".into(),
            run_owners(&spiral_home(), &snapshot.agents),
        );
    }
    body
}

/// Who holds each running item, read from the run ownership ledger (issue
/// #4995). A read only: it never claims. A record outlives its run, so only
/// running items are listed. `null` when the ledger cannot be read, which is
/// not the same as nobody holding anything.
fn run_owners(home: &Path, agents: &[spiral_core::running::RunningAgent]) -> Value {
    let Ok(ledger) = spiral_store::run_ownership::OwnershipStore::new(home).load() else {
        return Value::Null;
    };
    let owners = agents.iter().filter_map(|agent| {
        let record = ledger.items.get(&agent.agent_id)?.record.as_ref()?;
        Some(serde_json::json!({
            "item": agent.agent_id,
            "run": record.run,
            "epoch": record.epoch,
            "holder": record.holder,
            "claimed_iso": lifecycle::iso(Some(record.claimed_at as f64)),
        }))
    });
    Value::Array(owners.collect())
}

/// GET /api/workitems (ADR-0001 F4) - never crash the server on bad data.
///
/// The `?status=` filter (issue #189): one or more item-state words
/// (`?status=archived,closed` - comma-separated, or repeated params)
/// narrow the payload to rows folded in those states, an archived item
/// included whenever it is asked for. No filter serves the whole board,
/// every state included - an archived item is never dropped from the
/// default read. An unparsable word is a 400 naming the spellings.
fn api_workitems(options: &Options, credential: &RequestCredential, query: &str) -> Vec<u8> {
    let status_filter = match parse_status_filter(query) {
        Ok(status_filter) => status_filter,
        Err(message) => {
            return send(
                400,
                serde_json::json!({"error": "bad_status", "message": message})
                    .to_string()
                    .as_bytes(),
                "application/json; charset=utf-8",
            )
        }
    };
    let home = options.home.clone();
    let mut payload = match std::panic::catch_unwind(|| workitems_payload(&home)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "items": [],
            "parse_errors": 0,
            "error": "RuntimeError: workitems build panicked",
        }),
    };
    // The status filter (issue #189): rows folded in one of the asked
    // states survive, everything else leaves the payload.
    if let Some(wanted) = &status_filter {
        filter_status(&mut payload, wanted);
    }
    recheck_cli_updates(&mut payload, &options.factory_root_path());
    // The scoped field gate (issue #124): the optional task and
    // role/creator fields ship only to callers holding the field scope.
    gate_provenance(&mut payload, credential);
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// A card offered against an older minimum is withdrawn (issue #5060).
/// An unloadable factory leaves the cards as they are.
fn recheck_cli_updates(payload: &mut Value, root: &std::path::Path) {
    let Some(rows) = payload.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    let mut factory = None;
    for row in rows {
        let repo = row
            .get("item")
            .and_then(Value::as_str)
            .and_then(|item| item.split_once('#'))
            .map(|(repo, _)| repo.to_string());
        let (Some(repo), Some(slot)) = (repo, row.get_mut("cli_update")) else {
            continue;
        };
        let loaded =
            factory.get_or_insert_with(|| spiral_store::factory_files::load_factory(root).ok());
        let Some((factory, _, _)) = loaded else {
            return;
        };
        if let Ok(mut card) = serde_json::from_value::<spiral_core::cli_version::Card>(slot.clone())
        {
            card.recheck(factory.agent_settings(&repo).min_cli_version.as_deref());
            *slot = serde_json::to_value(card).unwrap_or(Value::Null);
        }
    }
}

/// The `?status=` filter of the work-items read (issue #189): the parsed
/// item states, or `None` when the request names none. The words are the
/// fold's own event spellings ([`ItemState::parse_event`]), decoded,
/// comma-split, repeated params merged.
fn parse_status_filter(query: &str) -> Result<Option<Vec<ItemState>>, String> {
    let mut wanted: Vec<ItemState> = Vec::new();
    for (name, value) in parse_query(query) {
        if name != "status" {
            continue;
        }
        for word in percent_decode(&value).split(',') {
            let word = word.trim();
            if word.is_empty() {
                continue;
            }
            match ItemState::parse_event(word) {
                Some(state) => {
                    if !wanted.contains(&state) {
                        wanted.push(state);
                    }
                }
                None => {
                    return Err(format!(
                        "unknown status '{word}' - the accepted spellings are the item-state \
                         names: seen, queued, building, verifying, review_pending, merged, \
                         released, live, closed, answered, failed, parked, rolled_back, \
                         interrupted, partial, blocked, archived"
                    ))
                }
            }
        }
    }
    Ok((!wanted.is_empty()).then_some(wanted))
}

/// Keep only the payload's rows folded in one of `wanted` (issue #189):
/// the server-side half of the status filter. A row without a readable
/// folded state never survives a filter - the states are the words the
/// filter speaks.
fn filter_status(payload: &mut Value, wanted: &[ItemState]) {
    let Some(rows) = payload.get_mut("items").and_then(Value::as_array_mut) else {
        return;
    };
    rows.retain(|row| {
        row.get("state")
            .and_then(Value::as_str)
            .and_then(ItemState::parse_event)
            .is_some_and(|state| wanted.contains(&state))
    });
}

/// Read every work item out of the trace store and fold its spans into an
/// [`ItemView`] (ADR-0001 F4). Server layer: all I/O here; the fold is the
/// pure `spiral-core::state::fold`. Response:
/// `{"items": [...], "parse_errors": N}` - newer `last_ts` first, items
/// without a `last_ts` last, ties by `item` for a stable order.
/// The work-items fold cache (issue #1809): one entry per item naming
/// the payload its last fold consumed (the spans' canonical bytes plus
/// the trigger configuration, both inside the signature) and the encoded
/// row that fold produced. A poll whose item's spans and rules are
/// unchanged finds the same handle and re-uses the row; a changed item
/// folds and re-encodes. Bounded: a cache larger than [`WORKITEMS_CACHE_CAP`]
/// items is dropped wholesale (the next poll recolds everything).
/// Chronological sort key of a span timestamp - the tuple
/// [`spiral_core::span::ts_key`] returns (an alias for bookkeeping).
type TsKey = (u64, u64, u64, u64, u64, u64, u64);
struct WorkItemCacheEntry {
    signature: spiral_core::payload::PayloadRef<Value>,
    ts: Option<TsKey>,
    label: String,
    row: Value,
}

static WORKITEMS_CACHE: Mutex<BTreeMap<ItemRef, WorkItemCacheEntry>> = Mutex::new(BTreeMap::new());

const WORKITEMS_CACHE_CAP: usize = 8_192;

/// The issue #1809 regression counter: the fast-path hits since
/// process start. The contract test counts the difference between
/// polls; the production surface just folds faster.
pub static WORKITEMS_CACHE_HITS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The item's payload signature (issue #1809): the spans' canonical
/// bytes joined in store order, then the trigger rows the row's
/// `manual_run`/`retry` fields read from. Both must be unchanged for
/// the cached fold answer to stand.
fn workitem_signature(
    spans: &[Span],
    trigger_rules: &[spiral_core::trigger_engine::TriggerRule],
) -> String {
    let mut sig = String::with_capacity(spans.len() * 160);
    for span in spans {
        sig.push_str(&spiral_core::span::to_line(span));
        sig.push('\n');
    }
    for rule in trigger_rules {
        sig.push_str(&format!("{:?}\n", rule));
    }
    sig
}

/// Mark the rows whose finished result a paused parent holds (issue
/// #4686): `result_delivery: "held"` on the child's own row, so the board
/// never counts it as pending work. The parent's trace is the authority,
/// so this runs over the whole payload, after the per-item cache.
fn mark_held_children(items: &mut [Value]) {
    let held: std::collections::HashSet<String> = items
        .iter()
        .filter_map(|row| row.get("held_children")?.as_array())
        .flatten()
        .filter(|hold| hold.get("state").and_then(Value::as_str) == Some("held"))
        .filter_map(|hold| Some(hold.get("child_item")?.as_str()?.to_string()))
        .collect();
    for row in items.iter_mut().filter_map(Value::as_object_mut) {
        let is_held = row
            .get("item")
            .and_then(Value::as_str)
            .is_some_and(|item| held.contains(item));
        if is_held {
            row.insert("result_delivery".into(), serde_json::json!("held"));
        }
    }
}

pub fn workitems_payload(home: &str) -> Value {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    // The request's attempt id (issue #198): every error this payload
    // carries is tagged with it, so the JSON the dashboard shows and the
    // full-cause line in the server's log are correlated by the same id.
    let attempt = new_sync_attempt_id();
    let on_error = |attempt: &SyncAttemptId, reason: String| {
        // The sanitized surface (issue #198) stays byte-identical; log copy
        // (issue #5375) is fixed text plus closed metadata, never `reason`.
        let reason_bytes = reason.len();
        let taxonomy = SyncPlanError::Internal {
            attempt: attempt.clone(),
            reason,
        };
        failure_log::log_failure(&FailureMetadata::new(
            "serve.workitems",
            -1,
            0,
            reason_bytes,
        ));
        serde_json::json!({
            "items": [],
            "parse_errors": 0,
            "error": taxonomy.safe_message().chars().take(200).collect::<String>(),
            "error_class": taxonomy.classification().name(),
            "attempt_id": attempt.as_str(),
        })
    };
    // The lock-free read-only handle (issue #198): the board is a pure
    // reader - no store home is created here (a GET that arrives before
    // the first daemon pass cannot create directories), no cursor is
    // touched, and a concurrent writer appending to the store neither
    // fails nor stalls this read.
    let reader = TraceStoreReader::open(&home);
    // The batch query layer (issue #179): every item's trace in one bulk
    // fetch - one store query replacing the listing + per-item reads the
    // endpoint used to run against a growing fleet.
    let batch = match reader.read_all_items() {
        Ok(batch) => batch,
        Err(e) => {
            return on_error(&attempt, format!("trace store listing: {e}"));
        }
    };
    let trace_reads = batch.stats.store_ops;
    // Items whose history exists and could not be read (issue #5002):
    // named, never passed off as empty. Only lengths reach the log (#5375).
    let unreadable: Vec<String> = batch
        .unreadable()
        .into_iter()
        .map(|(item, fault)| {
            failure_log::log_failure(&FailureMetadata::new("serve.workitems", -1, 0, fault.len()));
            item.to_string()
        })
        .collect();
    let (spans_by_item, parse_errors) = batch.into_spans();
    // The trigger rules table (issue #141): loaded once, the same read
    // the manual-run endpoint makes - every row's `manual_run` field
    // folds the same configuration the backend acts on.
    let trigger_rules = trigger_state::list_rules(&home)
        .map(|read| read.rules)
        .unwrap_or_default();
    // Run registry overlay (issue #3370): unacknowledged `stop-pending` and
    // `stale` runs stay visible in the fleet list with their indicators.
    let registry_entries: HashMap<String, spiral_store::run_registry::RunEntry> =
        RunRegistry::shared(&home)
            .map(|r| {
                r.list_fresh()
                    .into_iter()
                    .map(|e| (e.work_item.clone(), e))
                    .collect()
            })
            .unwrap_or_default();
    // The issue #1809 per-item fold cache: an item whose spans and the
    // trigger rows its answers read are unchanged from the last poll
    // re-uses the encoded row (same handle - the fast path), so the
    // fold + `serde_json::to_value` + the three status folds never run
    // for it. The signature is the spans' canonical bytes and the
    // trigger rows: either changing is a new payload, a recode.
    let mut to_fold: BTreeMap<ItemRef, Vec<Span>> = BTreeMap::new();
    let mut cached: BTreeMap<ItemRef, (Option<TsKey>, String, Value)> = BTreeMap::new();
    {
        let mut cache = WORKITEMS_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (item, spans) in &spans_by_item {
            let signature = workitem_signature(spans, &trigger_rules);
            let entry = cache.get_mut(item);
            match entry {
                Some(entry)
                    if spiral_core::payload::same_payload(
                        Some(&entry.signature),
                        &spiral_core::payload::PayloadRef::new(signature.clone(), 0, Value::Null),
                    ) =>
                {
                    WORKITEMS_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    cached.insert(
                        item.clone(),
                        (entry.ts, entry.label.clone(), entry.row.clone()),
                    );
                }
                _ => {
                    to_fold.insert(item.clone(), spans.clone());
                }
            }
        }
        // Gone items leave: a poll without an item's trace does not
        // keep that item's row in the cache forever.
        let gone: Vec<ItemRef> = cache
            .keys()
            .filter(|item| !spans_by_item.contains_key(item))
            .cloned()
            .collect();
        for item in gone {
            cache.remove(&item);
        }
    }
    // The batch fold (issue #179): only the changed items' views from
    // the one pass; the store file's item ref fills any view the fold
    // left item-less.
    let views = spiral_core::state::fold_batch(&to_fold);
    let mut rows: Vec<(Option<TsKey>, String, Value)> = Vec::new();
    for (item, spans) in &spans_by_item {
        // A cached row's fold never ran: the store-backed fold only
        // answers changed items, so an item-less view here is the
        // cache's own - take the encoded row, never re-fold.
        let Some(view) = views.get(item) else {
            // This request's own copy: another request (or home) may have
            // evicted the shared cache entry since it was read above.
            if let Some(row) = cached.remove(item) {
                rows.push(row);
            }
            continue;
        };
        // The pipeline-board card context (issue #103): run count,
        // latest run status and the last finished run's outcome -
        // additive keys on the folded view.
        let latest = latest_run_status(spans);
        let mut last_outcome: Option<Outcome> = None;
        let mut last_finished: Option<TsKey> = None;
        for card in scorecards(spans) {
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

        // Extract title from span attrs (issue #1841): look for title in queued or event_seen spans
        // The owner-set rename (issue #1595) wins over the run-derived
        // title: when the fold carries a `title_renamed` span's title,
        // that is what the fleet shows; otherwise the run-derived title
        // stands (unrenamed items behave exactly as before).
        let title = view.title.clone().or_else(|| extract_run_title(spans));

        let mut row = serde_json::to_value(view).unwrap_or_default();
        if let Some(obj) = row.as_object_mut() {
            obj.insert("run_count".into(), serde_json::json!(view.runs.len()));
            // The fleet list's ordering tier (issue #4877).
            obj.insert(
                "activity_tier".into(),
                serde_json::json!(spiral_core::desk::activity_tier(view.state, view)),
            );
            // Run title (issue #1841): bounded UTF-16-aware truncation for fleet UI
            obj.insert("title".into(), serde_json::json!(title.unwrap_or_default()));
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
            if let Some(number) = view.pr {
                obj.insert(
                    "pr_summary".into(),
                    spiral_core::reconcile::pr_summary(spans, number, view.head_sha.as_deref()),
                );
            }
            // The open question (issue #5169): since when, and on what.
            if let Some(wait) = spiral_core::alerting::open_wait(view.state, spans) {
                obj.insert(
                    "wait".into(),
                    serde_json::json!({"since": wait.since, "reason": wait.reason}),
                );
            }
            // The retry button's state (issue #115): the pure fold of the
            // same spans - whether a retry is allowed right now, why not,
            // and the pending/attempt linkage of a submitted retry.
            let retry = spiral_core::retry::status(spans);
            obj.insert(
                "retry".into(),
                serde_json::to_value(retry).unwrap_or(Value::Null),
            );
            // The raised needs-you flag (issue #5176): its own field,
            // never part of `state`; null when nothing is raised.
            // The CLI update card (issue #5060).
            if view.state == Some(ItemState::Parked) {
                if let Some(card) = spiral_core::cli_version::card(spans) {
                    obj.insert(
                        "cli_update".into(),
                        serde_json::to_value(card).unwrap_or(Value::Null),
                    );
                }
            }
            obj.insert(
                "needs_you".into(),
                serde_json::to_value(spiral_core::needs_you::fold(spans)).unwrap_or(Value::Null),
            );
            // The manual-run button's state (issue #141): the same pure
            // read the desktop button takes - visibility, allowance,
            // reason, and the pending/attempt linkage of a manual run.
            let configured = view.item.as_ref().is_some_and(|item_ref| {
                spiral_core::force_start::trigger_configured(&trigger_rules, item_ref)
            });
            let manual_run = spiral_core::force_start::status(spans, configured);
            obj.insert(
                "manual_run".into(),
                serde_json::to_value(manual_run).unwrap_or(Value::Null),
            );
            // The lifecycle buttons' state (issue #339): the pure fold
            // of the same spans - whether a pause is on record and what
            // each command would be refused with right now.
            let lifecycle = spiral_core::run_control::status(spans);
            obj.insert(
                "lifecycle".into(),
                serde_json::to_value(lifecycle).unwrap_or(Value::Null),
            );
        }
        // The issue #1809 store: the row's payload handle - next poll
        // the same spans re-use exactly this row.
        {
            let mut cache = WORKITEMS_CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = WorkItemCacheEntry {
                signature: spiral_core::payload::PayloadRef::new(
                    workitem_signature(spans, &trigger_rules),
                    0,
                    row.clone(),
                ),
                ts: view.last_ts.as_deref().and_then(ts_key),
                label: label.clone(),
                row: row.clone(),
            };
            if cache.len() > WORKITEMS_CACHE_CAP {
                cache.clear();
            }
            cache.insert(item.clone(), entry);
        }
        rows.push((view.last_ts.as_deref().and_then(ts_key), label, row));
    }
    let extra_rows: Vec<(Option<TsKey>, String, Value)> = registry_entries
        .iter()
        .filter(|(key, e)| {
            e.state != RunState::Stopped && !rows.iter().any(|(_, label, _)| label == *key)
        })
        .map(|(key, e)| {
            (
                None,
                key.clone(),
                serde_json::json!({
                    "item": key,
                    "state": e.state.as_str(),
                    "stop_pending": e.stop_pending,
                    "stale": e.stale,
                    "run_state": e.state.as_str(),
                }),
            )
        })
        .collect();
    rows.extend(extra_rows);
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    add_run_controls(&mut rows, &spans_by_item, &home, &reader);
    let mut items: Vec<Value> = rows.into_iter().map(|(_, _, view)| view).collect();
    mark_held_children(&mut items);
    // Issue #3370: overlay live run-registry indicators after the cached fold
    // rows are assembled so `stop-pending` and `stale` flags never go stale in
    // the fold cache.
    for row in &mut items {
        if let Some(obj) = row.as_object_mut() {
            let label = obj
                .get("item")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(entry) = registry_entries.get(&label) {
                obj.insert("stop_pending".into(), serde_json::json!(entry.stop_pending));
                obj.insert("run_state".into(), serde_json::json!(entry.state.as_str()));
                obj.insert("stale".into(), serde_json::json!(entry.stale));
            }
        }
    }
    serde_json::json!({
        "items": items,
        "parse_errors": parse_errors,
        "unreadable_items": unreadable,
        // The batch layer's operation counts (issue #179): the store
        // read operations this build issued - a fixed small number per
        // request (one bulk fetch), where the per-item pattern grew with
        // the fleet. The N+1 regression seam; the desktop's freshness
        // signal.
        "trace_reads": trace_reads,
        // The request's attempt id (issue #198): every error response of
        // this endpoint carries the same id, and the server's log line
        // spells the failure's cause beside it - one id correlates the
        // JSON surface with the daemon log.
        "attempt_id": attempt.as_str(),
    })
}

/// GET /api/health (issue #362) - the readiness probe: not "the process
/// is up" but "the backend is serving". The probe is the trace store's
/// openability and readability ([`TraceStore::open`] creates the
/// directories; the batch read walks `traces/` and propagates a
/// listing failure): 200 `ok` when both pass, 503 with the cause when
/// either fails. Never crashes the server on bad data.
fn api_health(options: &Options, credential: Option<&RequestCredential>) -> Vec<u8> {
    let home = resolve_home(options);
    let mut payload = match std::panic::catch_unwind(|| health_payload(&home)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "status": "degraded",
            "error": "RuntimeError: health probe panicked",
        }),
    };
    // Which state this dashboard reads and writes (issue #5254).
    payload["state"] = spiral_store::state_root::describe(&home);
    // The root names the user's home folder: provenance readers only.
    if !credential.is_some_and(RequestCredential::reads_provenance) {
        if let Some(state) = payload["state"].as_object_mut() {
            state.remove("root");
        }
    }
    let (code, body) = if payload.get("status").and_then(Value::as_str) == Some("ok") {
        (200, payload)
    } else {
        (503, payload)
    };
    send(
        code,
        body.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The health probe's answer (issue #362): the store's open + the
/// batch read in one shot. The read is the real check - the open alone
/// only proves the directories exist, and a `traces/` that cannot be
/// listed means the dashboard cannot serve its data either.
fn health_payload(home: &Path) -> Value {
    let store = match TraceStore::open(home) {
        Ok(store) => store,
        Err(e) => {
            return serde_json::json!({
                "status": "degraded",
                "error": format!("trace store: {e}").chars().take(200).collect::<String>(),
            })
        }
    };
    match store.read_all_items() {
        Ok(batch) => {
            // Scrubbing observability (issue #2422): every span carries its
            // persisted PEM redaction count in `attrs.redactions`; surface
            // the store-wide totals on `/api/health` alongside the read
            // check so operators can see redaction is active.
            let mut redactions = 0u64;
            let mut redacted_spans = 0u64;
            for trace in batch.traces.values() {
                for span in &trace.spans {
                    if let Some(n) = span
                        .attrs
                        .get("redactions")
                        .and_then(Value::as_u64)
                        .filter(|n| *n > 0)
                    {
                        redactions += n;
                        redacted_spans += 1;
                    }
                }
            }
            serde_json::json!({
                "status": "ok",
                "redactions": redactions,
                "redacted_spans": redacted_spans,
            })
        }
        Err(e) => serde_json::json!({
            "status": "degraded",
            "error": format!("trace store listing: {e}").chars().take(200).collect::<String>(),
        }),
    }
}

/// GET /api/scorecards (ADR-0001 F7, issue #17) - never crash the server
/// on bad data.
fn api_scorecards(options: &Options, credential: Option<&RequestCredential>) -> Vec<u8> {
    let home = options.home.clone();
    let payload = match std::panic::catch_unwind(|| scorecards_payload_for(&home, credential)) {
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

/// GET /api/memory (issue #342) - query the agent memory store. Returns
/// `{"entries": [...], "count": N}`. Accepts optional query parameters:
/// `repo` (required), `path_prefix`, `category`. Never crash the server
/// on bad data.
fn api_memory(options: &Options, query: &str) -> Vec<u8> {
    use spiral_core::memory::MemoryCategory;
    use spiral_store::memory_store::MemoryStore;

    let home = options.home.clone();
    let params = parse_query(query);

    let repo = match params
        .iter()
        .find(|(k, _)| k == "repo")
        .map(|(_, v)| v.as_str())
    {
        Some(r) if !r.is_empty() => r.to_string(),
        _ => {
            return send(
                400,
                serde_json::json!({
                    "error": "bad_request",
                    "message": "the memory endpoint requires a 'repo' query parameter"
                })
                .to_string()
                .as_bytes(),
                "application/json; charset=utf-8",
            );
        }
    };

    let path_prefix = params
        .iter()
        .find(|(k, _)| k == "path_prefix")
        .map(|(_, v)| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let category = params
        .iter()
        .find(|(k, _)| k == "category")
        .map(|(_, v)| v.as_str())
        .filter(|s| !s.is_empty())
        .and_then(|s| match s {
            "convention" => Some(MemoryCategory::Convention),
            "fix" => Some(MemoryCategory::Fix),
            "decision" => Some(MemoryCategory::Decision),
            "failure-pattern" => Some(MemoryCategory::FailurePattern),
            _ => None,
        });

    let memory_query = spiral_core::memory::MemoryQuery {
        repo: Some(repo),
        path_prefix,
        category,
    };

    let payload = match std::panic::catch_unwind(|| {
        let home_path = if home.is_empty() {
            spiral_store::trace::spiral_home()
        } else {
            std::path::PathBuf::from(&home)
        };

        match MemoryStore::open(&home_path) {
            Ok(store) => match store.query(&memory_query) {
                Ok(entries) => {
                    let json_entries: Vec<Value> = entries
                        .iter()
                        .map(|e| serde_json::to_value(e).unwrap_or_default())
                        .collect();
                    serde_json::json!({
                        "entries": json_entries,
                        "count": json_entries.len()
                    })
                }
                Err(e) => serde_json::json!({
                    "entries": [],
                    "count": 0,
                    "error": format!("memory query: {}", e)
                }),
            },
            Err(e) => serde_json::json!({
                "entries": [],
                "count": 0,
                "error": format!("memory store: {}", e)
            }),
        }
    }) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "entries": [],
            "count": 0,
            "error": "RuntimeError: memory query panicked",
        }),
    };

    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// GET /api/memory/search?q=&budget= (issue #5220): the canon and the cards
/// of the items this caller may read the runs of, under a token budget.
/// Cards quote runs, so an item outside the allow-list is not searched at
/// all: not even counted among the dropped.
fn api_memory_search(
    options: &Options,
    query: &str,
    credential: Option<&RequestCredential>,
) -> Vec<u8> {
    use spiral_core::memory_tiers as tiers;
    let answer = |status: u16, payload: Value| {
        send(
            status,
            payload.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let Some(words) = query_text(query, "q").map(|q| q.replace('+', " ")) else {
        return answer(
            400,
            serde_json::json!({"error": "bad_request",
                "message": "the memory search requires a 'q' query parameter"}),
        );
    };
    let budget = query_text(query, "budget")
        .and_then(|b| b.parse::<usize>().ok())
        .unwrap_or(tiers::DEFAULT_BUDGET)
        .min(tiers::MAX_BUDGET);
    let home = if options.home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(&options.home)
    };
    let read = || -> std::io::Result<_> {
        let canon = spiral_store::canon_store::read(&home)?;
        let batch = TraceStore::open(&home)?.read_all_items()?;
        Ok((canon, batch.into_spans().0))
    };
    let (canon, spans_by_item) = match read() {
        Ok(read) => read,
        // Log copy gets closed metadata only; the payload (user copy) is unchanged.
        Err(_) => {
            failure_log::log_failure(&FailureMetadata::new("serve.memory", -1, 0, 0));
            return answer(500, serde_json::json!({"error": "memory_unreadable"}));
        }
    };
    let cards: Vec<tiers::Card> = spans_by_item
        .iter()
        .filter(|(item, _)| {
            credential.is_some_and(|caller| {
                caller.allows("read", "runs")
                    && caller.resource_allowed("runs", Some(&item.to_string()))
            })
        })
        .filter_map(|(item, spans)| tiers::card(item, spans))
        .collect();
    let results = tiers::search(&canon, &cards, &words, budget);
    answer(200, serde_json::to_value(&results).unwrap_or_default())
}

/// GET /api/experiments (ADR-0001 D8 H3, issue #38) - never crash the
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
/// newest `finished_ts` first (ties by item, then run), at most 100 -
/// exactly the spec shape, no extra keys; each card carries its
/// outcome's structured `classification` (issue #217), folded in the
/// scorecard itself.
pub fn scorecards_payload(home: &str) -> Value {
    scorecards_payload_for(home, None)
}

/// [`scorecards_payload`] for one caller. `last_reply` and `failure_cause`
/// quote a run, so a card keeps them only for a credential that may read that
/// item's runs.
fn scorecards_payload_for(home: &str, credential: Option<&RequestCredential>) -> Value {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    // Only stream length reaches the log; the payload copy is unchanged
    // (issue #5015, #5375).
    let on_error = |cause: String| {
        failure_log::log_failure(&FailureMetadata::new(
            "serve.scorecards",
            -1,
            0,
            cause.len(),
        ));
        serde_json::json!({
            "scorecards": [],
            "error": "the trace store could not be read",
        })
    };
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => return on_error(format!("trace store: {e}")),
    };
    // The batch query layer (issue #179): one bulk fetch for the whole
    // fleet, the spans read per item from it (never one store query per
    // item).
    let batch = match store.read_all_items() {
        Ok(batch) => batch,
        Err(e) => return on_error(format!("trace store listing: {e}")),
    };
    // Named as `/api/workitems` names them: their runs are unknown here.
    let unreadable: Vec<String> = batch
        .unreadable()
        .into_iter()
        .map(|(item, fault)| {
            failure_log::log_failure(&FailureMetadata::new(
                "serve.scorecards",
                -1,
                0,
                fault.len(),
            ));
            item.to_string()
        })
        .collect();
    let (spans_by_item, _) = batch.into_spans();
    /// Chronological sort key of a span timestamp (an alias for
    /// bookkeeping here).
    type TsKey = (u64, u64, u64, u64, u64, u64, u64);
    let mut rows: Vec<(Option<TsKey>, String, u64, Scorecard)> = Vec::new();
    for (item, spans) in &spans_by_item {
        for mut card in scorecards(spans) {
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
    let cards: Vec<Scorecard> = rows.iter().map(|row| row.3.clone()).collect();
    let reason_classes = spiral_core::scorecard::reason_class_breakdown(&cards);
    let scorecard_list: Vec<Value> = rows
        .into_iter()
        .take(100)
        .map(|(_, item, _, mut card)| {
            let reads_run = credential.is_some_and(|caller| {
                caller.allows("read", "runs") && caller.resource_allowed("runs", Some(&item))
            });
            if !reads_run {
                card.last_reply = None;
                card.failure_cause = None;
            }
            serde_json::to_value(&card).unwrap_or_default()
        })
        .collect();
    let mut payload = serde_json::json!({
        "scorecards": scorecard_list,
    });
    // Absent while nothing stopped: the empty shape stays as it was.
    if !reason_classes.is_empty() {
        payload["reason_classes"] = serde_json::json!(reason_classes);
    }
    if !unreadable.is_empty() {
        payload["unreadable_items"] = serde_json::json!(unreadable);
    }
    payload
}

/// GET /api/metrics (ADR-0001 D8.2, issue #36) - never crash the server
/// on bad data. The optional `?last=<n>` narrows the window to the n
/// items that finished most recently; an unreadable or last value
/// outside the store means the whole fleet, exactly as the spec's
/// `{"metrics": {...}, "by_factory": [...], "by_source": [...]}` numbers
/// need it. The source dimension is the intake attribution of issue
/// #106.
fn api_metrics(options: &Options, query: &str) -> Vec<u8> {
    let last = parse_last(query);
    let home = options.home.clone();
    let payload = match std::panic::catch_unwind(|| {
        // The session-cache hit/miss rows (issue #1777): the server's
        // own cache, in the payload's `cache` key.
        let cache_rows = crate::metrics::cache_stats_payload(Some(&session_cache()));
        match metrics_payload(&home, last, true) {
            Ok(mut payload) => {
                payload["cache"] = cache_rows;
                Ok(payload)
            }
            Err(e) => Err(e),
        }
    }) {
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
/// items) is no window - the whole fleet metrics.
fn parse_last(query: &str) -> Option<usize> {
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("last="))
        .and_then(|value| value.parse::<usize>().ok())
}

/// The server's session-scoped lookup cache (issue #1777): one
/// process-wide cache, shared by the serve threads - the provenance
/// index's pattern. The `/api/metrics` payload carries its per-session
/// hit/miss rows under `cache`.
fn session_cache() -> SessionCache {
    static CACHE: std::sync::OnceLock<SessionCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(SessionCache::new).clone()
}

/// GET /api/hooks (issue #108) - never crash the server on bad data.
/// The optional `?fresh_s=<seconds>` is the delivery-freshness window;
/// anything unreadable is the default. The payload carries no secret
/// material of any kind - `spiral_core::hooks::RepoReadiness` has no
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
/// `{"hooks": {"schema": N, "fresh_window_s": X, "repos": [...]}}` -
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

/// GET /api/notifications (issue #298) - the attention-event log's
/// tail, the fallback channel the watcher writes and the record the
/// operator reads: `{"notifications": {"schema": 1, "events": [...]}}`,
/// newest first. The optional `?limit=<n>` names the tail's length
/// (default [`crate::notify::LOG_LIMIT`], capped); anything unreadable
/// is the default. A missing log is an empty list.
fn api_notifications(
    options: &Options,
    query: &str,
    credential: Option<&RequestCredential>,
) -> Vec<u8> {
    let home = options.home.clone();
    let limit = parse_query(query)
        .iter()
        .find(|(name, _)| name == "limit")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(crate::notify::LOG_LIMIT)
        .clamp(1, 500);
    let payload =
        match std::panic::catch_unwind(|| notifications_payload_for(&home, limit, credential)) {
            Ok(p) => p,
            Err(_) => serde_json::json!({
                "notifications": {"schema": 0, "events": []},
                "error": "RuntimeError: notifications build panicked",
            }),
        };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The attention-event log's tail (issue #298): the same JSONL the
/// watcher appends, newest first - the events as
/// `spiral_core::notifications::AttentionEvent` serialised them.
pub fn notifications_payload(home: &str, limit: usize) -> Value {
    notifications_body(&read_notifications(home, limit))
}

/// [`notifications_payload`] for one caller. An event that quotes a run
/// keeps those words only for a credential that may read that item's runs.
fn notifications_payload_for(
    home: &str,
    limit: usize,
    credential: Option<&RequestCredential>,
) -> Value {
    let mut events = read_notifications(home, limit);
    for event in &mut events {
        let reads_run = credential.is_some_and(|caller| {
            caller.allows("read", "runs") && caller.resource_allowed("runs", Some(&event.item))
        });
        if !reads_run {
            event.withhold_run_words();
        }
    }
    notifications_body(&events)
}

fn read_notifications(home: &str, limit: usize) -> Vec<spiral_core::notifications::AttentionEvent> {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    spiral_store::notifications::read_events(&home, limit)
}

fn notifications_body(events: &[spiral_core::notifications::AttentionEvent]) -> Value {
    serde_json::json!({
        "notifications": {
            "schema": spiral_core::notifications::SCHEMA_VERSION,
            "count": events.len(),
            "events": events,
        }
    })
}

/// GET /api/actions (issue #207) - the shared runner action catalog's
/// snapshot: `{"actions": {"schema": 1, "constructions": N, "entries":
/// [...]}}`, one row per catalog entry with its name, the governing
/// capability, the permission class and the payload schema it names.
/// The snapshot is static: the same table every dispatch authorizes
/// against, read straight off the shared one-time construction -
/// `constructions` reports how many times the snapshot was built (one,
/// so a reader can prove the table is never rebuilt per request).
fn api_actions(_options: &Options) -> Vec<u8> {
    let catalog = ActionCatalog::shared();
    let entries: Vec<Value> = catalog
        .entries()
        .map(|entry| {
            serde_json::json!({
                "name": entry.name,
                "capability": entry.capability.name(),
                "class": entry.class.as_str(),
                "payload": entry.payload,
            })
        })
        .collect();
    let payload = serde_json::json!({
        "actions": {
            "schema": CATALOG_SCHEMA,
            "constructions": catalog.constructions(),
            "entries": entries,
        }
    });
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// GET /api/stage_history (issue #103) - stage-scoped run visibility:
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
/// empty value. No percent-decoding - the stage and status vocabulary is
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

// ---- the trigger engine's API (issue #131) -----------------------------

/// The strictly-opt-in refusal (issue #131): every rule-table write
/// (create, patch, delete) against an unmigrated store is a 400 that
/// names the migration, before any effect.
fn json_400_triggers_absent() -> Vec<u8> {
    send(
        400,
        serde_json::json!({
            "ok": false,
            "error": "triggers_absent",
            "message": "the trigger artifact is absent - run `spiral triggers up` first"
        })
        .to_string()
        .as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// `GET /api/triggers`: the rules table, the artifact's counts and the
/// current handoff pointers, one JSON object. A store without the
/// trigger artifact answers an empty rules table (`200`) - the API of
/// the feature is there whenever the server is.
fn api_triggers(options: &Options) -> Vec<u8> {
    let home = PathBuf::from(&options.home);
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    match trigger_state::list_rules(&home) {
        Ok(rules) => {
            let counts = trigger_state::counts(&home).unwrap_or_default();
            let handoffs = trigger_state::all_handoffs(&home).unwrap_or_default();
            json(
                200,
                json!({
                    "ok": true,
                    "present": trigger_state::present(&home),
                    "rules": &rules.rules,
                    "parse_errors": rules.parse_errors,
                    "counts": serde_json::to_value(counts).unwrap_or_default(),
                    "handoffs": &handoffs,
                }),
            )
        }
        Err(e) => json(
            500,
            json!({"ok": false, "error": "read_failed", "message": e.to_string()}),
        ),
    }
}

/// `GET /api/outbox` (issue #1594): the delivery state of the owner
/// notification outbox - per-status counts and the per-item delivery
/// history - one JSON object. A store without an outbox answers an empty
/// state (`200`): the API of the feature is there whenever the server
/// is, the log arrives with the first dispatch.
fn api_outbox(options: &Options) -> Vec<u8> {
    use spiral_core::outbox::{delivery_history, OutboxCounts};
    use spiral_store::outbox::OutboxStore;
    let home = PathBuf::from(&options.home);
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let store = match OutboxStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                json!({"ok": false, "error": "outbox_store", "message": format!("{e}")}),
            );
        }
    };
    match store.read_all() {
        Ok(log) => {
            let counts = OutboxCounts::of(&log.messages);
            let history = delivery_history(&log.messages);
            json(
                200,
                json!({
                    "ok": true,
                    "counts": serde_json::to_value(counts).unwrap_or_default(),
                    "history": &history,
                    "parse_errors": log.parse_errors,
                }),
            )
        }
        Err(e) => json(
            500,
            json!({"ok": false, "error": "outbox_read", "message": format!("{e}")}),
        ),
    }
}

/// One endpoint's request body: an object at most (an oversized one is
/// refused unread, an unparsable one refused before any effect). The
/// result is either the object's fields or a ready-made rejection.
fn trigger_body(request: &Request) -> Result<serde_json::Map<String, Value>, Vec<u8>> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return Err(json(
            413,
            json!({"ok": false, "error": "body_too_large",
                "message": "the request body is over the triggers endpoint's size cap"}),
        ));
    }
    match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(_) => Err(json(
            400,
            json!({"ok": false, "error": "bad_body",
                "message": "the body must be one JSON object"}),
        )),
        Err(_) => Err(json(
            400,
            json!({"ok": false, "error": "bad_body",
                "message": "the body must be one JSON object"}),
        )),
    }
}

/// An optional string field: absent or `null` is `Ok(None)`, a string
/// is `Ok(Some(text))`, anything else is the field's rejection.
fn trigger_field(
    fields: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match fields.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("{key} must be a string or null")),
    }
}

/// The rule document that a `POST /api/triggers` body names: the id and
/// event are required, the scopes and the action optional (`record_only`
/// is the default action). Validation goes through
/// [`TriggerRule::validated`] - the one path - so a rule of a
/// pull-request event ships with its PR scope filter configured
/// automatically (issue #131's pitfall 2). A bad document is the
/// field's error text.
fn trigger_rule_of(
    fields: &serde_json::Map<String, Value>,
    id: &str,
) -> Result<TriggerRule, String> {
    let event = fields
        .get("event")
        .and_then(Value::as_str)
        .ok_or_else(|| "event is required (one of the trigger event names)".to_string())?;
    let event =
        EventKind::parse(event).ok_or_else(|| format!("unknown trigger event {event:?}"))?;
    let repo = trigger_field(fields, "repo")?;
    let item = trigger_field(fields, "item")?;
    let label = trigger_field(fields, "label")?;
    let stage: Option<Stage> = match trigger_field(fields, "target_stage")? {
        None => None,
        Some(stage) => Some(parse_stage(&stage).ok_or_else(|| {
            format!("unknown target_stage {stage:?} (the pipeline's stage names only)")
        })?),
    };
    let action = match fields.get("action").and_then(Value::as_str) {
        None | Some("record_only") => TriggerAction::RecordOnly,
        Some("move_stage") => TriggerAction::MoveStage,
        Some(other) => {
            return Err(format!(
                "unknown action {other:?} (move_stage or record_only)"
            ))
        }
    };
    let enabled = match fields.get("enabled") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(enabled)) => *enabled,
        Some(_) => return Err("enabled must be a boolean".to_string()),
    };
    TriggerRule::validated(id, event, repo, item, label, stage, action, enabled)
        .map_err(|e| e.to_string())
}

/// `POST /api/triggers`: create one rule. `201` with the stored rule
/// (PR scope filter configured automatically on pull-request events);
/// `400` a rejected document, `409` an id already in the table, `500`
/// an I/O failure.
fn api_trigger_create(options: &Options, request: &Request) -> Vec<u8> {
    let home = PathBuf::from(&options.home);
    // The feature is strictly opt-in (issue #131): a write against an
    // unmigrated store refuses cleanly, with the migration hint, before
    // any effect.
    if !trigger_state::present(&home) {
        return json_400_triggers_absent();
    }
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let fields = match trigger_body(request) {
        Ok(fields) => fields,
        Err(response) => return response,
    };
    // The versioned-body gate (issue #292): the envelope check, the
    // named fields, and the opaque extensions in one classification,
    // before any effect.
    let classified = match contract_gate("/api/triggers", fields) {
        Ok(classified) => classified,
        Err(refusal) => {
            return json(
                refusal.code,
                json!({"ok": false, "error": refusal.error, "message": refusal.message}),
            )
        }
    };
    let fields = classified.fields;
    let Some(id) = fields.get("id").and_then(Value::as_str) else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "id is required"}),
        );
    };
    let mut rule = match trigger_rule_of(&fields, id) {
        Ok(rule) => rule,
        Err(message) => {
            return json(
                400,
                json!({"ok": false, "error": "bad_rule", "message": message}),
            )
        }
    };
    // The body's opaque extensions ride the stored rule verbatim
    // (issue #292) - accepted and persisted, never stripped.
    rule.extensions = classified.extensions;
    match trigger_state::add_rule(&home, &rule) {
        Ok(Some(stored)) => json(201, json!({"ok": true, "created": true, "rule": &stored})),
        Ok(None) => json(
            409,
            json!({"ok": false, "error": "duplicate_rule",
                "message": format!("rule id {:?} already exists", rule.id)}),
        ),
        Err(e) => json(
            500,
            json!({"ok": false, "error": "write_failed", "message": e.to_string()}),
        ),
    }
}

/// The PATCH fields of `POST /api/triggers/update`: every field present
/// in the body is a change, every field absent is kept.
fn trigger_patch_of(
    fields: &serde_json::Map<String, Value>,
) -> Result<trigger_state::RulePatch, String> {
    let mut patch = trigger_state::RulePatch::default();
    if let Some(text) = fields.get("event").and_then(Value::as_str) {
        patch.event =
            Some(EventKind::parse(text).ok_or_else(|| format!("unknown trigger event {text:?}"))?);
    }
    if fields.contains_key("repo") {
        patch.repo = Some(trigger_field(fields, "repo")?);
    }
    if fields.contains_key("item") {
        patch.item = Some(trigger_field(fields, "item")?);
    }
    if fields.contains_key("label") {
        patch.label = Some(trigger_field(fields, "label")?);
    }
    if fields.contains_key("target_stage") {
        patch.target_stage = Some(match trigger_field(fields, "target_stage")? {
            None => None,
            Some(stage) => Some(parse_stage(&stage).ok_or_else(|| {
                format!("unknown target_stage {stage:?} (the pipeline's stage names only)")
            })?),
        });
    }
    if let Some(text) = fields.get("action").and_then(Value::as_str) {
        patch.action = Some(match text {
            "record_only" => TriggerAction::RecordOnly,
            "move_stage" => TriggerAction::MoveStage,
            other => {
                return Err(format!(
                    "unknown action {other:?} (move_stage or record_only)"
                ))
            }
        });
    }
    if let Some(enabled) = fields.get("enabled") {
        patch.enabled = Some(
            enabled
                .as_bool()
                .ok_or_else(|| "enabled must be a boolean".to_string())?,
        );
    }
    Ok(patch)
}

/// `POST /api/triggers/update`: patch one rule by id. `200` with the
/// updated rule (re-validated - a rule moved onto a pull-request event
/// re-ships with its PR scope filter configured); `404` an unknown id,
/// `400` a rejected patch, `500` an I/O failure.
fn api_trigger_update(options: &Options, request: &Request) -> Vec<u8> {
    let home = PathBuf::from(&options.home);
    // The feature is strictly opt-in (issue #131): a write against an
    // unmigrated store refuses cleanly, with the migration hint, before
    // any effect.
    if !trigger_state::present(&home) {
        return json_400_triggers_absent();
    }
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let fields = match trigger_body(request) {
        Ok(fields) => fields,
        Err(response) => return response,
    };
    // The versioned-body gate (issue #292): the envelope check, the
    // named fields, and the opaque extensions in one classification,
    // before any effect.
    let classified = match contract_gate("/api/triggers/update", fields) {
        Ok(classified) => classified,
        Err(refusal) => {
            return json(
                refusal.code,
                json!({"ok": false, "error": refusal.error, "message": refusal.message}),
            )
        }
    };
    let fields = classified.fields;
    let Some(id) = fields.get("id").and_then(Value::as_str) else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "id is required"}),
        );
    };
    let patch = match trigger_patch_of(&fields) {
        Ok(patch) => patch,
        Err(message) => {
            return json(
                400,
                json!({"ok": false, "error": "bad_rule", "message": message}),
            )
        }
    };
    // The body is the whole statement of its extensions (issue #292):
    // the classified map carries over verbatim - the update answers
    // with exactly what the body carried, the empty map of an
    // extension-free patch included.
    let patch = trigger_state::RulePatch {
        extensions: Some(classified.extensions),
        ..patch
    };
    match trigger_state::update_rule(&home, id, &patch) {
        Ok(Some(updated)) => json(200, json!({"ok": true, "updated": true, "rule": &updated})),
        Ok(None) => json(
            404,
            json!({"ok": false, "error": "unknown_rule",
                "message": format!("no rule of id {id:?}")}),
        ),
        Err(e) => json(
            500,
            json!({"ok": false, "error": "write_failed", "message": e.to_string()}),
        ),
    }
}

/// Run one delete route's removal under the destructive-action audit
/// (issue #5092). The body's optional `reason` rides the record.
fn audited_delete<E>(
    options: &Options,
    caller_id: Option<&str>,
    request: &Request,
    action: &str,
    target: &str,
    remove: impl FnOnce() -> Result<Option<std::io::Result<usize>>, E>,
) -> Result<bool, RemovalError<E>> {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .unwrap_or("not stated by the caller");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let ts = spiral_core::lifecycle::iso(Some(now.as_secs_f64())).unwrap_or_default();
    let correlation = spiral_core::span::span_id(
        "api_request",
        &format!(
            "{}:{}:{}",
            now.as_nanos(),
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ),
    );
    let root = if options.factory_root.is_empty() {
        std::path::Path::new(".")
    } else {
        std::path::Path::new(&options.factory_root)
    };
    let factory = spiral_store::factory_files::load_factory(root)
        .map_or_else(|_| "unknown".to_string(), |(_, _, version)| version);
    audit::audited_removal(
        Path::new(&options.home),
        &audit::Removal {
            action,
            target,
            caller: audit::Caller::ApiRequest,
            caller_id,
            reason,
            correlation: &correlation,
            ts: &ts,
            factory: &factory,
        },
        remove,
    )
}

/// The answer when a removal saved and its audit record did not.
fn audit_failed(error: &std::io::Error) -> Vec<u8> {
    send(
        500,
        serde_json::json!({"ok": false, "error": "audit_failed",
            "message": format!("removed, but the audit record was not written: {error}")})
        .to_string()
        .as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// `POST /api/triggers/delete`: remove one rule by id. `200` with
/// `deleted: true`; `404` an id the table does not hold, `500` an I/O
/// failure.
fn api_trigger_delete(options: &Options, caller_id: Option<&str>, request: &Request) -> Vec<u8> {
    let home = PathBuf::from(&options.home);
    // The feature is strictly opt-in (issue #131): a write against an
    // unmigrated store refuses cleanly, with the migration hint, before
    // any effect.
    if !trigger_state::present(&home) {
        return json_400_triggers_absent();
    }
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let fields = match trigger_body(request) {
        Ok(fields) => fields,
        Err(response) => return response,
    };
    // The versioned-body gate (issue #292): the delete's envelope check
    // and named/extension split. A delete has no record for extensions
    // to ride - the gate's job here is the version contract itself.
    let classified = match contract_gate("/api/triggers/delete", fields) {
        Ok(classified) => classified,
        Err(refusal) => {
            return json(
                refusal.code,
                json!({"ok": false, "error": refusal.error, "message": refusal.message}),
            )
        }
    };
    let fields = classified.fields;
    let Some(id) = fields.get("id").and_then(Value::as_str) else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "id is required"}),
        );
    };
    let outcome = audited_delete(options, caller_id, request, "trigger_delete", id, || {
        Ok::<_, std::io::Error>(trigger_state::delete_rule(&home, id)?.then(|| {
            trigger_state::list_rules(&home).map(|read| read.rules.len() + read.parse_errors)
        }))
    });
    match outcome {
        Ok(true) => json(200, json!({"ok": true, "deleted": true})),
        Ok(false) => json(
            404,
            json!({"ok": false, "error": "unknown_rule",
                "message": format!("no rule of id {id:?}")}),
        ),
        Err(RemovalError::Remove(e)) => json(
            500,
            json!({"ok": false, "error": "write_failed", "message": e.to_string()}),
        ),
        Err(RemovalError::Audit(e)) => audit_failed(&e),
    }
}

/// `POST /api/factory/specs` (issue #299): the lifecycle's operations,
/// the body's `op` naming the one to run. Every op is the shared
/// `spiral_cli::factory_spec` dispatcher's - the same code the
/// `spiral factory spec` CLI verbs run - so the API's answer shape is
/// the CLI's answer shape.
fn api_factory_spec(options: &Options, request: &Request) -> Vec<u8> {
    let fields = match trigger_body(request) {
        Ok(fields) => fields,
        Err(response) => return response,
    };
    let op = fields
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("preflight");
    let result =
        crate::factory_spec::op_spec(&resolve_home(options), system_now_f64(), op, &fields);
    send(
        result.status,
        result.body.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// `POST /api/factory/outcomes` (issue #299): the outcome stream's
/// append, the one write the streams accept - an entry, once written,
/// is never rewritten or removed.
fn api_factory_outcomes(options: &Options, request: &Request) -> Vec<u8> {
    let fields = match trigger_body(request) {
        Ok(fields) => fields,
        Err(response) => return response,
    };
    let result = crate::factory_spec::op_outcome(&resolve_home(options), system_now_f64(), &fields);
    send(
        result.status,
        result.body.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// `GET /api/factory/specs` (issue #299): the installed specs.
fn api_factory_specs_list(options: &Options) -> Vec<u8> {
    let (code, value) = crate::factory_spec::list_specs_payload(&resolve_home(options));
    send(
        code,
        value.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// `GET /api/factory/outcomes?stream=<id>` (issue #299): one stream's
/// entries in write order, or every stream with its entry count.
fn api_factory_outcomes_list(options: &Options, query: &str) -> Vec<u8> {
    let (code, value) = crate::factory_spec::outcomes_payload(&resolve_home(options), query);
    send(
        code,
        value.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

// ------------------------------------------------ provider discovery API (#352)

/// GET /api/providers (issue #352) - the provider-status view: every
/// `[[providers]]` entry of the checkout's factory.toml, probed live
/// through the real HTTP transport for its reachability and model
/// count. Fail-soft like every read here: a definition that loads not
/// answers the error envelope with an empty list, never a 500 and
/// never a panic past the HTTP surface.
fn api_providers(options: &Options) -> Vec<u8> {
    let home = resolve_home(options);
    let payload = match std::panic::catch_unwind(|| providers_payload(&home)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "providers": [],
            "error": "RuntimeError: provider discovery read panicked",
        }),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The GET /api/credits read (issue #1866): the credit ledger's
/// account-level and per-window views, with assumptions for
/// ambiguous-scope normalizations.
fn api_credits(options: &Options, query: &str) -> Vec<u8> {
    let home = resolve_home(options);
    let payload = match std::panic::catch_unwind(|| credits_payload(&home, query)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({
            "credits": [],
            "windows": [],
            "account_view": {"active_count": 0, "expired_count": 0, "redeemed_count": 0, "active_amount": 0},
            "error": "RuntimeError: credit ledger read panicked",
        }),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The credit ledger payload builder (issue #1866).
fn credits_payload(home: &std::path::Path, _query: &str) -> Value {
    use spiral_core::credits::{build_account_view, build_window_view, CreditScope};
    use spiral_store::credit_ledger::CreditLedgerStore;

    // Open the credit ledger store.
    let ledger = match CreditLedgerStore::open(home.join("credits")) {
        Ok(ledger) => ledger,
        Err(e) => {
            return serde_json::json!({
                "credits": [],
                "windows": [],
                "account_view": {"active_count": 0, "expired_count": 0, "redeemed_count": 0, "active_amount": 0},
                "error": format!("credit ledger open failed: {e}"),
            });
        }
    };

    // Read all credits from the ledger.
    let entry = match ledger.read_all() {
        Ok(entry) => entry,
        Err(e) => {
            return serde_json::json!({
                "credits": [],
                "windows": [],
                "account_view": {"active_count": 0, "expired_count": 0, "redeemed_count": 0, "active_amount": 0},
                "error": format!("credit ledger read failed: {e}"),
            });
        }
    };

    // Load the factory to get usage windows.
    let (factory, _, _) = match spiral_store::factory_files::load_factory(home) {
        Ok(f) => f,
        Err(_) => {
            // No factory loaded: answer with account view only.
            let account_view = build_account_view(&entry.credits);
            return serde_json::json!({
                "credits": entry.credits,
                "windows": [],
                "account_view": {
                    "active_count": account_view.aggregate.active_count,
                    "expired_count": account_view.aggregate.expired_count,
                    "redeemed_count": account_view.aggregate.redeemed_count,
                    "active_amount": account_view.aggregate.active_amount,
                },
                "parse_errors": entry.parse_errors,
            });
        }
    };

    let _now = spiral_core::lifecycle::iso(Some(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
    ))
    .unwrap_or_default();

    // Build the account view (sum of all credits, unchanged by filtering).
    let account_view = build_account_view(&entry.credits);

    // Build per-window views.
    let mut window_views = Vec::new();
    let mut assumptions = Vec::new();

    for window in &factory.usage_windows {
        let view = build_window_view(&entry.credits, &window.id);
        window_views.push(serde_json::json!({
            "window_id": window.id,
            "reset_cadence": window.reset_cadence,
            "credits": view.credits,
            "aggregate": {
                "active_count": view.aggregate.active_count,
                "expired_count": view.aggregate.expired_count,
                "redeemed_count": view.aggregate.redeemed_count,
                "active_amount": view.aggregate.active_amount,
            },
        }));
    }

    // Collect assumptions for ambiguous-scope normalizations (Test D).
    for credit in &entry.credits {
        match &credit.scope {
            CreditScope::Window(window_id) => {
                // Check if the window ID is recognized.
                let known = factory.usage_windows.iter().any(|w| w.id == *window_id);
                if !known {
                    assumptions.push(serde_json::json!({
                        "credit_id": credit.id,
                        "type": "unknown_window",
                        "window_id": window_id,
                        "message": format!("credit scope references unknown window '{window_id}', normalized to all-scope"),
                    }));
                }
            }
            CreditScope::All => {
                // All-scope is the default, no assumption needed.
            }
        }
    }

    serde_json::json!({
        "credits": entry.credits,
        "windows": factory.usage_windows,
        "account_view": {
            "active_count": account_view.aggregate.active_count,
            "expired_count": account_view.aggregate.expired_count,
            "redeemed_count": account_view.aggregate.redeemed_count,
            "active_amount": account_view.aggregate.active_amount,
        },
        "window_views": window_views,
        "assumptions": assumptions,
        "parse_errors": entry.parse_errors,
    })
}

/// The GET /api/providers read (fail-soft, issue #352): the factory's
/// provider list, each probed through [`spiral_exec::sandbox_http::CurlTransport`]
/// a real HTTP call per provider, the house transport rule. The
/// probe answers populate the process-wide discovery cache
/// ([`crate::model_discovery_state`]), so the dashboard's provider
/// status and the fallback chain's liveness view read the same
/// listings. A provider that fails probes still answers its row with
/// `reachable: false` and the error's words - the dashboard shows the
/// dead endpoint, never drops it.
fn providers_payload(home: &std::path::Path) -> Value {
    let on_error = |message: String| {
        serde_json::json!({
            "providers": [],
            "error": message.chars().take(200).collect::<String>(),
        })
    };
    // The loadable definition: the `[[providers]]` table as the
    // operator wrote it. A definition that loads not (or no checkout
    // at all) answers the error envelope with an empty list - the
    // same posture as every other factory read here.
    let _ = home;
    let providers = match spiral_store::factory_files::load_factory(std::path::Path::new(".")) {
        Ok((factory, _, _version)) => factory.providers,
        Err(e) => {
            return on_error(format!(
                "the factory.toml under the checkout root loads not: {}",
                e.errors.join("; ")
            ))
        }
    };
    if providers.is_empty() {
        return serde_json::json!({"providers": []});
    }
    let transport = spiral_exec::sandbox_http::CurlTransport;
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let rows: Vec<Value> = providers
        .iter()
        .map(|provider| {
            let outcome = spiral_exec::model_discovery::probe(provider, &transport, now_secs);
            let listing = outcome.listing.unwrap_or_else(|| {
                spiral_core::model_discovery::ProviderListing::failed(
                    provider.name.clone(),
                    outcome.error.unwrap_or_else(|| "probe failed".into()),
                    now_secs,
                )
            });
            // The probe's answer lands in the process-wide cache: the
            // API surface and the fallback chain's liveness view read
            // the same listings.
            crate::model_discovery_state::record_probe(provider, listing.clone());
            serde_json::json!({
                "name": provider.name,
                "url": provider.url,
                "kind": match provider.kind {
                    spiral_core::model_discovery::ProviderKind::Local => "local",
                    spiral_core::model_discovery::ProviderKind::Remote => "remote",
                },
                "reachable": listing.reachable,
                "model_count": listing.models.len(),
                "models": listing.ids(),
                "probed_at": listing.probed_at,
                "error": listing.error,
            })
        })
        .collect();
    serde_json::json!({"providers": rows})
}

// -------------------------------------------------- stage-action API (#188)

/// The move scopes a credential presents for the stage-action routes
/// (issue #188): the `move:`-prefixed scopes it carries (`move:*` or
/// `move:owner/repo`), and - for a credential that declares none, the
/// loopback console included - the full `move:*`, the credential layer
/// (`write:stage`) having already answered the harder question of who
/// is calling at all.
fn move_scopes_of(credential: &RequestCredential) -> Vec<String> {
    let declared: Vec<String> = credential
        .scopes
        .iter()
        .filter(|scope| scope.starts_with("move:"))
        .cloned()
        .collect();
    if declared.is_empty() {
        vec!["move:*".to_string()]
    } else {
        declared
    }
}

/// The stage policy a stage-action route serves under: the factory of
/// the checkout (`[modes] stage` and `[budgets]`), exactly the
/// resolution `spiral serve` itself assumes. `None` is a
/// configuration error - a stage move without a loadable factory
/// definition is never defaulted open.
fn stage_policy() -> Option<spiral_store::stage_actions::StagePolicy> {
    spiral_store::factory_files::load_factory(std::path::Path::new("."))
        .ok()
        .map(|(factory, _, _)| spiral_store::stage_actions::StagePolicy {
            capability: factory.modes.stage,
            cooldown_seconds: factory.budgets.cooldown_seconds,
        })
}

/// The body's `item` field, parsed.
fn stage_body_item(fields: &serde_json::Map<String, Value>) -> Result<ItemRef, Vec<u8>> {
    let json = |code: u16, error: &str, message: String| {
        send(
            code,
            json!({"ok": false, "error": error, "message": message})
                .to_string()
                .as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let text = match fields.get("item").and_then(Value::as_str) {
        Some(text) => text.trim(),
        None => {
            return Err(json(
                400,
                "bad_body",
                "item is required (owner/repo#issue)".into(),
            ))
        }
    };
    match ItemRef::parse(text) {
        Ok(item) => Ok(item),
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            let status = spiral_core::api_error::classify(
                &spiral_core::api_error::from_parse_error(text, &e),
            );
            Err(json(status.status, status.code, status.message))
        }
    }
}

/// The body's `to`/`from` field, parsed against the catalog's stage
/// table (an unknown spelling is the caller's 400, never a guess).
fn stage_body_stage(
    fields: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<spiral_core::stage_action::TargetStage>, Vec<u8>> {
    let bad = |message: String| {
        send(
            400,
            json!({"ok": false, "error": "unknown_stage", "message": message})
                .to_string()
                .as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    match fields.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            match spiral_core::stage_action::TargetStage::parse(text.trim()) {
                Some(stage) => Ok(Some(stage)),
                None => {
                    let spellings: Vec<&str> = spiral_core::stage_action::TargetStage::ALL
                        .iter()
                        .map(|stage| stage.as_str())
                        .collect();
                    Err(bad(format!(
                        "unknown {key} spelling {text:?} (the catalog stages: {spellings:?})"
                    )))
                }
            }
        }
        Some(_) => Err(bad(format!("{key} must be a string"))),
    }
}

/// The body's `run` field: the caller's run identity, required - the
/// authority model checks it against the item's active run.
fn stage_body_run(fields: &serde_json::Map<String, Value>) -> Result<u64, Vec<u8>> {
    let bad = |message: &'static str| -> Vec<u8> {
        send(
            400,
            json!({"ok": false, "error": "bad_body", "message": message})
                .to_string()
                .as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    match fields.get("run") {
        Some(Value::Number(number)) => match number.as_u64() {
            Some(run) => Ok(run),
            None => Err(bad(
                "run must be a non-negative integer (the caller's run identity)",
            )),
        },
        _ => Err(bad(
            "run is required (a non-negative integer, the caller's run identity)",
        )),
    }
}

/// `POST /api/stage_action` (issue #188): the catalog's move through
/// the store executor. Body: `item`, `to`, `run` required; `from` (the
/// caller's optimistic stage), `reason`, `urgent` optional, every
/// omitted field kept. `200` the move (moved / recorded / duplicate),
/// `400` a bad document, `403` off-mode or authority, `409` the held
/// state lock or a superseded run, `422` the merge gate, `429` the
/// cooldown, `500` the store failed.
fn api_stage_action(options: &Options, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let credential = match request_credential(options, request) {
        Ok(credential) => credential,
        Err(response) => return response,
    };
    if request.too_large {
        return json(
            413,
            json!({"ok": false, "error": "body_too_large",
                "message": "the request body is over the stage-action endpoint's size cap"}),
        );
    }
    let fields = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(fields)) => fields,
        _ => {
            return json(
                400,
                json!({"ok": false, "error": "bad_body",
                    "message": "the body must be one JSON object"}),
            )
        }
    };
    let item = match stage_body_item(&fields) {
        Ok(item) => item,
        Err(response) => return response,
    };
    // `to` is required: an absent or unknown one is the 400, never a
    // default.
    let to = match stage_body_stage(&fields, "to") {
        Ok(Some(to)) => to,
        Ok(None) => {
            return json(
                400,
                json!({"ok": false, "error": "bad_body",
                    "message": "to is required (the target stage's spelling)"}),
            )
        }
        Err(response) => return response,
    };
    let from = match stage_body_stage(&fields, "from") {
        Ok(from) => from,
        Err(response) => return response,
    };
    let run = match stage_body_run(&fields) {
        Ok(run) => run,
        Err(response) => return response,
    };
    let urgent = fields.get("urgent").and_then(Value::as_bool);
    let reason = match fields.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.trim().chars().take(500).collect::<String>()),
        Some(_) => {
            return json(
                400,
                json!({"ok": false, "error": "bad_body", "message": "reason must be a string"}),
            )
        }
    };
    let Some(policy) = stage_policy() else {
        return json(
            500,
            json!({"ok": false, "error": "factory_unavailable",
                "message": "the factory definition under the serve root failed to load - the stage-action catalog is mode-gated"}),
        );
    };
    let request = spiral_core::stage_action::MoveRequest {
        item: item.clone(),
        to,
        expected_from: from,
        reason: None,
        fields: spiral_core::stage_action::UpdateFields { urgent, reason },
    };
    let scopes = move_scopes_of(&credential);
    let now = system_now_seconds();
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                json!({"ok": false, "error": "store_open_failed", "message": e.to_string()}),
            )
        }
    };
    let actor = match spiral_store::stage_actions::StageActor::open(&home) {
        Ok(actor) => actor,
        Err(e) => {
            return json(
                500,
                json!({"ok": false, "error": "store_open_failed", "message": e.to_string()}),
            )
        }
    };
    match actor.execute(
        &store, &item, run, &scopes, &request, policy, now, None, None,
    ) {
        Ok(outcome) => json(200, stage_action_payload(&outcome)),
        Err(error) => {
            let code = stage_action_status(&error);
            json(
                code,
                json!({
                    "ok": false,
                    "error": stage_action_code(&error),
                    "message": stage_action_message(&error),
                }),
            )
        }
    }
}

fn system_now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// The success payload of one executed stage action.
fn stage_action_payload(outcome: &spiral_store::stage_actions::StageOutcome) -> Value {
    use spiral_store::stage_actions::StageOutcome;
    match outcome {
        StageOutcome::Moved {
            item,
            from,
            to,
            span_id,
            run,
            hooks,
        } => json!({
            "ok": true, "result": "moved", "item": item, "from": from,
            "to": to, "span": span_id, "run": run, "hooks": hooks,
        }),
        StageOutcome::Recorded {
            item,
            to,
            span_id,
            run,
        } => json!({
            "ok": true, "result": "recorded", "item": item, "to": to,
            "span": span_id, "run": run, "shadow": true,
        }),
        StageOutcome::Duplicate { item, to } => {
            json!({"ok": true, "result": "duplicate", "item": item, "to": to})
        }
    }
}

fn stage_action_status(error: &spiral_store::stage_actions::StageActionError) -> u16 {
    use spiral_core::stage_action::Refusal;
    use spiral_store::stage_actions::StageActionError;
    match error {
        StageActionError::Conflict(_) | StageActionError::Superseded => 409,
        StageActionError::Plan(Refusal::ModeOff) => 403,
        StageActionError::Plan(Refusal::Authority(_)) => 403,
        StageActionError::Plan(Refusal::MergeGateHolds { .. }) => 422,
        StageActionError::Plan(Refusal::Admission(_)) => 429,
        StageActionError::Plan(_) => 400,
        StageActionError::Io(_) => 500,
        StageActionError::Cancelled => 499,
    }
}

fn stage_action_code(error: &spiral_store::stage_actions::StageActionError) -> &'static str {
    use spiral_store::stage_actions::StageActionError;
    match error {
        StageActionError::Conflict(_) => "conflict",
        StageActionError::Superseded => "superseded",
        StageActionError::Plan(refusal) => refusal.code(),
        StageActionError::Io(_) => "write_failed",
        StageActionError::Cancelled => "cancelled",
    }
}

fn stage_action_message(error: &spiral_store::stage_actions::StageActionError) -> String {
    use spiral_core::stage_action::{AuthorityRefusal, Refusal};
    use spiral_store::stage_actions::StageActionError;
    match error {
        StageActionError::Conflict(reason) => {
            format!("the item's state lock is held: {reason}")
        }
        StageActionError::Superseded => {
            "the item's active run moved between the read and the lock - re-read and retry"
                .to_string()
        }
        StageActionError::Plan(Refusal::Authority(AuthorityRefusal::StaleRun {
            current_run,
            caller_run,
        })) => format!(
            "the caller's run {caller_run} was superseded by the item's active run {current_run}; authority is revoked"
        ),
        StageActionError::Plan(refusal) => {
            format!("the move was refused: {}", refusal.code())
        }
        StageActionError::Io(message) => format!("the store failed: {message}"),
        StageActionError::Cancelled => "the call was cancelled in flight".to_string(),
    }
}

// -------------------------------------------------- MCP tool surface (#188)

/// The MCP-style tool endpoint of `POST /api/mcp` (issue #188): the
/// JSON-RPC surface over the same catalog - `initialize`, the
/// `tools/list` generated from [`spiral_core::stage_action::catalog`]
/// and `tools/call` running the executor in process. The raw merge is
/// reachable by no tool name: it is not in the catalog the list and
/// the dispatch read from, and an unknown tool is an error.
pub fn mcp_tools_document() -> Value {
    let tools: Vec<Value> = spiral_core::stage_action::catalog()
        .actions
        .iter()
        .map(|action| {
            json!({
                "name": action.name,
                "description": action.description,
                "inputSchema": action.input_schema,
            })
        })
        .collect();
    json!({ "tools": tools })
}

/// `POST /api/mcp`: one JSON-RPC 2.0 request. Notifications (no `id`)
/// are accepted and answered with `204`; every call's answer is one
/// JSON-RPC response object.
fn api_mcp(options: &Options, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return json(
            413,
            json!({"jsonrpc": "2.0", "id": null,
                "error": {"code": -32700, "message": "the request body is over the MCP endpoint's size cap"}}),
        );
    }
    let fields = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(fields)) => fields,
        _ => {
            return json(
                400,
                json!({"jsonrpc": "2.0", "id": null,
                    "error": {"code": -32700, "message": "the body must be one JSON object"}}),
            )
        }
    };
    let Some(method) = fields.get("method").and_then(Value::as_str) else {
        return json(
            400,
            json!({"jsonrpc": "2.0", "id": fields.get("id").cloned(),
                "error": {"code": -32600, "message": "method is required"}}),
        );
    };
    // A notification (no `id`) never answers with a body - accepted
    // and dropped, the spec's shape.
    let id = match fields.get("id") {
        Some(id) => id.clone(),
        None => return send(204, b"", "application/json"),
    };
    match method {
        "initialize" => json(
            200,
            json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "spiral-stage", "version": "1.0.0"},
                }
            }),
        ),
        "tools/list" => json(
            200,
            json!({
                "jsonrpc": "2.0", "id": id,
                "result": mcp_tools_document(),
            }),
        ),
        "tools/call" => mcp_tools_call(options, request, &fields, &id),
        other => json(
            200,
            json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("unknown method {other:?}")},
            }),
        ),
    }
}

/// The `tools/call` arm: the named tool must be one the catalog
/// carries, its arguments the input schema's fields. The stage-move
/// tool and the guarded merge tool share the same executor the
/// `/api/stage_action` route serves.
fn mcp_tools_call(
    options: &Options,
    request: &Request,
    fields: &serde_json::Map<String, Value>,
    id: &Value,
) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let tool_error = |message: String| {
        json(
            200,
            json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32602, "message": message},
            }),
        )
    };
    let params = fields.get("params");
    let tool = params
        .and_then(|params| params.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let arguments = params
        .and_then(|params| params.get("arguments"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if spiral_core::stage_action::catalog_action(&tool).is_none() {
        let names: Vec<&str> = spiral_core::stage_action::catalog()
            .actions
            .iter()
            .map(|action| action.name)
            .collect();
        return tool_error(format!(
            "unknown tool {tool:?} (the catalog carries {names:?}) - no action outside the catalog is callable"
        ));
    }
    let credential = match request_credential(options, request) {
        Ok(credential) => credential,
        Err(response) => return response,
    };
    // The merge tool maps to the move with `to: merged`; the move tool
    // reads its own `to`.
    let to_stage = match tool.as_str() {
        spiral_core::stage_action::CATALOG_MERGE => {
            Some(spiral_core::stage_action::TargetStage::Merged)
        }
        _ => match stage_body_stage(&arguments, "to") {
            Ok(Some(stage)) => Some(stage),
            _ => None,
        },
    };
    let Some(to_stage) = to_stage else {
        return tool_error("to is required (the target stage's spelling)".into());
    };
    let run = match stage_body_run(&arguments) {
        Ok(run) => run,
        Err(_) => return tool_error("run is required (the caller's run identity)".into()),
    };
    let item = match stage_body_item(&arguments) {
        Ok(item) => item,
        Err(response) => {
            return tool_error(format!("bad item: {}", String::from_utf8_lossy(&response)))
        }
    };
    let from = match stage_body_stage(&arguments, "from") {
        Ok(from) => from,
        Err(_) => return tool_error("from is not one of the catalog's stage spellings".into()),
    };
    let urgent = arguments.get("urgent").and_then(Value::as_bool);
    let reason = match arguments.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.trim().chars().take(500).collect::<String>()),
        Some(_) => return tool_error("reason must be a string".into()),
    };
    let Some(policy) = stage_policy() else {
        return tool_error("the factory definition under the serve root failed to load".into());
    };
    let request = spiral_core::stage_action::MoveRequest {
        item: item.clone(),
        to: to_stage,
        expected_from: from,
        reason: None,
        fields: spiral_core::stage_action::UpdateFields { urgent, reason },
    };
    let scopes = move_scopes_of(&credential);
    let now = system_now_seconds();
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => return tool_error(format!("the store failed: {e}")),
    };
    let actor = match spiral_store::stage_actions::StageActor::open(&home) {
        Ok(actor) => actor,
        Err(e) => return tool_error(format!("the store failed: {e}")),
    };
    match actor.execute(
        &store, &item, run, &scopes, &request, policy, now, None, None,
    ) {
        Ok(outcome) => {
            let payload = stage_action_payload(&outcome).to_string();
            json(
                200,
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "content": [{"type": "text", "text": payload}],
                        "isError": false,
                    },
                }),
            )
        }
        Err(error) => {
            let payload = json!({
                "ok": false,
                "error": stage_action_code(&error),
                "message": stage_action_message(&error),
            });
            json(
                200,
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "content": [{"type": "text", "text": payload.to_string()}],
                        "isError": true,
                    },
                }),
            )
        }
    }
}

// ------------------------------------------------ pipeline control plane (#206)

/// `GET /api/pipelines` (issue #206): every stored definition, ordered
/// by name. A store without the `pipelines/` artifact answers an empty
/// list (`200`) - the same strictly-opt-in read `GET /api/triggers`
/// answers: nothing in the normal run path creates the artifact, so
/// its absence is "never configured", never "no data".
fn api_pipelines_list(options: &Options) -> Vec<u8> {
    let home = PathBuf::from(&options.home);
    let definitions = pipeline_store::list(&home);
    send(
        200,
        json!({
            "ok": true,
            "present": pipeline_store::present(&home),
            "pipelines": &definitions,
        })
        .to_string()
        .as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// `GET /api/automations` (issue #1650): the `automation/` store's
/// declared automations with their live state, the store's revision
/// and its presence flag, one JSON object. The read is the store's own
/// peek ([`spiral_store::automation_store::AutomationStore::peek_state`])
/// it never creates the directory - so a home without the store
/// answers `present: false` with an empty list (`200`): the same
/// strictly-opt-in read `GET /api/triggers` answers. An unreadable or
/// corrupt state file is a `500` carrying the read's error, never a
/// guess at the store's contents.
fn api_automations(options: &Options) -> Vec<u8> {
    let home = PathBuf::from(&options.home);
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let present = home.join("automation").is_dir();
    match spiral_store::automation_store::AutomationStore::peek_state(&home) {
        Ok(state) => json(
            200,
            json!({
                "ok": true,
                "present": present,
                "revision": state.revision,
                "automations": &state.automations,
            }),
        ),
        Err(e) => json(
            500,
            json!({"ok": false, "error": "read_failed",
                "message": format!("automation state: {e}")}),
        ),
    }
}

/// `GET /api/pipelines/{name}` (issue #206): one definition - the
/// store loads the document and re-checks its schema stamp. `404` a
/// name never stored, `400` a name that is no safe store key, `500` a
/// document this reader cannot speak.
fn api_pipeline_get(options: &Options, name: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let home = PathBuf::from(&options.home);
    match pipeline_store::load(&home, name) {
        Ok(Some(definition)) => json(200, json!({"ok": true, "definition": &definition})),
        Ok(None) => json(
            404,
            json!({"ok": false, "error": "unknown_pipeline",
                "message": format!("no pipeline of name {name:?}")}),
        ),
        Err(pipeline_store::PipelineStoreError::BadName(_)) => json(
            400,
            json!({"ok": false, "error": "bad_name",
                "message": format!("pipeline name {name:?} is not a safe store key")}),
        ),
        Err(e) => json(
            500,
            json!({"ok": false, "error": "read_failed", "message": e.to_string()}),
        ),
    }
}

/// `POST /api/pipelines` (issue #206): store one definition - the body
/// is the definition document itself. The store validates before any
/// write: a malformed body answers `400 bad_definition` with the parse
/// reason, an invalid document the same 400 carrying the whole
/// [`spiral_core::pipeline::pipeline_errors`] report, a name that is
/// no safe store key `400 bad_name`. The name decides the kind:
/// `201` when it is new, `200` when an existing definition is
/// replaced.
fn api_pipeline_create(options: &Options, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let definition: PipelineDefinition = match serde_json::from_slice(&request.body) {
        Ok(definition) => definition,
        Err(e) => {
            return json(
                400,
                json!({"ok": false, "error": "bad_definition",
                    "message": format!("the body is not a pipeline definition: {e}")}),
            )
        }
    };
    let home = PathBuf::from(&options.home);
    // The stored name decides the kind of the answer: a replace is a
    // deliberate re-store of one the caller already had.
    let existed = pipeline_store::load(&home, &definition.name)
        .map(|loaded| loaded.is_some())
        .unwrap_or(false);
    match pipeline_store::upsert(&home, &definition) {
        Ok(()) => json(
            if existed { 200 } else { 201 },
            json!({"ok": true, "created": !existed, "definition": &definition}),
        ),
        Err(pipeline_store::PipelineStoreError::Invalid(errors)) => json(
            400,
            json!({"ok": false, "error": "bad_definition",
                "message": errors.join("; "), "errors": &errors}),
        ),
        Err(pipeline_store::PipelineStoreError::BadName(name)) => json(
            400,
            json!({"ok": false, "error": "bad_name",
                "message": format!("pipeline name {name:?} is not a safe store key")}),
        ),
        Err(e) => json(
            500,
            json!({"ok": false, "error": "write_failed", "message": e.to_string()}),
        ),
    }
}

/// `POST /api/pipelines/delete` (issue #206): remove one definition by
/// `name`. `200` with `deleted: true`; `404` a name the store does not
/// hold, `400` a missing name or one no safe store key, `500` an I/O
/// failure.
fn api_pipeline_delete(options: &Options, caller_id: Option<&str>, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let fields = match trigger_body(request) {
        Ok(fields) => fields,
        Err(response) => return response,
    };
    let Some(name) = fields.get("name").and_then(Value::as_str) else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "name is required"}),
        );
    };
    let home = PathBuf::from(&options.home);
    let outcome = audited_delete(options, caller_id, request, "pipeline_delete", name, || {
        Ok(pipeline_store::delete(&home, name)?.then(|| Ok(pipeline_store::list(&home).len())))
    });
    match outcome {
        Ok(true) => json(200, json!({"ok": true, "deleted": true})),
        Ok(false) => json(
            404,
            json!({"ok": false, "error": "unknown_pipeline",
                "message": format!("no pipeline of name {name:?}")}),
        ),
        Err(RemovalError::Remove(pipeline_store::PipelineStoreError::BadName(_))) => json(
            400,
            json!({"ok": false, "error": "bad_name",
                "message": format!("pipeline name {name:?} is not a safe store key")}),
        ),
        Err(RemovalError::Remove(e)) => json(
            500,
            json!({"ok": false, "error": "write_failed", "message": e.to_string()}),
        ),
        Err(RemovalError::Audit(e)) => audit_failed(&e),
    }
}

/// `GET /api/pipelines/{name}/status` (issue #206): the named
/// pipeline's live loops - the [`live_loops`] fold over every
/// `pipeline_loop_iteration` span the trace store holds, the per-item
/// files and the fleet file alike (a pipeline step run without an item
/// stamps its spans into the fleet file). The fold answers the trace's
/// truth whatever the definitions store holds - a pipeline may have
/// runs recorded after its definition was removed. `?now=<unix
/// seconds>` pins the clock the in-flight elapsed times read, exactly
/// like its sibling status reads; the wall clock otherwise.
fn api_pipeline_status(options: &Options, name: &str, query: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let now = match parse_query(query)
        .iter()
        .find(|(key, _)| key == "now")
        .map(|(_, value)| value)
    {
        Some(text) => match text.parse::<u64>() {
            Ok(secs) => secs as f64,
            Err(_) => {
                return json(
                    400,
                    json!({"error": "bad_now", "message": "now must be unix seconds"}),
                )
            }
        },
        None => batch::unix_now() as f64,
    };
    let home = PathBuf::from(&options.home);
    let mut spans = Vec::new();
    match TraceStore::open(&home) {
        Ok(store) => {
            match store.read_all_items() {
                Ok(items) => {
                    let (per_item, _) = items.into_spans();
                    for item_spans in per_item.into_values() {
                        spans.extend(item_spans);
                    }
                }
                Err(e) => {
                    return json(
                        500,
                        json!({"ok": false, "error": "read_failed",
                            "message": format!("trace store listing: {e}")}),
                    )
                }
            }
            spans.extend(store.fleet_spans());
        }
        Err(e) => {
            return json(
                500,
                json!({"ok": false, "error": "read_failed",
                    "message": format!("trace store: {e}")}),
            )
        }
    }
    let loops: Vec<_> = live_loops(&spans, now)
        .into_iter()
        .filter(|live| live.pipeline == name)
        .collect();
    json(
        200,
        json!({"ok": true, "pipeline": name, "now": now, "loops": &loops}),
    )
}

/// The stage-history query's limits: page bound and chain depth.
const STAGE_HISTORY_LIMIT: usize = 20;
const STAGE_HISTORY_MAX_LIMIT: usize = 200;
const STAGE_HISTORY_MAX_CHAIN: usize = 50;

/// Every stage-scoped run of one stage: reads the trace store live, and
/// answers `{"stage", "status", "filter", "limit", "total",
/// "next_cursor", "parse_errors", "runs"}` - the runs newest first with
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
            "error": "stage parameter is required - one of intake, plan, \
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
                "error": format!("unknown status filter {text:?} - one of in_flight, success, interrupted, split, no_change_needed, failed"),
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

// ------------------------------------------------- the #124 data routes

/// GET /api/runs/{item}/logs (issue #124) - the run transcripts of one
/// work item: the newest run's log (or the `?run=N` query's) read
/// bounded (`spiral_store::run_logs`). Authorization ran in the
/// middleware (read `runs` + the item allow-list) before this handler.
fn api_run_logs(options: &Options, item_text: &str, query: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
            )
        }
    };
    let trace = store.read_item(&item);
    let runs = spiral_core::state::fold(&trace.spans).runs;
    let run = parse_query(query)
        .iter()
        .find(|(name, _)| name == "run")
        .and_then(|(_, value)| value.parse::<u64>().ok())
        .or_else(|| runs.last().copied());
    let Some(run) = run else {
        return json(
            404,
            serde_json::json!({"error": "no_run", "message": format!("{item_text}: no run to serve a log for")}),
        );
    };
    let Some(log) = run_logs::find_run_log(store.home(), run, &item) else {
        return json(
            404,
            serde_json::json!({"error": "no_log",
                "message": format!("{item_text}: no run log on file for run {run}")}),
        );
    };
    match run_logs::tail_lines(&log, 0, READ_TAIL_BYTES) {
        Ok((lines, _)) => {
            let mut body = lines.join("\n");
            body.push('\n');
            send(200, body.as_bytes(), "text/plain; charset=utf-8")
        }
        Err(e) => json(
            500,
            serde_json::json!({"error": "log_read", "message": format!("{e}")}),
        ),
    }
}

/// GET /api/runs/{item}/activity (issue #5310) - the tool calls the
/// newest run (or `?run=N`) has started and not ended, with their
/// arguments so far. Each answer replaces the one before it. A finished
/// run has none. `summary` counts how the run's calls ended (issue #4854),
/// or says why it cannot. Authorized like the logs route.
fn api_run_activity(options: &Options, item_text: &str, query: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
            )
        }
    };
    let spans = store.read_item(&item).spans;
    let runs = spiral_core::state::fold(&spans).runs;
    let run = parse_query(query)
        .iter()
        .find(|(name, _)| name == "run")
        .and_then(|(_, value)| value.parse::<u64>().ok())
        .or_else(|| runs.last().copied());
    let Some(run) = run.filter(|run| runs.contains(run)) else {
        return json(
            404,
            serde_json::json!({"error": "no_run", "message": format!("{item_text}: no such run")}),
        );
    };
    // The newest of the run's two boundary spans says whether it is over,
    // and a run that a later one followed is over too.
    let ended = runs.last() != Some(&run)
        || spans
            .iter()
            .rev()
            .filter(|span| span.run == Some(run))
            .find(|span| span.kind == "run_started" || span.kind == "run_finished")
            .is_some_and(|span| span.kind == "run_finished");
    let read = run_transcript(options, store.home(), &item, run);
    let (calls, summary) = match read {
        Ok(Some((session, messages))) => {
            let calls = match ended {
                true => Vec::new(),
                false => spiral_core::run_activity::unfinished_calls(&item, &session, &messages),
            };
            let summary = match run_window(&spans, run) {
                Some(window) => spiral_core::run_activity::call_summary(
                    &item, &session, &messages, ended, window,
                )
                .ok_or("the transcript is not this item's"),
                None => Err("this run has no recorded start"),
            };
            (calls, summary)
        }
        // A run that has written no session yet, or one run elsewhere.
        Ok(None) => (Vec::new(), Err("no session on this machine for this run")),
        Err(e) if !ended => {
            return json(
                502,
                serde_json::json!({"error": "transcript", "message": e}),
            )
        }
        Err(_) => (Vec::new(), Err("the transcript cannot be read")),
    };
    let summary = match summary {
        Ok(summary) => serde_json::json!(summary),
        Err(why) => serde_json::json!({"unavailable": why}),
    };
    json(
        200,
        serde_json::json!({"ok": true, "item": item_text, "run": run,
            "ended": ended, "calls": calls, "summary": summary}),
    )
}

/// From the run's `run_started` up to the next run's.
fn run_window(spans: &[Span], run: u64) -> Option<spiral_core::run_activity::RunWindow> {
    let started = |of: &dyn Fn(u64) -> bool| {
        spans
            .iter()
            .filter(|span| span.kind == "run_started" && span.run.is_some_and(of))
            .filter_map(|span| spiral_core::stage_action::ts_epoch_s(&span.ts))
            .map(|secs| (secs * 1000.0) as u64)
            .min()
    };
    Some(spiral_core::run_activity::RunWindow {
        start: started(&|other| other == run)?,
        end: started(&|other| other > run),
    })
}

/// The run's session, named by its log: the session and its newest
/// messages, read once. `None` when the run names none.
fn run_transcript(
    options: &Options,
    home: &std::path::Path,
    item: &ItemRef,
    run: u64,
) -> Result<Option<(Value, Value)>, String> {
    // Where a run log may be: the daemon's runs directory, `spiral run`'s
    // own and the store's mirror.
    let daemon = Some(options.daemon_dir.clone())
        .filter(|dir| !dir.is_empty())
        .or_else(|| find_daemon_home(options))
        .map(|dir| PathBuf::from(dir).join(run_logs::RUNS));
    let dirs: Vec<PathBuf> = [
        Some(PathBuf::from(&options.logs_dir)).filter(|dir| !dir.as_os_str().is_empty()),
        daemon,
        Some(home.join("runs")),
        Some(home.join(run_logs::RUNS)),
    ]
    .into_iter()
    .flatten()
    .collect();
    let Some(log) = run_logs::newest_run_log(&dirs, run, item) else {
        return Ok(None);
    };
    let window = run_logs::anchored_tail(&log, None, READ_TAIL_BYTES)
        .map_err(|e| format!("log read: {e}"))?;
    let lines = window.lines.iter().map(String::as_str);
    let Some(session) = spiral_core::run_activity::session_id(lines) else {
        return Ok(None);
    };
    let agent = spiral_exec::agent::OpenCodeRunner::from_home(home);
    let base = format!("/api/session/{session}");
    let info = agent.transcript_get(&base)?;
    let limit = spiral_core::run_activity::MESSAGE_LIMIT;
    let messages = agent.transcript_get(&format!("{base}/message?order=desc&limit={limit}"))?;
    Ok(Some((info, messages)))
}

/// GET /api/runs/{item}/result (issue #2033) - the workflow's top-level
/// output value for one finished run. The result is persisted only at
/// terminal states (merged, released, closed, failed, rolled back);
/// parked or suspended runs have no result. The read path normalizes
/// pre-existing bad-shape rows (step-shaped records) at read time.
fn api_run_result(options: &Options, item_text: &str, query: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
            )
        }
    };
    let trace = store.read_item(&item);
    let runs = spiral_core::state::fold(&trace.spans).runs;
    let run = parse_query(query)
        .iter()
        .find(|(name, _)| name == "run")
        .and_then(|(_, value)| value.parse::<u64>().ok())
        .or_else(|| runs.last().copied());
    let Some(run) = run else {
        return json(
            404,
            serde_json::json!({"error": "no_run", "message": format!("{item_text}: no run to serve a result for")}),
        );
    };

    // Read the persisted result from the store.
    match spiral_store::run_results::read_result(store.home(), &item.to_string(), run) {
        Ok(Some(output)) => {
            // Normalize the result at read time (pitfall d): a bad-shape
            // row (step-shaped record) is rejected.
            match spiral_store::run_results::normalize_result_row_for_output(&output) {
                Some(normalized) => json(
                    200,
                    serde_json::json!({
                        "item": item_text,
                        "run": run,
                        "output": normalized
                    }),
                ),
                None => json(
                    404,
                    serde_json::json!({"error": "invalid_result_shape",
                        "message": format!("{item_text}: run {run} has a step-shaped record stored as result")}),
                ),
            }
        }
        Ok(None) => {
            // No result persisted (parked/suspended run, or not yet terminal).
            json(
                404,
                serde_json::json!({"error": "no_result",
                    "message": format!("{item_text}: run {run} has no persisted result (parked, suspended, or not terminal)")}),
            )
        }
        Err(e) => json(
            500,
            serde_json::json!({"error": "result_read", "message": format!("{e}")}),
        ),
    }
}

/// GET /api/items/{item}/trace (issue #124) - the file download route:
/// one work item's raw trace file, served as it sits (the download
/// response headers carry `Content-Disposition: attachment`). The
/// route's permission additionally requires the field scope
/// ([`FIELD_SCOPE`]): the raw spans carry the provenance fields, and a
/// byte stream cannot be stripped the way a serialization can.
fn api_item_trace(options: &Options, item_text: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
            )
        }
    };
    let path = store.item_file_path(&item);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return json(
                404,
                serde_json::json!({"error": "not_found",
                    "message": format!("{item_text}: no trace file on file at {}", path.display())}),
            )
        }
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
            )
        }
    };
    let safe = item_text.replace('/', "__").replace('#', "_");
    // The download's name follows the payload (issue #289): the same
    // signature rule the artifact naming carries - gzip-compressed
    // bytes (the `1f 8b` magic on file) download with a `.jsonl.gz`
    // name and the gzip media type, so the extraction tools the
    // download feeds are never told a plain-file lie; everything else
    // names as it always has.
    let (ctype, filename) = if spiral_core::run_artifact::is_gzip_signature(&bytes) {
        ("application/gzip", format!("trace-{safe}.jsonl.gz"))
    } else {
        (
            "application/x-ndjson; charset=utf-8",
            format!("trace-{safe}.jsonl"),
        )
    };
    let disposition = format!("Content-Disposition: attachment; filename={filename}\r\n");
    send_extra(200, &bytes, ctype, &disposition)
}

/// The failure-log route's own read cap (issue #193): one anchored
/// window of the failed run's log is at most 512 KiB of complete lines
/// ending at the file's end - the outcome region, never the whole log
/// inline. Older lines page back one window at a time (`?offset=`),
/// the full-log fallback.
const FAILURE_LOG_CAP_BYTES: u64 = 512 * 1024;

/// The terminal-evidence slice's span budget (issue #193): the item's
/// last spans served as the trace-lines slice - the span count is
/// bounded, not the bytes, so a large `attrs` payload cannot bloat the
/// answer; the viewer renders what a scorecard row shows anyway.
const FAILURE_TERMINAL_SPANS: usize = 40;

/// GET /api/items/{item}/failure-log (issue #193) - one work item's
/// failure diagnostic, the dashboard's in-page viewer data: the
/// canonical run-log name the item's terminal spans record
/// (`view.failure_log`), the item's failure reason, and the log
/// slices that name resolves to -
///
/// * `trace_spans`: the item's last [`FAILURE_TERMINAL_SPANS`] spans,
///   one rendered JSON object per line - the terminal evidence the
///   failure reason and the log name come from; anchored to the
///   item's terminal spans, not to any byte prefix.
/// * `run_log`: one anchored window of the run's log file
///   (`spiral_store::run_logs::anchored_tail`) - the last
///   [`FAILURE_LOG_CAP_BYTES`] of complete lines at the file's end,
///   or, with a `?offset=` query (the page-back), ending there.
///
/// A log name that resolves to no file on the store (rotated or
/// deleted) is named in `missing` instead of being served - the
/// "clear error" the route owes. The response never carries a
/// filesystem path: names only, resolved server-side. The same
/// `failure_log` view field drives this endpoint, the dashboard and
/// the desktop's panel.
fn api_item_failure_log(options: &Options, item_text: &str, query: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
            )
        }
    };
    let trace = store.read_item(&item);
    let view = spiral_core::state::fold(&trace.spans);
    let state = serde_json::to_value(view.state).unwrap_or(Value::Null);
    let Some(name) = view.failure_log.clone() else {
        return json(
            404,
            serde_json::json!({"error": "no_failure_log",
                "message": format!("{item_text}: no failure log was recorded for this item's state")}),
        );
    };
    // The page-back anchor (`?offset=`): the window's end offset the
    // panel asked for; garbage sits ignored and the answer anchors at
    // the file's end.
    let end = parse_query(query)
        .iter()
        .find(|(key, _)| key == "offset")
        .and_then(|(_, value)| value.parse::<u64>().ok());
    let mut slices = Vec::new();
    // The terminal evidence (issue #193): the item's last spans, one
    // rendered object per line - where the failure reason and the log
    // name were read from.
    let total = trace.spans.len();
    let from = total.saturating_sub(FAILURE_TERMINAL_SPANS);
    let trace_lines: Vec<String> = trace.spans[from..]
        .iter()
        .map(|span| serde_json::to_string(span).unwrap_or_default())
        .collect();
    let trace_truncated = from > 0;
    slices.push(serde_json::json!({
        "source": "trace_spans",
        "offset": from,
        "next_offset": total,
        "truncated": trace_truncated,
        "lines": trace_lines,
    }));
    // The run-log window: the file the terminal spans' `attrs.log`
    // named, resolved through the store's `logs/runs/` area only.
    let mut truncated = trace_truncated;
    let mut missing = Vec::new();
    match run_logs::find_log_by_name(store.home(), &name)
        .filter(|log| run_logs::log_belongs(log, &item))
    {
        Some(log) => match run_logs::anchored_tail(&log, end, FAILURE_LOG_CAP_BYTES) {
            Ok(window) => {
                let window_truncated = window.before || window.end < window.size;
                slices.push(serde_json::json!({
                    "source": "run_log",
                    "name": window.name,
                    "offset": window.start,
                    "next_offset": window.end,
                    "size": window.size,
                    "before": window.before,
                    "truncated": window_truncated,
                    "lines": window.lines,
                }));
                truncated = trace_truncated || window_truncated;
            }
            Err(e) => missing.push(serde_json::json!({
                "name": name, "reason": format!("log read: {e}")
            })),
        },
        None => missing.push(serde_json::json!({
            "name": name,
            "reason": "no file on the store's logs/runs area (rotated or deleted)",
        })),
    }
    // A run with no finish on record has no class on its card; the latest
    // run's spans still say what there is to say.
    let stopped = scorecards(&trace.spans).pop();
    let reason_class = stopped
        .as_ref()
        .and_then(|card| card.reason_class)
        .unwrap_or_else(|| {
            let latest: Vec<_> = trace
                .spans
                .iter()
                .filter(|span| span.run == view.runs.last().copied())
                .collect();
            spiral_core::failure_reason::classify(&latest)
        });
    json(
        200,
        serde_json::json!({
            "item": item.to_string(),
            "state": state,
            "reason_class": reason_class,
            "last_reply": stopped.as_ref().and_then(|card| card.last_reply.as_deref()),
            "failure_reason": view.failure_reason,
            "failed_step": view.failed_step,
            "failure_cause": stopped.as_ref().and_then(|card| card.failure_cause.as_deref()),
            "failure_log": name,
            "log_slices": slices,
            "truncated": truncated,
            "missing": missing,
        }),
    )
}

/// The trace-store home of an [`Options`] (the routes' shared
/// resolution: an explicit home wins, else the SPIRAL_HOME default);
/// `pub` because the serve boot's observability half shares it.
pub fn resolve_home(options: &Options) -> PathBuf {
    if options.home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(&options.home)
    }
}

/// The isolated-desktop provider manager the daemon starts with
/// (issue #1561): budgets from the factory root's definitions -
/// fail-soft to the factory defaults when the factory cannot load -
/// the trace store under the daemon's home, and the startup detection
/// run once per start: its structured [`spiral_core::desktop::
/// UnsupportedReason`] logged verbatim (never inferred again), and
/// every VM the store still remembers reaped. Fail-soft all the way:
/// a store that will not open degrades to no persistence, never a
/// refusal to serve (the daemon serves where the bare open would
/// leave it down, the same posture the guarded store init takes).
pub fn desktop_manager_for(options: &Options) -> Arc<crate::desktop::DesktopManager> {
    let home = resolve_home(options);
    let (budgets, factory_version) =
        match spiral_store::factory_files::load_factory(&options.factory_root_path()) {
            Ok((factory, _invariants, version)) => (
                crate::desktop::DesktopManager::budgets_from(&factory),
                version,
            ),
            Err(_) => (
                crate::desktop::DesktopManager::default_budgets(),
                "unknown".to_string(),
            ),
        };
    // The home failed and the temp fallback failed: log and degrade.
    // The manager's record() is fail-soft, so spans that do not
    // write are printed, never fatal.
    let store = match spiral_store::trace::TraceStore::open(&home) {
        Ok(store) => store,
        Err(_) => match spiral_store::trace::TraceStore::open(std::env::temp_dir()) {
            Ok(store) => store,
            Err(_) => {
                failure_log::log_failure(&FailureMetadata::new("serve.store", -1, 0, 0));
                // The temp dir is a real directory and open() only
                // creates subdirectories under it; if that failed too
                // the process could not run at all. Try once more and
                // degrade to an unusable store the appends fail on
                // (the manager is fail-soft) if it somehow fails again.
                spiral_store::trace::TraceStore::open(std::env::temp_dir()).unwrap_or_else(|_| {
                    unreachable!("the temp dir opened above; the second open cannot fail")
                })
            }
        },
    };
    let manager = Arc::new(crate::desktop::DesktopManager::new(
        budgets,
        home,
        store,
        factory_version,
    ));
    // The startup detection (pitfall b): run once, log verbatim.
    if let spiral_core::desktop::HostSupport::Unsupported { reason } = manager.detect() {
        eprintln!(
            "spiral serve: desktop provider unsupported: [{}] {}",
            reason.tag(),
            reason
        );
    }
    let reaped = manager.reap_orphans();
    if reaped > 0 {
        eprintln!("spiral serve: reaped {reaped} desktop(s) left by a previous run");
    }
    let unreaped = manager.unreaped();
    if unreaped > 0 {
        eprintln!(
            "spiral serve: could not stop {unreaped} desktop(s) left by a previous run; \
             they stay on record and the next start tries again"
        );
    }
    manager
}

// -------------------------------------------------------- switch API (#199)

/// The json convenience of this route family: one code + one value.
fn switch_send(code: u16, value: Value) -> Vec<u8> {
    send(
        code,
        value.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The switch routes' flag gate (issue #199): the API layer resolves
/// the canonical flag itself and refuses before any body is read or
/// any store is opened. The store's own gate is the second, independent
/// rejection - either layer's refusal must hold even if the other was
/// bypassed, so neither can be told "on" by the other.
fn switch_flag_off_response() -> Vec<u8> {
    switch_send(
        403,
        serde_json::json!({
            "error": "flag_off",
            "message": format!(
                "the {} flag is off; the model-source switch is unavailable",
                spiral_core::switches::FLAG_ENV
            ),
        }),
    )
}

/// The factory the switch routes plan against: the cwd's `factory/`
/// files, the same resolution `spiral serve` and the review routes
/// assume. A load error is a configuration problem, not a switch
/// error: 500 `factory_unavailable`, nothing planned, nothing written.
fn switch_factory_or_fail() -> Result<(spiral_core::factory::Factory, String), Vec<u8>> {
    match review_factory() {
        Some(pair) => Ok(pair),
        None => Err(switch_send(
            500,
            serde_json::json!({
                "error": "factory_unavailable",
                "message": "factory/factory.toml could not be loaded - no switch can be planned",
            }),
        )),
    }
}

/// The switch store's errors carry their own message; this maps one
/// onto the route's status + shape (issue #199's error paths - and
/// `preview`'s zero-write contract holds on every one of them).
fn switch_error_response(error: &spiral_store::switch_store::SwitchStoreError) -> Vec<u8> {
    use spiral_store::switch_store::SwitchStoreError;
    let (code, kind) = match error {
        SwitchStoreError::FlagOff => (403, "flag_off"),
        SwitchStoreError::Busy(_) => (503, "switch_busy"),
        SwitchStoreError::Stale(_) => (409, "switch_stale"),
        SwitchStoreError::Refused(_) => (409, "switch_refused"),
        SwitchStoreError::Io(_) => (500, "switch_store_error"),
    };
    switch_send(
        code,
        serde_json::json!({"error": kind, "message": error.to_string()}),
    )
}

/// The body's `source` field, trimmed - the request's `provider/model`
/// target. An oversized body is refused unread; anything without one
/// non-empty string field is a 400 before any effect.
fn switch_body_source(request: &Request) -> Result<String, Vec<u8>> {
    if request.too_large {
        return Err(switch_send(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the switch endpoint's size cap"}),
        ));
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        _ => {
            return Err(switch_send(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the switch body must be one JSON object with a \"source\" field"}),
            ))
        }
    };
    let source = body
        .get("source")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    match source {
        Some(source) => Ok(source),
        None => Err(switch_send(
            400,
            serde_json::json!({"error": "bad_source",
                "message": "the switch body must carry a non-empty \"source\" (provider/model)"}),
        )),
    }
}

/// The store the switch routes act on (the resolved home's `switch/`
/// subtree), or the 500 it reports.
fn switch_store_or_fail(
    options: &Options,
) -> Result<spiral_store::switch_store::SwitchStore, Vec<u8>> {
    let home = resolve_home(options);
    spiral_store::switch_store::SwitchStore::open(&home).map_err(|e| {
        switch_send(
            500,
            serde_json::json!({"error": "switch_store_error",
                    "message": format!("could not open the switch store: {e}")}),
        )
    })
}

/// The automations' live state and the account directory the owner
/// policy resolves against - the reads a plan (preview or confirm)
/// needs, taken fresh by every call (fail-soft here: an unread
/// automation store is empty and an unread directory is `None`, where
/// the owner policy resolves every owner-carrying automation to
/// "unresolvable" - fail-closed, reported, never converted). The read
/// is the store's peek (absent document = empty state, directories
/// created by nobody), so a preview never creates any subtree - the
/// zero-write contract covers directory entries too.
fn switch_inputs_reads(
    options: &Options,
) -> (
    Vec<spiral_core::automation::LiveAutomation>,
    Option<spiral_core::owners::AccountDirectory>,
) {
    let home = resolve_home(options);
    let automations = spiral_store::automation_store::AutomationStore::peek_state(&home)
        .map(|state| state.automations)
        .unwrap_or_default();
    let directory = spiral_store::owner_directory::OwnerDirectory::default_store()
        .ok()
        .and_then(|directory| directory.accounts().ok())
        .and_then(|accounts| spiral_core::owners::AccountDirectory::build(accounts).ok());
    (automations, directory)
}

/// The queued and in-flight work (issue #199): the items whose folded
/// state is queued or mid-run - the rows a switch stamps, and the
/// plan's `queued_in_flight` list. The read never creates the trace
/// store's subtrees: a home without `traces/` has no folded work at
/// all, and the absence answers before [`TraceStore::open`]'s
/// first-run creation could count as a write (the preview's
/// zero-write contract).
fn switch_affected_items(options: &Options) -> Vec<spiral_core::span::ItemRef> {
    let home = resolve_home(options);
    if !home.join("traces").is_dir() {
        return Vec::new();
    }
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(_) => return Vec::new(),
    };
    let (spans_by_item, _) = match store.read_all_items() {
        Ok(batch) => batch.into_spans(),
        Err(_) => return Vec::new(),
    };
    let views = spiral_core::state::fold_batch(&spans_by_item);
    views
        .into_iter()
        .filter(|(_, view)| {
            matches!(
                view.state,
                Some(spiral_core::state::ItemState::Queued)
                    | Some(spiral_core::state::ItemState::Building)
                    | Some(spiral_core::state::ItemState::Verifying)
            )
        })
        .map(|(item, _)| item)
        .collect()
}

/// POST /api/switch/preview (issue #199): the read-only plan. The store
/// takes no lock, opens no write, and reconciles no interrupted
/// transaction - every refusal path (flag off, unenrolled, a malformed
/// target, a defective directory) leaves the store tree byte-identical,
/// which the preview regression test proves on the filesystem.
fn api_switch_preview(options: &Options, request: &Request) -> Vec<u8> {
    // The route's own gate first - before the body is even read.
    if !spiral_core::switches::flag_enabled_env() {
        return switch_flag_off_response();
    }
    let to = match switch_body_source(request) {
        Ok(to) => to,
        Err(response) => return response,
    };
    let (factory, _factory_version) = match switch_factory_or_fail() {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    // The store peek: the committed document read without creating the
    // `switch/` subtree - the preview creates nothing, whatever it
    // answers.
    let recorded_state =
        match spiral_store::switch_store::SwitchStore::peek_state(resolve_home(options)) {
            Ok(state) => state,
            Err(e) => return switch_error_response(&e),
        };
    let (automations, directory) = switch_inputs_reads(options);
    let inputs = spiral_core::switches::SwitchInputs {
        enrolled: factory.switch.enrolled,
        chain: &factory.models.chain,
        recorded: recorded_state.source.as_deref(),
        automations: &automations,
        directory: directory.as_ref(),
        queued_in_flight: switch_affected_items(options),
    };
    // The plan is the pure layer's, computed here directly - the route
    // touches no store instance at all, so the preview writes nothing
    // on any path (flag gate → 403, unenrolled/malformed/directory →
    // 409, the happy plan → 200; the store tree is byte-identical
    // throughout, which the store-side regression test proves too).
    match spiral_core::switches::plan(&inputs, &to, true) {
        Ok(plan) => {
            let impact = spiral_core::switches::Impact::of(&plan);
            switch_send(
                200,
                serde_json::json!({
                    "from": plan.from,
                    "to": plan.to,
                    "revision": recorded_state.revision,
                    "enrolled": factory.switch.enrolled,
                    "automations": plan.impacts,
                    "conversions": plan.conversions,
                    "blocked": plan.blocked,
                    "blocked_any": impact.blocked_any,
                    "queued_in_flight": impact.queued_in_flight,
                }),
            )
        }
        Err(e) => {
            use spiral_core::switches::SwitchError;
            let (code, kind) = match e {
                SwitchError::FlagOff => (403, "flag_off"),
                SwitchError::NotEnrolled
                | SwitchError::BadSource(_)
                | SwitchError::Directory(_) => (409, "switch_refused"),
            };
            switch_send(
                code,
                serde_json::json!({"error": kind, "message": e.to_string()}),
            )
        }
    }
}

/// POST /api/switch/confirm (issue #199): the atomic transaction. The
/// store gates the flag itself again, takes the row lock, completes any
/// interrupted transaction, answers an already-committed repeat
/// idempotently from the committed document's own history, refuses a
/// stale plan against the recorded `from` read just above (re-verified
/// under the lock), and commits by the snapshot → journal → rename
/// sequence. Blocked automations ride through untouched and reported.
fn api_switch_confirm(options: &Options, request: &Request) -> Vec<u8> {
    if !spiral_core::switches::flag_enabled_env() {
        return switch_flag_off_response();
    }
    let to = match switch_body_source(request) {
        Ok(to) => to,
        Err(response) => return response,
    };
    let (factory, factory_version) = match switch_factory_or_fail() {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let store = match switch_store_or_fail(options) {
        Ok(store) => store,
        Err(response) => return response,
    };
    // The recorded source, read OUTSIDE the lock as the plan's terms -
    // the confirm re-reads under its lock and refuses the moved state
    // (a silent overwrite is never an outcome). `None` = unset: the
    // chain head was the source the preview rendered, and that exact
    // unset state is what must still stand.
    let expected_from = match store.state() {
        Ok(state) => state.source,
        Err(e) => return switch_error_response(&e),
    };
    let (automations, directory) = switch_inputs_reads(options);
    let confirm_request = spiral_store::switch_store::ConfirmRequest {
        enrolled: factory.switch.enrolled,
        chain: factory.models.chain.clone(),
        to,
        expected_from,
        automations,
        directory,
        queued_in_flight: switch_affected_items(options),
    };
    match store.confirm(&factory_version, &confirm_request) {
        Ok(outcome) => switch_send(
            200,
            serde_json::json!({
                "idempotent": outcome.idempotent,
                "transition": outcome.transition,
                "revision": outcome.revision,
                "converted": outcome.converted,
                "blocked": outcome.blocked,
                "stamped": outcome.stamped,
                "pending": outcome.pending,
            }),
        ),
        Err(e) => switch_error_response(&e),
    }
}

/// POST /api/switch/rollback (issue #199): restore the saved snapshot
/// exactly, at a fresh revision, and drop the snapshot only once the
/// restore landed - then stamp `model_source_rolled_back`. A store
/// without a snapshot, or with one matching neither the committed
/// state nor the state it preceded, refuses without guessing.
fn api_switch_rollback(options: &Options, request: &Request) -> Vec<u8> {
    if !spiral_core::switches::flag_enabled_env() {
        return switch_flag_off_response();
    }
    // The body carries no fields the rollback needs; an oversized one
    // is still refused unread (the request cap is unconditional).
    if request.too_large {
        return switch_send(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the switch endpoint's size cap"}),
        );
    }
    let (_factory, factory_version) = match switch_factory_or_fail() {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let store = match switch_store_or_fail(options) {
        Ok(store) => store,
        Err(response) => return response,
    };
    match store.rollback(&factory_version, &switch_affected_items(options)) {
        Ok(outcome) => switch_send(
            200,
            serde_json::json!({
                "idempotent": outcome.idempotent,
                "transition": outcome.transition,
                "revision": outcome.revision,
                "converted": outcome.converted,
                "stamped": outcome.stamped,
                "pending": outcome.pending,
            }),
        ),
        Err(e) => switch_error_response(&e),
    }
}

// ---------------------------------------------------- worktree graph (#1775)

/// The `local.toml` under the spiral home that names the runner's repo
/// checkouts (`[repos]`), the same file the intake wiring reads.
const LOCAL_TOML: &str = "local.toml";

/// The capability flag the graph endpoint advertises (issue #1775): an
/// older client sees the flag and degrades gracefully instead of
/// erroring on an unknown endpoint.
const GRAPH_CAPABILITY: &str = "graph.v1";

/// GET /api/items/{item}/graph (issue #1775) - the read-only commit graph
/// of the work item's worktree, served as bounded JSON. One `git
/// rev-list` invocation per request, capped on both records
/// ([`spiral_core::graph::MAX_COMMITS`]) and bytes; the revisions end with
/// `--` so a file named `HEAD` cannot hijack them; lanes are the item's
/// own ref namespace, filtered server-side; a truncated stream renders
/// the surviving records plus a `+` marker and a dropped count, never a
/// partial record.
fn api_item_graph(options: &Options, item_text: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        Err(e) => {
            return json(
                400,
                serde_json::json!({"error": "bad_item", "message": format!("{item_text}: {e}")}),
            )
        }
    };
    let home = resolve_home(options);
    // The workspace boundary: the repo checkouts come from the home's
    // local.toml [repos]; a request can only ever reach a checkout the
    // runner home names - never a path of its own choosing.
    let Some(repo) = repo_checkout_for(&home, &item) else {
        return json(
            404,
            serde_json::json!({"error": "no_repo",
                "message": format!("{item_text}: no checkout in {} [repos]", home.join(LOCAL_TOML).display())}),
        );
    };
    // The worktree under the repo (`<repo>/wt/<worktree-name>`), the
    // layout the runner's agent wires create.
    let worktree = worktree_dir_for(&repo, item.issue);
    if !worktree.is_dir() {
        return json(
            404,
            serde_json::json!({"error": "no_worktree",
                "message": format!("{item_text}: no worktree at {}", worktree.display())}),
        );
    }
    match read_worktree_graph(&worktree) {
        Ok(graph) => json(200, graph),
        Err(e) => json(
            502,
            serde_json::json!({"error": "git_read", "message": e.to_string()}),
        ),
    }
}

/// GET /api/items/{item}/branch (issue #4687) - the branch the item's
/// newest run's worktree is on now. `branch` is `null` whenever that is not
/// certain, and `state` says why; a failing Git is a `502`, never an
/// earlier answer. The branch the trace recorded at dispatch (the
/// checkout's, not the worktree's) rides apart under `recorded`.
fn api_item_branch(options: &Options, item_text: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let failed = |error: &str, message: String| {
        json(502, serde_json::json!({"error": error, "message": message}))
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        Err(e) => {
            return json(
                400,
                serde_json::json!({"error": "bad_item", "message": format!("{item_text}: {e}")}),
            )
        }
    };
    let home = resolve_home(options);
    let Some(repo) = repo_checkout_for(&home, &item) else {
        return json(
            404,
            serde_json::json!({"error": "no_repo",
                "message": format!("{item_text}: no checkout in {} [repos]", home.join(LOCAL_TOML).display())}),
        );
    };
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => return failed("trace_store", e.to_string()),
    };
    let spans = store.read_item(&item).spans;
    let names: Vec<&str> = spans
        .iter()
        .filter(|span| span.kind == "run_started" || span.kind == RUN_WORKTREE_KIND)
        .filter_map(|span| span.attrs.get("worktree")?.as_str())
        .collect();
    let live =
        spiral_exec::branch_status::find_worktree(&repo, item.issue, &names).and_then(|found| {
            let status = match &found {
                Some(path) => spiral_exec::branch_status::read(path)?,
                None => BranchStatus::MissingPath,
            };
            Ok((found, status))
        });
    let (worktree, status) = match live {
        Ok(live) => live,
        Err(e) => return failed("git_read", e),
    };
    let recorded = spiral_core::state::fold(&spans).base_branch;
    let mut body = status.to_json();
    body["capability"] = "branch.v1".into();
    body["item"] = item_text.into();
    body["worktree"] = worktree.map(|path| path.display().to_string()).into();
    body["recorded"] = serde_json::json!({"base_branch": recorded, "historical": true});
    json(200, body)
}

/// The checkout path the home's local.toml `[repos]` names for the item's
/// `owner/repo` (the first `[repos]` entry that matches); `None` when the
/// home has no readable local.toml or names no such checkout.
fn repo_checkout_for(home: &Path, item: &ItemRef) -> Option<PathBuf> {
    let text = std::fs::read_to_string(home.join(LOCAL_TOML)).ok()?;
    let runner_home = spiral_core::runner::runner_home_config(&text)?;
    let key = format!("{}/{}", item.owner, item.repo);
    runner_home.repos.get(&key).map(PathBuf::from)
}

/// The environment-eligibility route of issue #1699: `GET
/// /api/items/<item>/eligibility` - the assignment map's why and
/// where, read back from the trace. The response carries the item's
/// whole eligibility history: every environment evaluation (verdict,
/// machine-checkable reason code, human-readable message, the
/// observed values the verdict rested on, and the evaluation
/// timestamp), every superseded record marked stale so a
/// failing-then-recovering scratch root reads as history and never
/// rewritten away, and every fallback decision (the rejected
/// environment, its reason, and the chosen replacement). The
/// workitems payload already serialises the same fields through
/// `ItemView`; this endpoint is the focused read for a single item -
/// the same shape, so a client that reads either gets one contract.
fn api_item_eligibility(options: &Options, item_text: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        Err(e) => {
            return json(
                400,
                serde_json::json!({"error": "bad_item", "message": format!("{item_text}: {e}")}),
            )
        }
    };
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
            )
        }
    };
    let trace = store.read_item(&item);
    let view = spiral_core::state::fold(&trace.spans);
    let evaluations: Vec<Value> = view
        .eligibility_evaluations
        .iter()
        .map(|evaluation| serde_json::to_value(evaluation).unwrap_or(Value::Null))
        .collect();
    let fallbacks: Vec<Value> = view
        .fallbacks
        .iter()
        .map(|fallback| serde_json::to_value(fallback).unwrap_or(Value::Null))
        .collect();
    json(
        200,
        serde_json::json!({
            "item": item_text,
            "evaluations": evaluations,
            "fallbacks": fallbacks,
        }),
    )
}

/// The worktree directory the runner wires for an issue number: the
/// `<repo>/wt/<worktree-name>` layout of the agent's worktree wiring.
fn worktree_dir_for(repo: &Path, issue: u64) -> PathBuf {
    // The name shape mirrors `spiral_core::runner::worktree_name` minus the
    // timestamp digits: the graph route reads whatever worktree the item
    // left behind, so it scans `wt/` for the issue's worktree instead of
    // guessing one.
    let prefix = format!("issue-{issue}-");
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(repo.join("wt"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok().map(|e| e.path()))
                .filter(|path| {
                    path.is_dir()
                        && path
                            .file_name()
                            .map(|name| name.to_string_lossy().starts_with(&prefix))
                            .unwrap_or(false)
                })
                .collect()
        })
        .unwrap_or_default();
    // Newest first by name (the digit suffixes are compact timestamps, so
    // lexicographic order is chronological). `sort` + `pop` takes the last
    // element, so the candidates sort ascending and pop hands back the
    // newest name - reversing first would return the oldest instead.
    candidates.sort();
    candidates
        .pop()
        .unwrap_or_else(|| repo.join("wt").join(format!("{prefix}unknown")))
}

/// One bounded `git rev-list` read of a worktree's graph: the refs of the
/// worktree's own branch namespace first (server-side ref filtering), then
/// the bounded revision list. `Err` carries the git failure for the 502.
fn read_worktree_graph(worktree: &Path) -> Result<Value, String> {
    let refs = worktree_refs(worktree)?;
    let revisions: Vec<String> = if refs.is_empty() {
        // No branch of the item's namespace resolved (a detached worktree,
        // say): HEAD is the only honest revision, still `--`-terminated.
        vec!["HEAD".to_string()]
    } else {
        refs
    };
    let args = spiral_core::graph::rev_list_args(&revisions);
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(&args)
        .output()
        .map_err(|e| format!("git rev-list failed to spawn: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git rev-list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let read = spiral_core::graph::parse_rev_list(&output.stdout);
    // The true total for the `+` marker (issue #1775): `--count` replaces
    // the record stream with the total, so the total is its own cheap
    // invocation - no object reading, still one bounded `--`-terminated
    // revision list. An unreadable total degrades to `None`, never a guess.
    let count_args = spiral_core::graph::rev_count_args(&revisions);
    let count_output = std::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(&count_args)
        .output()
        .map_err(|e| format!("git rev-list --count failed to spawn: {e}"))?;
    let total = if count_output.status.success() {
        spiral_core::graph::parse_count(&count_output.stdout)
    } else {
        None
    };
    // Truncated whenever the cap or the byte boundary clipped the stream:
    // the rendered count alone would lie. The `+` marker rides the total
    // (the issue's "count plus '+' marker"); the parsed stream's dropped
    // records count too, so a half-cut trailing record is never silent.
    let truncated = read.dropped > 0
        || read.byte_truncated
        || total.is_some_and(|total| total > read.commits.len());
    let rendered: Vec<Value> = read
        .commits
        .iter()
        .map(|commit| {
            serde_json::json!({
                "hash": commit.hash,
                "short_hash": commit.short_hash(),
                "parents": commit.parents,
            })
        })
        .collect();
    let marker = if truncated { "+" } else { "" };
    Ok(serde_json::json!({
        "capability": GRAPH_CAPABILITY,
        "worktree": worktree.display().to_string(),
        "commits": rendered,
        "count": rendered.len(),
        "total": total,
        "marker": marker,
        "truncated": truncated,
        "dropped": read.dropped,
    }))
}

/// The worktree's own branch namespace, newest first (the lane set): the
/// `refs/heads/opencode/<worktree-name>` branches of the worktree's own
/// name, collected server-side with a bounded `for-each-ref`. `Err`
/// carries the git failure for the 502.
fn worktree_refs(worktree: &Path) -> Result<Vec<String>, String> {
    let name = worktree
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let namespace = format!("refs/heads/opencode/{name}");
    let args = spiral_core::graph::ref_filter_args(&namespace);
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(&args)
        .output()
        .map_err(|e| format!("git for-each-ref failed to spawn: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git for-each-ref failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let refs: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    Ok(refs)
}

// ------------------------------------------------- diff API + watch (#1567)

/// The largest diff the route returns whole (bytes): past this the
/// response is flagged `truncated` and the client falls back to a
/// per-file read. Bounded so one enormous generated file cannot blow up
/// a diff tab's memory - the tab degrades, it never OOMs.
const DIFF_MAX_BYTES: usize = 2 * 1024 * 1024;

/// The largest per-file list the route returns whole: the same bound
/// the worktree lane set uses, so a worktree with a huge generated tree
/// still answers.
const DIFF_MAX_FILES: usize = 512;

/// The raw worktree snapshot the diff route and the watch loop share
/// (issue #1567): the directory walk - the edge-side I/O of pitfall 1,
/// reading each file's bytes and mtime here and handing them to the
/// pure [`spiral_core::worktree_watch::stamp`] to shape the stamp. The
/// `.git` directory is skipped (a watcher that stamped it would fire on
/// every internal git write) and a file that cannot be read is skipped,
/// never fatal: the next poll re-reads it.
fn scan_worktree_snapshot(worktree: &Path) -> spiral_core::worktree_watch::FileSnapshot {
    let mut snapshot = spiral_core::worktree_watch::FileSnapshot::new();
    let mut stack = vec![worktree.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if path.file_name().is_some_and(|n| n == ".git") {
                    continue;
                }
                stack.push(path);
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let mtime_ms = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let (relative, stamp) = spiral_core::worktree_watch::stamp(
                &path,
                worktree,
                &bytes,
                mtime_ms,
                metadata.len(),
            );
            snapshot.insert(relative, stamp);
        }
    }
    snapshot
}

/// The diff payload for one worktree: `diff`, `files`, `freshness` and
/// `truncated`, shaped for the desktop tab and the JSON contract at once.
///
/// The diff is the worktree's `git diff HEAD` (its own branch), the
/// file list is the porcelain status, and the freshness stamp is the
/// raw-worktree comparison the watch loop also uses: pitfall 1 of
/// issue #1567 - a write that never produced a trace event still moves
/// the stamp, because the scan reads the worktree itself, not the
/// event feed. `previous` is the last scan's snapshot (empty on a cold
/// read), so the stamp's `changed_files` lists what moved since then.
fn read_worktree_diff(
    worktree: &Path,
    previous: &spiral_core::worktree_watch::FileSnapshot,
    now_ms: u64,
) -> Result<Value, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["--no-pager", "diff", "HEAD"])
        .output()
        .map_err(|e| format!("git diff failed to spawn: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git diff failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .map_err(|e| format!("git status failed to spawn: {e}"))?;
    // A failed read is not a clean tree (issue #5196).
    if !status.status.success() {
        return Err(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        ));
    }
    let mut files: Vec<Value> = String::from_utf8_lossy(&status.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            // Porcelain v1: the XY status is columns 0..3, the path
            // follows (with rename arrows kept whole).
            let path = line
                .get(3..)
                .unwrap_or("")
                .trim_start()
                .rsplit(" -> ")
                .next()
                .unwrap_or("")
                .to_string();
            serde_json::json!({ "status": line.get(0..2).unwrap_or("??"), "path": path })
        })
        .collect();
    files.truncate(DIFF_MAX_FILES);
    // The raw scan (pitfall 1): the worktree as it is *now*, stamped
    // against the previous scan. The scan's own snapshot is returned so
    // the caller (the route's cold read keeps its own) can chain.
    let snapshot = scan_worktree_snapshot(worktree);
    let (added, removed, modified) = spiral_core::worktree_watch::scan_changes(previous, &snapshot);
    let mut changed_files: Vec<String> = added
        .iter()
        .chain(removed.iter())
        .chain(modified.iter())
        .cloned()
        .collect();
    changed_files.truncate(DIFF_MAX_FILES);
    let freshness = spiral_core::worktree_watch::DiffFreshness {
        last_change_ms: Some(now_ms),
        revision: 1,
        changed_files,
    };
    let mut diff = String::from_utf8_lossy(&output.stdout).into_owned();
    let truncated = diff.len() > DIFF_MAX_BYTES;
    if truncated {
        diff.truncate(DIFF_MAX_BYTES);
    }
    let mut payload = serde_json::json!({
        "capability": "diff.v1",
        "worktree": worktree.display().to_string(),
        "diff": diff,
        "files": files,
        "files_count": files.len(),
        "freshness": freshness.to_value(),
        "changed_files": freshness.changed_files.len(),
        "added": added.len(),
        "removed": removed.len(),
        "modified": modified.len(),
        "truncated": truncated,
    });
    // The watcher chains its snapshots through this call; the route's
    // cold read discards it (the snapshot is the watcher's state, not
    // the contract's - the JSON response never carries it).
    let snapshot_value = serde_json::json!({
        "files": snapshot.len(),
    });
    payload["snapshot"] = snapshot_value;
    Ok(payload)
}

/// The worktree's `git diff` against its own branch, plus the
/// changed-file list and the freshness stamp (issue #1567): the JSON
/// contract of the auto-refreshing diff tab. `GET /api/items/{item}/diff`
/// the same home resolution and the same error shapes as the graph
/// route of #1775: `400 bad_item`, `404 no_repo`, `404 no_worktree`,
/// `502 git_read`.
fn api_item_diff(options: &Options, item_text: &str) -> Vec<u8> {
    let item = match spiral_core::span::ItemRef::parse(item_text) {
        Ok(item) => item,
        Err(_) => return send(400, br#"{"error":"bad_item"}"#, "application/json"),
    };
    let home = resolve_home(options);
    let Some(repo) = repo_checkout_for(&home, &item) else {
        return send(404, br#"{"error":"no_repo"}"#, "application/json");
    };
    let worktree = worktree_dir_for(&repo, item.issue);
    if !worktree.is_dir() {
        return send(404, br#"{"error":"no_worktree"}"#, "application/json");
    }
    let now_ms = (system_now_f64() * 1000.0) as u64;
    // A cold read: no previous scan, so the freshness stamp reports the
    // whole tree as the changed set - the tab's first paint, before any
    // watch window has run.
    let previous = spiral_core::worktree_watch::FileSnapshot::new();
    match read_worktree_diff(&worktree, &previous, now_ms) {
        Ok(mut payload) => {
            // The snapshot map is the watcher's state, not the contract's:
            // the route keeps it out of the response.
            if let Some(map) = payload.as_object_mut() {
                map.remove("snapshot");
            }
            send(
                200,
                &serde_json::to_vec(&payload).unwrap_or_default(),
                "application/json",
            )
        }
        Err(error) => send(
            502,
            &serde_json::json!({ "error": "git_read", "detail": error })
                .to_string()
                .into_bytes(),
            "application/json",
        ),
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

/// The work item a manual-run POST path names (`/api/runs/{item}/
/// force-start`, and the issue's `/api/v1/runs/{item}/force-start`
/// spelling), percent-decoded; `None` for any other POST path.
fn force_start_item(path: &str) -> Option<String> {
    let rest = path
        .strip_prefix("/api/v1/runs/")
        .or_else(|| path.strip_prefix("/api/runs/"))?;
    let encoded = rest.strip_suffix("/force-start")?;
    (!encoded.is_empty()).then(|| percent_decode(encoded))
}

/// The work item a rename POST path names (`/api/runs/{item}/rename`,
/// and the `/api/v1/runs/{item}/rename` spelling), percent-decoded;
/// `None` for any other POST path.
fn rename_item(path: &str) -> Option<String> {
    item_write_segment(path, "/rename")
}

/// The pending-replies record id a retry POST path names
/// (`/api/pending_replies/{id}/retry`), percent-decoded; `None` for any
/// other POST path.
fn pending_retry_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/pending_replies/")?;
    let encoded = rest.strip_suffix("/retry")?;
    (!encoded.is_empty()).then(|| percent_decode(encoded))
}

/// The operation id a GET path names (`/api/operations/{id}`),
/// percent-decoded; `None` for any other path.
fn operations_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/operations/")?;
    (!rest.is_empty() && !rest.contains('/')).then(|| percent_decode(rest))
}

/// The work item an archive POST path names (`/api/items/{item}/archive`
/// and `/api/runs/{item}/archive`, with their `/api/v1/` spellings),
/// percent-decoded; `None` for any other POST path.
fn archive_item(path: &str) -> Option<String> {
    item_write_segment(path, "/archive")
}

/// The work item an agent-archive POST path names
/// (`/api/items/{item}/agent_archive` and `/api/runs/{item}/
/// agent_archive`, with their `/api/v1/` spellings), percent-decoded;
/// `None` for any other POST path.
fn agent_archive_item(path: &str) -> Option<String> {
    item_write_segment(path, "/agent_archive")
}

/// The work item a restore POST path names (`/api/items/{item}/restore`
/// and `/api/runs/{item}/restore`, with their `/api/v1/` spellings),
/// percent-decoded; `None` for any other POST path.
fn restore_item(path: &str) -> Option<String> {
    item_write_segment(path, "/restore")
}

/// The work item a pause POST path names (`/api/runs/{item}/pause` and
/// `/api/items/{item}/pause`, with their `/api/v1/` spellings),
/// percent-decoded; `None` for any other POST path.
fn pause_item(path: &str) -> Option<String> {
    item_write_segment(path, "/pause")
}

/// The work item a resume POST path names (`/api/runs/{item}/resume`
/// and `/api/items/{item}/resume`, with their `/api/v1/` spellings),
/// percent-decoded; `None` for any other POST path.
fn resume_item(path: &str) -> Option<String> {
    item_write_segment(path, "/resume")
}

/// The work item a cancel POST path names (`/api/runs/{item}/cancel`
/// and `/api/items/{item}/cancel`, with their `/api/v1/` spellings),
/// percent-decoded; `None` for any other POST path.
fn cancel_item(path: &str) -> Option<String> {
    item_write_segment(path, "/cancel")
}

/// The work item a stop POST path names (`/api/runs/{item}/stop` and
/// its item and `/api/v1/` spellings).
fn stop_item(path: &str) -> Option<String> {
    item_write_segment(path, "/stop")
}

/// The work item a continue POST path names.
fn continue_item(path: &str) -> Option<String> {
    item_write_segment(path, "/continue")
}

/// The `{item}` segment of an item-scoped write route: the text between
/// one of the write prefixes (`/api/items/` and `/api/runs/`, each also
/// under `/api/v1/`) and the verb suffix, percent-decoded.
fn item_write_segment(path: &str, suffix: &str) -> Option<String> {
    for prefix in [
        "/api/v1/items/",
        "/api/items/",
        "/api/v1/runs/",
        "/api/runs/",
    ] {
        if let Some(rest) = path.strip_prefix(prefix) {
            if let Some(encoded) = rest.strip_suffix(suffix) {
                return (!encoded.is_empty()).then(|| percent_decode(encoded));
            }
        }
    }
    None
}

/// One non-blank query parameter, percent-decoded.
fn query_text(query: &str, name: &str) -> Option<String> {
    parse_query(query)
        .into_iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| percent_decode(&value))
        .filter(|value| !value.trim().is_empty())
}

/// GET /api/activity (issue #5183). With `item` alone: that item's activity
/// list, oldest first. With `q`: the matching rows, newest first, of that
/// item or of every item.
fn api_activity(options: &Options, query: &str) -> Vec<u8> {
    use spiral_core::activity_search::{entry, search};
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let needle = query_text(query, "q");
    let item = match query_text(query, "item").map(|text| (ItemRef::parse(&text), text)) {
        None => None,
        Some((Ok(item), _)) => Some(item),
        Some((Err(e), text)) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(&text, &e))
        }
    };
    if item.is_none() && needle.is_none() {
        return json(
            400,
            serde_json::json!({"error": "bad_query", "message": "q or item is required"}),
        );
    }
    let reader = TraceStoreReader::open(resolve_home(options));
    let traces = match &item {
        Some(item) => reader.read_items(std::slice::from_ref(item)),
        None => match reader.read_all_items() {
            Ok(traces) => traces,
            Err(e) => {
                return json(
                    500,
                    serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                )
            }
        },
    };
    let spans = traces.traces.values().flat_map(|trace| &trace.spans);
    let (entries, truncated) = match &needle {
        Some(needle) => search(spans, needle),
        None => (spans.filter_map(entry).collect(), false),
    };
    json(
        200,
        serde_json::json!({"schema": 1, "entries": entries, "truncated": truncated}),
    )
}

/// The closed pauses the archive lists, newest first (issue #4982).
const QUESTION_ARCHIVE: usize = 100;
/// The longest answer one request may record.
const ANSWER_CHARS: usize = 8000;

/// Refuses a request a web page elsewhere could have made: without a
/// token the dashboard credential needs no key, so the request itself
/// must show it is local. A browser names a foreign page in `Origin` or
/// `Sec-Fetch-Site`, and a rebound domain name in `Host`; other clients
/// send none of them, or ours.
fn refuse_foreign_origin(request: &Request) -> Option<Vec<u8>> {
    let loopback = |host: &str| {
        let name = match host.strip_prefix('[') {
            Some(rest) => rest.split(']').next().unwrap_or_default(),
            None => host.split(':').next().unwrap_or_default(),
        };
        name.eq_ignore_ascii_case("localhost")
            || name
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    };
    let refuse = |error: &str| Some(inbox_json(403, serde_json::json!({"error": error})));
    let hosts = request.header_all("host");
    if hosts.len() > 1 || hosts.iter().any(|host| !loopback(host)) {
        return refuse("bad_host");
    }
    let own = |origin: &str| {
        hosts.iter().any(|host| {
            origin
                .strip_prefix("http://")
                .or_else(|| origin.strip_prefix("https://"))
                == Some(*host)
        })
    };
    if !request
        .header_all("origin")
        .iter()
        .all(|origin| own(origin))
    {
        return refuse("bad_origin");
    }
    // A foreign page's image or script load sends no `Origin`, and some
    // reads here have effects; only opening a page is let through.
    let elsewhere = request
        .header_all("sec-fetch-site")
        .iter()
        .any(|site| !matches!(*site, "same-origin" | "none"));
    let opens_a_page = request.method == "GET" && !request.path.starts_with("/api/");
    if elsewhere && !opens_a_page {
        return refuse("cross_site");
    }
    None
}

/// The stricter rule of the question routes (issue #4982): the request
/// names its host, and a write is JSON, which a foreign page cannot send
/// without a preflight this server never grants.
fn refuse_foreign_page(request: &Request) -> Option<Vec<u8>> {
    if request.header("host").is_none() {
        return Some(inbox_json(403, serde_json::json!({"error": "bad_host"})));
    }
    if let Some(refusal) = refuse_foreign_origin(request) {
        return Some(refusal);
    }
    let json = request.header("content-type").is_some_and(|value| {
        let media = value.split(';').next().unwrap_or_default();
        media.trim().eq_ignore_ascii_case("application/json")
    });
    if request.method == "POST" && !json {
        return Some(inbox_json(
            415,
            serde_json::json!({"error": "json_required"}),
        ));
    }
    None
}

/// Whether the caller may read what `item`'s agent asked.
fn reads_question(credential: Option<&RequestCredential>, item: &str) -> bool {
    credential.is_some_and(|caller| {
        caller.allows("read", "runs") && caller.resource_allowed("runs", Some(item))
    })
}

/// GET /api/questions (issue #4982): the checkpoint questions this caller
/// may read, every open one and then the newest closed ones.
fn api_questions(
    options: &Options,
    credential: Option<&RequestCredential>,
    request: &Request,
) -> Vec<u8> {
    use spiral_core::checkpoint::CheckpointStatus;
    if let Some(refusal) = refuse_foreign_page(request) {
        return refusal;
    }
    let records = spiral_store::checkpoint_store::CheckpointStore::open(resolve_home(options))
        .map_err(|error| error.to_string())
        .and_then(|store| store.list().map_err(|error| error.to_string()));
    let mut records = match records {
        Ok(records) => records,
        Err(message) => {
            return inbox_json(
                500,
                serde_json::json!({"error": "questions", "message": message}),
            )
        }
    };
    records.retain(|record| reads_question(credential, &record.item));
    let closed = |status| status != CheckpointStatus::Open;
    records.sort_by(|a, b| {
        closed(a.status)
            .cmp(&closed(b.status))
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    let open = records.iter().filter(|r| !closed(r.status)).count();
    records.truncate(open + QUESTION_ARCHIVE);
    let rows: Vec<Value> = records
        .iter()
        .map(|record| {
            serde_json::json!({
                "token": record.token,
                "item": record.item,
                "run": record.run,
                "question": record.question_spelling(),
                "position": record.position_spelling(),
                "status": record.status,
                "answer": record.answer,
                "created_at": record.created_at,
                "deadline": record.deadline,
                "ended_at": record.ended_at,
            })
        })
        .collect();
    inbox_json(200, serde_json::json!({"questions": rows}))
}

/// POST /api/questions/answer `{"token", "answer"}` (issue #4982): records
/// the answer on an open pause. The token alone picks the item. A pause
/// the caller may not read answers like an unknown one.
fn api_question_answer(
    options: &Options,
    credential: Option<&RequestCredential>,
    request: &Request,
) -> Vec<u8> {
    if let Some(refusal) = refuse_foreign_page(request) {
        return refusal;
    }
    let body = serde_json::from_slice::<Value>(&request.body).unwrap_or_default();
    let field = |key: &str| body.get(key).and_then(Value::as_str).map(str::trim);
    let token = field("token").filter(|token| {
        token
            .strip_prefix("cp-")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
    });
    let answer = field("answer")
        .filter(|answer| !answer.is_empty() && answer.chars().count() <= ANSWER_CHARS);
    let (Some(token), Some(answer)) = (token, answer) else {
        return inbox_json(
            400,
            serde_json::json!({"error": "bad_body", "message": format!(
                "token and an answer of at most {ANSWER_CHARS} characters are required")}),
        );
    };
    let failed = |message: String| {
        inbox_json(
            500,
            serde_json::json!({"error": "questions", "message": message}),
        )
    };
    let store = match spiral_store::checkpoint_store::CheckpointStore::open(resolve_home(options)) {
        Ok(store) => store,
        Err(error) => return failed(error.to_string()),
    };
    let record = match store.load(token) {
        Ok(record) => record.filter(|record| reads_question(credential, &record.item)),
        Err(error) => return failed(error.to_string()),
    };
    if record.is_none() {
        return inbox_json(404, serde_json::json!({"error": "unknown_question"}));
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs_f64())
        .unwrap_or_default();
    match store.record_answer(token, answer, now) {
        Ok(true) => inbox_json(200, serde_json::json!({"ok": true, "token": token})),
        Ok(false) => inbox_json(
            409,
            serde_json::json!({"error": "not_open",
                "message": "the pause is closed, expired or already answered"}),
        ),
        Err(error) => failed(error.to_string()),
    }
}

/// The user-state namespace of the inbox's read marks (issue #5049).
const INBOX_NS: &str = "inbox";
/// The most marks one request may set.
const INBOX_MARKS: usize = 500;

fn inbox_json(code: u16, value: Value) -> Vec<u8> {
    send(
        code,
        value.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The one query behind the badge and the list: the feed as `user` sees
/// it.
fn read_inbox(options: &Options, user: &str) -> Result<spiral_core::inbox::Inbox, (u16, String)> {
    let home = resolve_home(options);
    let store = spiral_store::user_state::UserStateStore::open(&home)
        .map_err(|e| (500, format!("user state: {e}")))?;
    let read = store
        .read_namespace(user, INBOX_NS)
        .map_err(|e| (500, format!("user state: {e}")))?
        .into_iter()
        .map(|entry| entry.key)
        .collect();
    let batch = TraceStoreReader::open(&home)
        .read_all_items()
        .map_err(|e| (500, format!("trace store: {e}")))?;
    let (spans, _) = batch.into_spans();
    let repos = std::fs::read_to_string(home.join("local.toml"))
        .ok()
        .and_then(|text| spiral_core::runner::runner_home_config(&text))
        .map(|config| config.repos)
        .unwrap_or_default();
    let detached = |item: &ItemRef| {
        repos
            .get(&format!("{}/{}", item.owner, item.repo))
            .is_some_and(|path| !std::path::Path::new(path).exists())
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs_f64())
        .unwrap_or_default();
    Ok(spiral_core::inbox::inbox(&spans, now, &read, &detached))
}

/// GET /api/inbox (issue #5049): `{"entries": [...], "unread": N}`.
fn api_inbox(options: &Options, credential: Option<&RequestCredential>) -> Vec<u8> {
    let Some(credential) = credential else {
        return inbox_json(500, serde_json::json!({"error": "authorization_state"}));
    };
    match read_inbox(options, &credential.id) {
        Ok(inbox) => inbox_json(200, serde_json::to_value(inbox).unwrap_or_default()),
        Err((code, message)) => inbox_json(
            code,
            serde_json::json!({"error": "inbox", "message": message}),
        ),
    }
}

/// POST /api/inbox/read `{"ids": [...]}` (issue #5049): marks listed
/// entries read and answers the feed that follows. Ids the feed does not
/// list are ignored.
fn api_inbox_read(
    options: &Options,
    credential: Option<&RequestCredential>,
    request: &Request,
) -> Vec<u8> {
    let Some(credential) = credential else {
        return inbox_json(500, serde_json::json!({"error": "authorization_state"}));
    };
    let ids = serde_json::from_slice::<Value>(&request.body)
        .ok()
        .and_then(|body| body.get("ids").cloned())
        .and_then(|ids| serde_json::from_value::<Vec<String>>(ids).ok())
        .filter(|ids| ids.len() <= INBOX_MARKS);
    let Some(ids) = ids else {
        return inbox_json(
            400,
            serde_json::json!({"error": "bad_body",
                "message": format!("ids must be at most {INBOX_MARKS} strings")}),
        );
    };
    let mark = || -> Result<(), (u16, String)> {
        let listed = read_inbox(options, &credential.id)?;
        let home = resolve_home(options);
        let store = spiral_store::user_state::UserStateStore::open(&home)
            .map_err(|e| (500, format!("user state: {e}")))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or_default();
        for entry in listed.entries.iter().filter(|entry| !entry.read) {
            if ids.contains(&entry.id) {
                store
                    .upsert(&credential.id, INBOX_NS, &entry.id, true.into(), None, now)
                    .map_err(|e| (503, format!("user state: {e}")))?;
            }
        }
        Ok(())
    };
    match mark() {
        Ok(()) => api_inbox(options, Some(credential)),
        Err((code, message)) => inbox_json(
            code,
            serde_json::json!({"error": "inbox", "message": message}),
        ),
    }
}

/// Percent-decode a request-target fragment (the dashboard sends the item
/// ref encoded: `owner%2Frepo%23115`). Invalid escapes keep their text -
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

/// The subscription-runner flag gate of the run-control routes
/// (issue #162): retry and force-start re-queue a run, but they are
/// also the general path of every non-subscription item - a flag-off
/// refusal here must only ever answer the subscription items, never
/// regress the pre-#162 retry/force-start posture. The item's fleet is
/// read the way the fold reads it ([`crate::state`]): the newest
/// `attrs.runner` stamp on a `queued` or `run_started` span, resolved
/// against the factory declarations of [`Options::factory_root`] (the
/// cwd by default). A fleet that dispatches through the owner's
/// subscription (`subscription: true`) with the flag off refuses with
/// the one named `flag_off` denial every layer returns; every other
/// item - and an item whose trace names no fleet, or a factory that
/// cannot load (no declaration declares any subscription fleet) -
/// walks on unchanged.
fn subscription_flag_off_response(options: &Options, spans: &[Span]) -> Option<Vec<u8>> {
    // The fleet the item's work resolves onto, newest stamp wins -
    // the state fold's own read (state.rs: queued/run_started spans).
    let mut runner: Option<&str> = None;
    for span in spans {
        if span.kind == "queued" || span.kind == "run_started" {
            if let Some(name) = span.attrs.get("runner").and_then(|v| v.as_str()) {
                if !name.is_empty() {
                    runner = Some(name);
                }
            }
        }
    }
    let runner = runner?;
    // The declarations the runner's pass reads: a factory that cannot
    // load declares no fleet at all, so nothing can be a subscription
    // fleet - the gate stays silent and the route's own verdicts
    // answer.
    let root = if options.factory_root.is_empty() {
        std::path::Path::new(".")
    } else {
        std::path::Path::new(&options.factory_root)
    };
    let Ok((factory, _, _)) = spiral_store::factory_files::load_factory(root) else {
        return None;
    };
    let fleets = factory.fleet_map();
    let fleet = fleets.get(runner)?;
    if !fleet.subscription {
        return None;
    }
    let Err(denial) = spiral_core::subscription_runner::require_flag_env() else {
        return None;
    };
    Some(send(
        403,
        serde_json::json!({
            "error": denial.code(),
            "message": spiral_core::subscription_runner::FLAG_OFF_REASON,
        })
        .to_string()
        .as_bytes(),
        "application/json; charset=utf-8",
    ))
}

/// The retry endpoint of issue #115: `POST /api/runs/{item}/retry` re-queues
/// a failed run. The checks are the pure `spiral_core::retry::plan` - the
/// item must be failed, no run of it may be in flight, and the failed
/// run's root `run_started` span must still be on file. The effect is the
/// `retry_initiated` span appended to the store, linked to the same work
/// item (every span of the failed attempt stays readable in place); the
/// state fold reads it back as a re-queue, so the next reactor pass
/// schedules the item. The double-submit guard is process memory with a
/// TTL ([`RETRY_GUARD_WINDOW_S`]); every refused request releases its
/// slot, so a failure never leaves the button permanently stuck.
///
/// Body: empty, or one JSON object - an object's string `note` rides the
/// span's attrs, and so does an object's string `follow_up`
/// ([`spiral_core::retry::FOLLOW_UP_ATTR`], issue #174): the operator's
/// steering instruction the next attempt renders beside the original
/// work item - trimmed, capped at 1000 chars, anything else (a
/// non-string, a blank) is simply no follow-up, the `note`'s lenient
/// shape. The follow-up is accepted only where the retry is: the
/// endpoint's own plan refuses an in-flight or non-failed item with
/// 409, so steering can never attach to a run in the building state.
/// Responses are one JSON object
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
    let body = if request.body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(Value::Object(map)) => {
                // The versioned-body gate (issue #292): the envelope
                // check and the named/extension split, before effect.
                let classified = match contract_gate("/api/runs/retry", map) {
                    Ok(classified) => classified,
                    Err(refusal) => {
                        return json(
                            refusal.code,
                            serde_json::json!({"error": refusal.error, "message": refusal.message}),
                        )
                    }
                };
                Some((classified.fields, classified.extensions))
            }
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
    let note = body.as_ref().and_then(|(fields, _)| {
        fields
            .get("note")
            .and_then(Value::as_str)
            .filter(|note| !note.trim().is_empty())
            .map(|note| note.trim().chars().take(200).collect::<String>())
    });
    let follow_up = body.as_ref().and_then(|(fields, _)| {
        fields
            .get(spiral_core::retry::FOLLOW_UP_ATTR)
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(|text| text.trim().chars().take(1000).collect::<String>())
    });
    // The item ref in canonical spelling governs (the same text decodes
    // to one store item, whatever the request spelled).
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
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
                "message": "a retry of this work item was already accepted - wait for its re-queue to be picked up",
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
    let spans = spiral_exec::run_control::trail(&store, &item, &store.fleet_spans());
    // The subscription-runner flag gate (issue #162): only a
    // subscription item's retry is refused here - the item's own
    // trace names the fleet, and a fleet that dispatches through the
    // owner's subscription with the flag off answers with the named
    // `flag_off` denial. Every other item walks on to the retry's own
    // verdicts (the pre-#162 posture, unchanged). The guard slot is
    // released like every other refusal's: the verdict is stable, not
    // a transient failure.
    if let Some(response) = subscription_flag_off_response(options, &spans) {
        guard.release(&key);
        return response;
    }
    match spiral_core::retry::plan(&spans) {
        Ok(plan) => {
            // The restart signal: one new span, linked to the same work
            // item - the failed run's spans are never rewritten.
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
            if let Some(follow_up) = &follow_up {
                attrs.insert(
                    spiral_core::retry::FOLLOW_UP_ATTR.into(),
                    serde_json::json!(follow_up),
                );
            }
            // The body's opaque extensions ride the recorded retry
            // (issue #292): one `attrs` entry, verbatim.
            if let Some((_, extensions)) = &body {
                record_extensions(&mut attrs, extensions);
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
                // with reality - conflict.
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

// -------------------------------------------- manual-run API (#141)

/// The manual-run endpoint of issue #141: `POST /api/runs/{item}/
/// force-start` bypasses the pre-analysis gates and queues a manual run
/// of the work item - the operator's own way into the queue. The checks
/// are the pure `spiral_core::force_start::plan`: an enabled trigger
/// must cover the item (the manual path is the trigger's capability -
/// the same rules table `GET /api/triggers` serves, so the endpoint and
/// the button cannot drift apart), no run of it may be in flight, no
/// manual run may be already queued without its attempt linking, and
/// the item must be seen, queued or parked. The effect is one
/// `force_started` span appended to the store, linked to the same work
/// item - origin `manual`, the operator identity and the force-start
/// flag with the elevated priority on its attrs; the state fold reads
/// it back as a re-queue, and the runner's queue takes the job ahead of
/// the waiting automatic ones. The failed-run spans a retry re-queues
/// are never touched, and no gate verdict is rewritten - append-only.
///
/// Body: empty, or one JSON object - an object's string `note` and
/// `operator` ride the span's attrs (the operator defaults to
/// [`spiral_core::force_start::DEFAULT_OPERATOR`]), anything else is
/// refused. Responses are one JSON object with `ok` (accepted) or
/// `error` + `message` (refused): 200 accepted, 400 bad item/body,
/// 409 trigger not configured / in flight / already pending / not
/// invokable, 413 oversized body, 500 the store failed.
fn api_force_start(
    options: &Options,
    guard: &RetryGuard,
    row_locks: &RowLocks,
    item_text: &str,
    request: &Request,
) -> Vec<u8> {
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
                "message": "the request body is over the force-start endpoint's size cap"}),
        );
    }
    let body: Option<(
        serde_json::Map<String, Value>,
        serde_json::Map<String, Value>,
    )> = if request.body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(Value::Object(map)) => {
                // The versioned-body gate (issue #292): the envelope
                // check and the named/extension split, before
                // effect.
                let classified = match contract_gate("/api/runs/force-start", map) {
                    Ok(classified) => classified,
                    Err(refusal) => {
                        return json(
                            refusal.code,
                            serde_json::json!({"error": refusal.error, "message": refusal.message}),
                        )
                    }
                };
                Some((classified.fields, classified.extensions))
            }
            Ok(_) | Err(_) => {
                return json(
                    400,
                    serde_json::json!({"error": "bad_body",
                            "message": "the force-start body must be empty or one JSON object"}),
                )
            }
        }
    };
    let note = body
        .as_ref()
        .and_then(|(fields, _)| fields.get("note"))
        .and_then(Value::as_str)
        .filter(|note| !note.trim().is_empty())
        .map(|note| note.trim().chars().take(200).collect::<String>());
    let operator = body
        .as_ref()
        .and_then(|(fields, _)| fields.get("operator"))
        .and_then(Value::as_str)
        .unwrap_or(spiral_core::force_start::DEFAULT_OPERATOR);
    // The item ref in canonical spelling governs (the same text decodes
    // to one store item, whatever the request spelled).
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let key = item.to_string();
    // Double-submit guard (the TTL window), namespaced away from the
    // retry endpoint's keys - the two write actions of one item are
    // independent.
    let guard_key = format!("force-start:{key}");
    let now = system_now_f64();
    if let Some(wait_s) = guard.admit(&guard_key, now, FORCE_START_GUARD_WINDOW_S) {
        return json(
            409,
            serde_json::json!({"error": "run_already_pending",
                "message": "a manual run of this work item was already accepted - wait for it to be picked up",
                "retry_in_s": wait_s.round()}),
        );
    }
    let refused = |code: u16, value: Value| {
        guard.release(&guard_key);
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
    // The item's row lock (issue #2115): the manual start's
    // read-plan-append runs inside the same per-item lock an agent
    // archival takes for its guard window, so the two writes of one
    // item cannot interleave - exactly one of them appends first, and
    // the other's guards read what landed.
    let row = row_locks.lock(&key);
    let _row_guard = row.lock().unwrap();
    let trace = store.read_item(&item);
    // The subscription-runner flag gate (issue #162): only a
    // subscription item's force-start is refused here - the item's own
    // trace names the fleet, and a fleet that dispatches through the
    // owner's subscription with the flag off answers with the named
    // `flag_off` denial. Every other item walks on to the plan's own
    // verdicts (the pre-#162 posture, unchanged). The guard slot is
    // released like every other refusal's: the verdict is stable, not
    // a transient failure.
    if let Some(response) = subscription_flag_off_response(options, &trace.spans) {
        guard.release(&guard_key);
        return response;
    }
    // The trigger rules table - the same artifact `GET /api/triggers`
    // serves. A store hiccup reads as no enabled rules, which the plan
    // refuses honestly: a manual run never starts off an unreadable
    // configuration.
    let rules = trigger_state::list_rules(&home)
        .map(|read| read.rules)
        .unwrap_or_default();
    match spiral_core::force_start::plan(
        &trace.spans,
        spiral_core::force_start::trigger_configured(&rules, &item),
    ) {
        Ok(()) => {
            // The queue signal: one new span, linked to the same work
            // item - nothing on file is rewritten.
            let mut span =
                spiral_core::force_start::force_start_span(&item, now, operator, note.as_deref());
            // The body's opaque extensions ride the recorded manual run
            // (issue #292): one `attrs` entry, verbatim.
            if let Some((_, extensions)) = &body {
                record_extensions(&mut span.attrs, extensions);
            }
            match store.append(&span) {
                Ok(_) => json(
                    200,
                    serde_json::json!({"ok": true, "item": key,
                        "span": span.id, "state": "queued"}),
                ),
                Err(e) => refused(
                    500,
                    serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                ),
            }
        }
        Err(rejection) => refused(
            // Every refusal is a conflict: the item, the trigger table
            // or the queue is already in the state the request would
            // fight with.
            409,
            serde_json::json!({"error": rejection.code(), "message": rejection.message()}),
        ),
    }
}

// --------------------------------------------------- rename API (#1595)

/// The rename endpoint of issue #1595: `POST /api/runs/{item}/rename`
/// sets the item's display title. The write is one append-only
/// `title_renamed` span on the item's trace - the store never rewrites
/// what came before, and every earlier span of the item's history stays
/// readable in place. The body is a required JSON object:
///
///   - `title` - the new display title: required, trimmed, non-blank,
///     at most 200 characters (else `bad_title`);
///   - `actor` - who performs the rename, `"owner"` or `"bot"`:
///     required (else `bad_actor`), never defaulted;
///   - `expected_revision` - the revision the editor's copy of the item
///     carries (else `bad_revision`); the endpoint checks it against the
///     fold's current revision and refuses a stale editor with 409
///     `revision_conflict` (carrying `current_revision`) instead of
///     clobbering a newer title - the optimistic lock;
///   - `operator` - the operator identity, optional (defaults to the
///     manual-run default);
///   - `note` - the optional reason, optional, capped at 200 characters.
///
/// The concurrency control is the item's row lock (the same per-item
/// lock the agent archival takes): the read-fold-check-append runs
/// inside one lock hold, so two renames of one item serialize and the
/// revision check cannot be raced. No TTL guard: a rename is not a run
/// submission, and the revision lock is the idempotency handle.
fn api_rename(
    options: &Options,
    row_locks: &RowLocks,
    item_text: &str,
    request: &Request,
) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    // Body shape: a JSON object, always required (unlike force-start,
    // which accepts an empty body); an oversized one is refused unread,
    // an unparsable one refused before any effect.
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the rename endpoint's size cap"}),
        );
    }
    let body: (
        serde_json::Map<String, Value>,
        serde_json::Map<String, Value>,
    ) = if request.body.is_empty() {
        return json(
            400,
            serde_json::json!({"error": "bad_body",
                    "message": "the rename body must be one JSON object"}),
        );
    } else {
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(Value::Object(map)) => {
                // The versioned-body gate (issue #292): the envelope
                // check and the named/extension split, before effect.
                let classified = match contract_gate("/api/runs/rename", map) {
                    Ok(classified) => classified,
                    Err(refusal) => {
                        return json(
                            refusal.code,
                            serde_json::json!({"error": refusal.error, "message": refusal.message}),
                        )
                    }
                };
                (classified.fields, classified.extensions)
            }
            Ok(_) | Err(_) => {
                return json(
                    400,
                    serde_json::json!({"error": "bad_body",
                            "message": "the rename body must be one JSON object"}),
                )
            }
        }
    };
    let (fields, _extensions) = body;
    // The actor (issue #1595): required, exactly the two spellings,
    // never defaulted - a rename body that does not name its actor is
    // refused, not guessed.
    let actor = match fields
        .get(spiral_core::rename::ACTOR_ATTR)
        .and_then(Value::as_str)
        .and_then(spiral_core::rename::Actor::parse)
    {
        Some(actor) => actor,
        None => {
            return json(
                400,
                serde_json::json!({"error": "bad_actor",
                        "message": "the rename body must name its actor: \"owner\" or \"bot\""}),
            )
        }
    };
    // The title (issue #1595): required, trimmed, non-blank, capped.
    let title = match fields
        .get(spiral_core::rename::TITLE_ATTR)
        .and_then(Value::as_str)
        .and_then(spiral_core::rename::clean_title)
    {
        Some(title) => title,
        None => {
            return json(
                400,
                serde_json::json!({"error": "bad_title",
                        "message": "the rename body must carry a non-blank title of at most 200 characters"}),
            )
        }
    };
    // The expected revision (issue #1595): required - the optimistic
    // lock's handle. The editor's copy of the item carries the revision
    // the fold last produced; a body without one is refused, never
    // treated as "always wins".
    let expected_revision = match fields.get("expected_revision") {
        Some(Value::Number(number)) => number.as_u64(),
        _ => None,
    };
    let Some(expected_revision) = expected_revision else {
        return json(
            400,
            serde_json::json!({"error": "bad_revision",
                    "message": "the rename body must carry the expected_revision the editor's copy holds"}),
        );
    };
    // The optional reason note (issue #1595): trimmed, capped, kept
    // only when non-empty.
    let note = fields
        .get(spiral_core::rename::NOTE_ATTR)
        .and_then(Value::as_str)
        .and_then(spiral_core::rename::clean_note);
    // The operator identity (issue #1595): optional, defaults to the
    // manual-run default spelling.
    let operator = fields
        .get(spiral_core::rename::OPERATOR_ATTR)
        .and_then(Value::as_str)
        .unwrap_or(spiral_core::force_start::DEFAULT_OPERATOR);
    // The item ref in canonical spelling governs (the same text decodes
    // to one store item, whatever the request spelled).
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let key = item.to_string();
    let home = if options.home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(&options.home)
    };
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
            )
        }
    };
    // The item's row lock (issue #1595): the rename's read-fold-check-
    // append runs inside the same per-item lock an agent archival takes
    // for its guard window, so two renames of one item serialize and the
    // revision check cannot be raced - exactly one of them appends
    // first, and the other reads the newer revision.
    let row = row_locks.lock(&key);
    let _row_guard = row.lock().unwrap();
    let trace = store.read_item(&item);
    let view = spiral_core::state::fold(&trace.spans);
    // The optimistic lock (issue #1595): the editor's copy must carry
    // the revision the fold currently holds. A stale editor (someone
    // renamed the item since it was opened) is refused with a conflict
    // carrying the current revision - the editor can re-read and retry,
    // the newer title is never clobbered.
    if view.revision != expected_revision as usize {
        return json(
            409,
            serde_json::json!({"error": "revision_conflict",
                    "message": "the item was renamed since this editor opened - re-read the item and retry",
                    "current_revision": view.revision}),
        );
    }
    // The previous title (issue #1595): the fold's title when one was
    // ever set (the newest rename's title, or the run-derived title the
    // UI showed before any rename), `None` when the item was never
    // renamed - the span then carries no `previous_title` attr.
    let previous = view.title.as_deref();
    let now = system_now_f64();
    let span = spiral_core::rename::rename_span(
        &item,
        &title,
        previous,
        actor,
        operator,
        note.as_deref(),
        now,
    );
    match store.append(&span) {
        Ok(_) => json(
            200,
            serde_json::json!({"ok": true, "item": key, "title": title,
                "revision": view.revision + 1, "span": span.id}),
        ),
        Err(e) => json(
            500,
            serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
        ),
    }
}

// ------------------------------------------------- archive API (#189)

/// The double-submit guard window of the archive/restore endpoints
/// (issue #189): an accepted archive (or restore) keeps its pending slot
/// this long and a second POST inside the window is refused with a
/// conflict instead of appending a duplicate span. The guard slots are
/// keyed `archive:{item}` / `restore:{item}` on the same [`RetryGuard`]
/// the retry and the manual run use, so the four write actions never
/// collide.
pub const ARCHIVE_GUARD_WINDOW_S: f64 = 300.0;

/// The archive endpoint of issue #189: `POST /api/items/{item}/archive`
/// puts a work item away - out of the active boards, timeline readable,
/// restorable. The checks are the pure [`spiral_core::archive::
/// plan_archive`]; the effect is one `archived` span appended to the
/// store, linked to the same work item (the append-only store never
/// rewrites what came before). The body is a required JSON object
/// carrying the explicit confirmation - a literal `"confirm": true`;
/// anything else is refused with 400 and **no span is ever appended**.
/// An optional string `operator` rides the span's attrs. Responses are
/// one JSON object with `ok` (accepted) or `error` + `message`
/// (refused): 200 accepted, 400 bad body / missing confirmation / bad
/// item, 409 already archived / double submit, 413 oversized body, 500
/// the store failed. The response's `state` is `archived` - the fold's
/// own deterministic answer.
fn api_archive(
    options: &Options,
    guard: &RetryGuard,
    item_text: &str,
    request: &Request,
) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    // Body shape: exactly one JSON object, within the cap - the
    // confirmation gate reads it before anything else happens.
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the archive endpoint's size cap"}),
        );
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) | Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the archive body must be one JSON object carrying the confirmation"}),
            )
        }
    };
    // The confirmation gate (issue #189): a literal `"confirm": true` or
    // the request stops here - no span, not even a refusal one. Archiving
    // is a destructive-looking action on the board, so it is never taken
    // on an absent or falsy field.
    if body.get(spiral_core::archive::CONFIRM_ATTR) != Some(&Value::Bool(true)) {
        return json(
            400,
            serde_json::json!({"error": "missing_confirmation",
                "message": "the archive needs an explicit confirmation: send {\"confirm\": true}"}),
        );
    }
    let operator = body
        .get("operator")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .map(|name| name.trim().chars().take(200).collect::<String>());
    // The item ref in canonical spelling governs.
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let key = item.to_string();
    // Double-submit guard (the TTL window), keyed to the archive action.
    let now = system_now_f64();
    if let Some(wait_s) = guard.admit(&format!("archive:{key}"), now, ARCHIVE_GUARD_WINDOW_S) {
        return json(
            409,
            serde_json::json!({"error": "pending_archive",
                "message": "an archive of this work item was already accepted",
                "retry_in_s": wait_s.round()}),
        );
    }
    let refused = |code: u16, value: Value| {
        guard.release(&format!("archive:{key}"));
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
    // The archive's ts strictly sorts after every existing span of the
    // item (issue #189): `iso` truncates to whole seconds, and same-key
    // spans read in id order - the archive must win every order.
    let now = spiral_core::archive::ts_after(&trace.spans, now);
    match spiral_core::archive::plan_archive(&trace.spans) {
        Ok(()) => {
            // The archive signal: one new span, linked to the same work
            // item - the item's history is never rewritten.
            let span = spiral_core::archive::archive_span(&item, now, operator.as_deref());
            match store.append(&span) {
                Ok(_) => json(
                    200,
                    serde_json::json!({"ok": true, "item": key, "span": span.id,
                        "state": "archived"}),
                ),
                Err(e) => refused(
                    500,
                    serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                ),
            }
        }
        Err(rejection) => refused(
            409,
            serde_json::json!({"error": rejection.code(), "message": rejection.message()}),
        ),
    }
}

/// The restore endpoint of issue #189: `POST /api/items/{item}/restore`
/// brings an archived work item back - to the state it held at the
/// archive moment, or to `Queued` when the item never started. The
/// checks are the pure [`spiral_core::archive::plan_restore`]: only an
/// archived item moves, and a restore of a live item is an explicit 409
/// (`not_archived`) - never a silent success. The body is optional (one
/// JSON object at most; a string `operator` rides the span's attrs).
/// The effect is one `restored` span appended to the store, linked to
/// the same work item. Responses: 200 accepted, 400 bad body / bad
/// item, 409 not archived / double submit, 413 oversized body, 500 the
/// store failed. The response's `state` is the fold's own answer - the
/// archive moment's state, re-read back.
fn api_restore(
    options: &Options,
    guard: &RetryGuard,
    item_text: &str,
    request: &Request,
) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    // Body shape: one JSON object at most (the restore carries no
    // destructive promise, so no confirmation is asked; the operator
    // identity rides when given).
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the restore endpoint's size cap"}),
        );
    }
    let body = if request.body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(Value::Object(map)) => Some(map),
            Ok(_) | Err(_) => {
                return json(
                    400,
                    serde_json::json!({"error": "bad_body",
                        "message": "the restore body must be empty or one JSON object"}),
                )
            }
        }
    };
    let operator = body.as_ref().and_then(|map| {
        map.get("operator")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .map(|name| name.trim().chars().take(200).collect::<String>())
    });
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let key = item.to_string();
    let now = system_now_f64();
    if let Some(wait_s) = guard.admit(&format!("restore:{key}"), now, ARCHIVE_GUARD_WINDOW_S) {
        return json(
            409,
            serde_json::json!({"error": "pending_restore",
                "message": "a restore of this work item was already accepted",
                "retry_in_s": wait_s.round()}),
        );
    }
    let refused = |code: u16, value: Value| {
        guard.release(&format!("restore:{key}"));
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
    // The restore's ts strictly sorts after every existing span (the
    // archive it undoes among them, issue #189): same-key spans read
    // in hash-id order, and a restore read before its archive never
    // un-archives. The bump is the smallest whole second after the
    // newest span; the response folds the very same ts, so the answer
    // the API gives is the fold the disk holds.
    let now = spiral_core::archive::ts_after(&trace.spans, now);
    match spiral_core::archive::plan_restore(&trace.spans) {
        Ok(()) => {
            // The restore signal: one new span, linked to the same work
            // item. The response's state is the fold's own answer - the
            // pre-archive state, or `queued` for a never-started one -
            // computed purely off the same spans the store holds.
            let span = spiral_core::archive::restore_span(&item, now, operator.as_deref());
            match store.append(&span) {
                Ok(_) => {
                    let view = spiral_core::archive::restore_view(
                        &trace.spans,
                        &item,
                        now,
                        operator.as_deref(),
                    );
                    json(
                        200,
                        serde_json::json!({"ok": true, "item": key, "span": span.id,
                            "state": view.state.map(|state| state.event_name())}),
                    )
                }
                Err(e) => refused(
                    500,
                    serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                ),
            }
        }
        Err(rejection) => refused(
            409,
            serde_json::json!({"error": rejection.code(), "message": rejection.message()}),
        ),
    }
}

// ------------------------------------------------- agent-archive API (#2115)

/// The double-submit guard window of the agent-archive endpoint (issue
/// #2115): an accepted archival keeps its pending slot this long -
/// keyed `agent-archive:{item}` on the same [`RetryGuard`] the retry,
/// the manual run and the archive/restore slot on, so the write
/// actions never collide.
pub const AGENT_ARCHIVE_GUARD_WINDOW_S: f64 = 300.0;

/// The agent-archive endpoint of issue #2115:
/// `POST /api/items/{item}/agent_archive` (and the
/// `/api/runs/{item}/agent_archive` spelling) puts a work item away on
/// the run that created it asking. The guards are the pure
/// [`spiral_core::agent_archive::plan`]: the factory's
/// `[modes] agent_archive` ladder first (off refuses, shadow evaluates
/// the guards and appends nothing), then the literal
/// `"confirm": true` gate, the requesting run, the `archived`-only
/// result restriction, the ownership guard (the run that created the
/// task, the provenance stamp's own answer) and the idle-work guards
/// (an active run, an open pull request, an in-flight stage), all
/// evaluated inside the item's row lock so a manual start starting the
/// same instant cannot interleave. An accepted `on` archival appends
/// one `archived` span - the operator board's own record (issue #189)
/// marked `agent_archive = "run"` with the caller riding
/// `caller_run`; a shadow decision appends nothing and answers the
/// decision; a refusal answers its class (400 wrong request, 403
/// capability or ownership, 409 the item's own state or a double
/// submit) with no span. Responses: 200 accepted (or shadow), 400 bad
/// body / missing confirmation / missing run / bad result, 403
/// capability off / ownership, 409 idle-work refusal / already
/// archived / double submit, 413 oversized body, 500 the store
/// failed.
fn api_agent_archive(
    options: &Options,
    guard: &RetryGuard,
    row_locks: &RowLocks,
    item_text: &str,
    request: &Request,
) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    // Body shape: one JSON object at most, within the cap.
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the agent-archive endpoint's size cap"}),
        );
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) | Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the agent-archive body must be one JSON object carrying the confirmation and the run"}),
            )
        }
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let key = item.to_string();
    // Double-submit guard (the TTL window), keyed to the agent archival.
    let now = system_now_f64();
    if let Some(wait_s) = guard.admit(
        &format!("agent-archive:{key}"),
        now,
        AGENT_ARCHIVE_GUARD_WINDOW_S,
    ) {
        return json(
            409,
            serde_json::json!({"error": "pending_agent_archive",
                "message": "an agent archival of this work item was already accepted",
                "retry_in_s": wait_s.round()}),
        );
    }
    let refused = |code: u16, value: Value| {
        guard.release(&format!("agent-archive:{key}"));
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
    // The capability ladder reads the loaded definitions the factory
    // root declares (the same root the manual run's own gate reads);
    // a factory that cannot load declares no modes, so the capability
    // stays off - the archive is refused with the capability's own
    // refusal, never with a store error.
    let root = if options.factory_root.is_empty() {
        std::path::Path::new(".")
    } else {
        std::path::Path::new(&options.factory_root)
    };
    let (factory_version, mode) = match spiral_store::factory_files::load_factory(root) {
        Ok((factory, _, factory_version)) => {
            let mode = factory.modes.agent_archive;
            (factory_version, mode)
        }
        Err(_) => ("unknown".to_string(), spiral_core::factory::Mode::Off),
    };
    // The item's own row lock: from here to the append, no manual
    // start's read-plan-append of the same item can interleave. The
    // guards are evaluated inside the lock; the guard slot stays
    // pending the whole time, so a second archival of the same item
    // waits on the window instead of racing the first.
    let row = row_locks.lock(&key);
    let _row_guard = row.lock().unwrap();
    // The trace is re-read inside the lock: the row lock exists so
    // this read observes exactly what the append will ride on - and
    // no manual start's append between the read and the plan.
    let trace = store.read_item(&item);
    // The body's words: the literal confirmation, the requesting run,
    // the (restricted) result, and the reason the audit trail carries.
    let confirm = body.get(spiral_core::archive::CONFIRM_ATTR) == Some(&Value::Bool(true));
    let caller_run = body.get("run").and_then(Value::as_u64).or_else(|| {
        body.get(spiral_core::agent_archive::CALLER_RUN_ATTR)
            .and_then(Value::as_u64)
    });
    let requested_result = body
        .get(spiral_core::agent_archive::RESULT_ATTR)
        .and_then(Value::as_str);
    let reason = body.get("reason").and_then(Value::as_str);
    match spiral_core::agent_archive::plan(
        &trace.spans,
        caller_run,
        requested_result,
        confirm,
        mode,
    ) {
        Ok(decision) if decision.shadow => {
            // Shadow: the guards were honest, the trace is untouched.
            // The current fold re-reads for the response; the slot is
            // released - a shadow decision is stable, not transient.
            let view = spiral_core::state::fold(&trace.spans);
            guard.release(&format!("agent-archive:{key}"));
            json(
                200,
                serde_json::json!({"ok": true, "shadow": true, "item": key,
                    "decision": decision.state.event_name(),
                    "state": view.state.map(|state| state.event_name())}),
            )
        }
        Ok(decision) => {
            // The archival's ts strictly sorts after every existing
            // span of the item (issue #189's own rule): the response
            // folds the very same ts, so the answer the API gives is
            // the fold the disk holds.
            let now = spiral_core::archive::ts_after(&trace.spans, system_now_f64());
            let span = spiral_core::agent_archive::agent_archive_span_for(
                &item,
                now,
                caller_run.unwrap_or_default(),
                reason,
                &factory_version,
            );
            match store.append(&span) {
                Ok(_) => {
                    let _ = decision;
                    json(
                        200,
                        serde_json::json!({"ok": true, "item": key, "span": span.id,
                            "state": "archived"}),
                    )
                }
                Err(e) => refused(
                    500,
                    serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                ),
            }
        }
        Err(refusal) => refused(
            refusal.http(),
            serde_json::json!({"error": refusal.code(), "message": refusal.message()}),
        ),
    }
}

// ------------------------------------------------- run lifecycle (#339)

/// The double-submit guard window of the lifecycle endpoints (issue
/// #339): an accepted pause, resume or cancel keeps its pending slot
/// this long and a second POST of the same command inside the window is
/// refused with a conflict instead of appending a duplicate span. The
/// guard slots are keyed `pause:{item}` / `resume:{item}` /
/// `cancel:{item}` on the same [`RetryGuard`] the retry, the manual run
/// and the archive/restore use, so the seven write actions never
/// collide.
pub const LIFECYCLE_GUARD_WINDOW_S: f64 = 300.0;

/// Every run's `run_finished` off the fleet files, read once per change:
/// a day's file is append-only, so an unchanged length is unchanged.
#[derive(Default)]
struct FleetFinishes {
    days: BTreeMap<PathBuf, (u64, Vec<Span>)>,
    #[cfg(test)]
    reads: usize,
}

impl FleetFinishes {
    fn by_run(&mut self, home: &Path, reader: &TraceStoreReader) -> HashMap<u64, Vec<Span>> {
        let mut by_run: HashMap<u64, Vec<Span>> = HashMap::new();
        for date in reader.fleet_dates() {
            let path = home
                .join("traces")
                .join("_fleet")
                .join(format!("{date}.jsonl"));
            let length = std::fs::metadata(&path).map_or(0, |meta| meta.len());
            let day = self.days.entry(path).or_default();
            if day.0 != length {
                let mut spans = reader.read_fleet(&date).spans;
                spans.retain(|span| span.kind == "run_finished");
                *day = (length, spans);
                #[cfg(test)]
                {
                    self.reads += 1;
                }
            }
            for span in &day.1 {
                if let Some(run) = span.run {
                    by_run.entry(run).or_default().push(span.clone());
                }
            }
        }
        by_run
    }
}

/// One row's control state, kept while its trail and finish are unchanged.
struct ControlEntry {
    signature: (usize, String, usize),
    value: Value,
    retry: Value,
}

#[derive(Default)]
struct ControlCache {
    fleet: FleetFinishes,
    rows: BTreeMap<(PathBuf, ItemRef), ControlEntry>,
}

static CONTROL_CACHE: LazyLock<Mutex<ControlCache>> = LazyLock::new(Mutex::default);

/// The stop, resume, continue and retry buttons' state (issue #4678), on
/// every row with a run. Outside the row cache: a run's finish is recorded
/// on the fleet file, which the cache's signature does not cover.
fn add_run_controls(
    rows: &mut [(Option<TsKey>, String, Value)],
    spans_by_item: &BTreeMap<ItemRef, Vec<Span>>,
    home: &Path,
    reader: &TraceStoreReader,
) {
    let latest_run = |spans: &[Span]| {
        spans
            .iter()
            .rev()
            .find(|span| span.kind == "run_started")
            .and_then(|span| span.run)
    };
    if !spans_by_item
        .values()
        .any(|spans| latest_run(spans).is_some())
    {
        return;
    }
    let mut cache = CONTROL_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let finishes = cache.fleet.by_run(home, reader);
    if cache.rows.len() > WORKITEMS_CACHE_CAP {
        cache.rows.clear();
    }
    for (_, label, row) in rows {
        let Ok(item) = ItemRef::parse(label) else {
            continue;
        };
        let Some(spans) = spans_by_item.get(&item) else {
            continue;
        };
        if latest_run(spans).is_none() {
            continue;
        }
        let runs: std::collections::BTreeSet<u64> = spans
            .iter()
            .filter(|span| span.kind == "run_started")
            .filter_map(|span| span.run)
            .collect();
        let finished: Vec<Span> = runs
            .iter()
            .filter_map(|run| finishes.get(run))
            .flatten()
            .cloned()
            .collect();
        let signature = (
            spans.len(),
            spans.last().map(|span| span.id.clone()).unwrap_or_default(),
            finished.len(),
        );
        let entry = cache
            .rows
            .entry((home.to_path_buf(), item.clone()))
            .or_insert_with(|| ControlEntry {
                signature: (0, String::new(), 0),
                value: Value::Null,
                retry: Value::Null,
            });
        if entry.signature != signature {
            let spans = spiral_exec::run_control::with_finish(spans.clone(), &item, &finished);
            entry.value = serde_json::to_value(spiral_core::run_control::control_status(&spans))
                .unwrap_or(Value::Null);
            entry.retry =
                serde_json::to_value(spiral_core::retry::status(&spans)).unwrap_or(Value::Null);
            entry.signature = signature;
        }
        if let Some(object) = row.as_object_mut() {
            object.insert("control".into(), entry.value.clone());
            object.insert("retry".into(), entry.retry.clone());
        }
    }
}

/// The store this server reads and writes.
fn control_store(options: &Options) -> std::io::Result<TraceStore> {
    let home = if options.home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(&options.home)
    };
    TraceStore::open(&home)
}

/// Is this `/resume` about an interrupted run (issue #4678) rather than
/// a paused item (issue #339)?
fn resumes_interrupted_run(options: &Options, item_text: &str, request: &Request) -> bool {
    let (Ok(item), Ok(store)) = (ItemRef::parse(item_text), control_store(options)) else {
        return false;
    };
    let spans = spiral_exec::run_control::trail(&store, &item, &store.fleet_spans());
    let held = matches!(
        state::fold(&spans).state,
        Some(state::ItemState::Stopped | state::ItemState::Resuming | state::ItemState::Continued)
    );
    // A pause on a run since stopped is cleared by the release itself.
    if !held
        && spiral_core::run_control::latest_command(&spans)
            == Some(spiral_core::run_control::RunCommand::Pause)
    {
        return false;
    }
    let replayed = serde_json::from_slice::<Value>(&request.body)
        .ok()
        .and_then(|body| {
            let key = body.get("idempotency_key")?.as_str()?.trim().to_string();
            spiral_core::run_control::replay(&spans, &key).map(|_| ())
        })
        .is_some();
    replayed
        || matches!(
            state::fold(&spans).state,
            Some(state::ItemState::Stopped)
                | Some(state::ItemState::Resuming)
                | Some(state::ItemState::Continued)
                | Some(state::ItemState::Interrupted)
        )
}

/// Stop, resume and continue (issue #4678): `POST /api/runs/{item}/
/// {stop,resume,continue}`. An accepted request appends one span and
/// nothing more: the builder runner acts on it and acknowledges it, so
/// the answer never claims a run has stopped or restarted. A repeated
/// `idempotency_key` answers what the first request did.
fn api_interrupted_control(
    options: &Options,
    row_locks: &RowLocks,
    item_text: &str,
    action: ControlAction,
    request: &Request,
) -> Vec<u8> {
    use spiral_core::run_control as control;
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let verb = action.as_str();
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": format!("the request body is over the {verb} endpoint's size cap")}),
        );
    }
    let fields = if request.body.is_empty() {
        Default::default()
    } else {
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(Value::Object(map)) => match contract_gate(&format!("/api/runs/{verb}"), map) {
                Ok(classified) => classified.fields,
                Err(refusal) => {
                    return json(
                        refusal.code,
                        serde_json::json!({"error": refusal.error, "message": refusal.message}),
                    )
                }
            },
            _ => {
                return json(
                    400,
                    serde_json::json!({"error": "bad_body",
                        "message": format!("the {verb} body must be empty or one JSON object")}),
                )
            }
        }
    };
    let field = |key: &str, cap: usize| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .map(|text| text.trim().chars().take(cap).collect::<String>())
            .unwrap_or_default()
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let store = match control_store(options) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
            )
        }
    };
    let key = item.to_string();
    // One read, decide and append at a time per item: two requests
    // never both pass the same check.
    let row = row_locks.lock(&key);
    let _held = row.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut spans = spiral_exec::run_control::trail(&store, &item, &store.fleet_spans());
    let answer = |spans: &[spiral_core::span::Span], span: &str, attempt: u64, run, replayed| {
        json(
            200,
            serde_json::json!({"ok": true, "item": key, "action": verb, "span": span,
                "attempt": attempt, "run": run, "replayed": replayed,
                "state": state::fold(spans).state.map(|state| state.as_name()),
                "control": control::control_status(spans)}),
        )
    };
    let idempotency = field("idempotency_key", 200);
    if !idempotency.is_empty() {
        if let Some(first) = control::replay(&spans, &idempotency) {
            if first.kind != action.kind() {
                return json(
                    409,
                    serde_json::json!({"error": "idempotency_key_reused",
                        "message": "this idempotency_key was used for another action"}),
                );
            }
            let attempt = control::attempt_of(first).unwrap_or(0);
            return answer(&spans, &first.id, attempt, first.run, true);
        }
    }
    let target = match control::check(&spans, action) {
        Ok(target) => target,
        Err((error, message)) => {
            return json(
                409,
                serde_json::json!({"error": error, "message": message,
                    "state": state::fold(&spans).state.map(|state| state.as_name())}),
            )
        }
    };
    let ts = spiral_core::archive::ts_after(&spans, system_now_f64());
    let span = control::record(
        &item,
        ts,
        action.kind(),
        target.run,
        target.attempt,
        &[
            (control::IDEMPOTENCY_ATTR, &idempotency),
            (control::ACTOR_ATTR, &field("actor", 200)),
            (control::REASON_ATTR, &field("reason", 500)),
            (control::FOLLOW_UP_ATTR, &field("follow_up", 2_000)),
        ],
    );
    if let Err(e) = store.append(&span) {
        return json(
            500,
            serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
        );
    }
    let id = span.id.clone();
    spans.push(span);
    // Releasing a paused and then stopped run takes one request.
    if action != ControlAction::Stop
        && control::latest_command(&spans) == Some(control::RunCommand::Pause)
    {
        let resumed = control::control_span(
            &item,
            spiral_core::archive::ts_after(&spans, system_now_f64()),
            control::RunCommand::Resume,
            Some(target.run),
            None,
            None,
            None,
        );
        if store.append(&resumed).is_err() {
            failure_log::log_failure(&FailureMetadata::new("serve.trace_append", -1, 0, 0));
        } else {
            spans.push(resumed);
        }
    }
    answer(&spans, &id, target.attempt, Some(target.run), false)
}

/// The run-lifecycle endpoint of issue #339: `POST /api/runs/{item}/
/// pause|resume|cancel` (and the `/api/items/{item}/…` spellings) steer
/// one work item's run. The checks are the pure [`spiral_core::
/// run_control::plan`]; the effect is one lifecycle span appended to
/// the store, linked to the same work item (the append-only store never
/// rewrites what came before). The body is a JSON object at most -
/// `actor` (who issued it), `reason` (why) and `lease_id` (the
/// ownership lease the command was admitted under) ride the span's
/// attrs; `command` must name the route's own command when present.
/// Responses: 200 accepted, 400 bad body / bad item, 409 not in a
/// steerable state / double submit, 413 oversized body, 500 the store
/// failed. The response's `state` is the fold's own answer - the
/// command's effect re-read back.
fn api_run_control(
    options: &Options,
    guard: &RetryGuard,
    item_text: &str,
    command: spiral_core::run_control::RunCommand,
    request: &Request,
) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let route = format!(
        "/api/runs/{}",
        spiral_core::run_control::command_name(command)
    );
    // Body shape: a JSON object at most; an oversized one is refused
    // unread, an unparsable one refused before any effect.
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
            "message": format!(
                "the request body is over the {} endpoint's size cap",
                spiral_core::run_control::command_name(command)
            )}),
        );
    }
    let body = if request.body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<Value>(&request.body) {
            Ok(Value::Object(map)) => {
                // The versioned-body gate (issue #292): the envelope
                // check and the named/extension split, before effect.
                let classified = match contract_gate(&route, map) {
                    Ok(classified) => classified,
                    Err(refusal) => {
                        return json(
                            refusal.code,
                            serde_json::json!({"error": refusal.error, "message": refusal.message}),
                        )
                    }
                };
                Some((classified.fields, classified.extensions))
            }
            Ok(_) => None,
            Err(_) => {
                return json(
                    400,
                    serde_json::json!({"error": "bad_body",
                    "message": format!(
                        "the {} body must be empty or one JSON object",
                        spiral_core::run_control::command_name(command)
                    )}),
                )
            }
        }
    };
    let actor = body
        .as_ref()
        .and_then(|(fields, _)| fields.get("actor"))
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .map(|name| name.trim().chars().take(200).collect::<String>());
    let reason = body
        .as_ref()
        .and_then(|(fields, _)| fields.get("reason"))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(|text| text.trim().chars().take(500).collect::<String>());
    let lease_id = body
        .as_ref()
        .and_then(|(fields, _)| fields.get("lease_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(|id| id.trim().chars().take(200).collect::<String>());
    // The body's `command`, when it names one, must match the route -
    // a pause body on the resume route is a contradiction, refused
    // before any effect.
    if let Some((fields, _)) = &body {
        if let Some(named) = fields.get("command").and_then(Value::as_str) {
            if spiral_core::run_control::parse_command(named) != Some(command) {
                return json(
                    400,
                    serde_json::json!({"error": "command_mismatch",
                    "message": format!(
                        "the body names the command {named}, the route is {}",
                        spiral_core::run_control::command_name(command)
                    )}),
                );
            }
        }
    }
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let key = item.to_string();
    // Double-submit guard (the TTL window), keyed to the command.
    let guard_key = format!("{}:{key}", spiral_core::run_control::command_name(command));
    let now = system_now_f64();
    if let Some(wait_s) = guard.admit(&guard_key, now, LIFECYCLE_GUARD_WINDOW_S) {
        return json(
            409,
            serde_json::json!({"error": format!("pending_{}", spiral_core::run_control::command_name(command)),
                "message": format!(
                    "a {} of this work item was already accepted",
                    spiral_core::run_control::command_name(command)
                ),
                "retry_in_s": wait_s.round()}),
        );
    }
    let refused = |code: u16, value: Value| {
        guard.release(&guard_key);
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
    // The command's ts strictly sorts after every existing span of the
    // item: `iso` truncates to whole seconds, and same-key spans read
    // in id order - the command must win every order.
    let now = spiral_core::archive::ts_after(&trace.spans, now);
    match spiral_core::run_control::plan(&trace.spans, command) {
        Ok(()) => {
            // The lifecycle signal: one new span, linked to the same
            // work item - the item's history is never rewritten.
            let run = spiral_core::run_control::latest_run(&trace.spans);
            let span = spiral_core::run_control::control_span(
                &item,
                now,
                command,
                run,
                actor.as_deref(),
                reason.as_deref(),
                lease_id.as_deref(),
            );
            match store.append(&span) {
                Ok(_) => {
                    let view = state::fold(&trace.spans);
                    json(
                        200,
                        serde_json::json!({"ok": true, "item": key, "span": span.id,
                            "command": spiral_core::run_control::command_name(command),
                            "run": run,
                            "state": view.state.map(|state| state.as_name().to_string())}),
                    )
                }
                Err(e) => refused(
                    500,
                    serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                ),
            }
        }
        Err(rejection) => refused(
            409,
            serde_json::json!({"error": rejection.code(), "message": rejection.message()}),
        ),
    }
}

// -------------------------------------------------- review API (#129)

/// The factory of the checkout a review route serves (issue #129): the
/// cwd's `factory/` files, the same resolution `spiral serve` itself
/// assumes. `None` when they cannot load - the GET lists rounds
/// unjudged, the POST refuses with a configuration error (a review that
/// cannot be validated is never recorded).
fn review_factory() -> Option<(spiral_core::factory::Factory, String)> {
    spiral_store::factory_files::load_factory(std::path::Path::new("."))
        .ok()
        .map(|(factory, _, version)| (factory, version))
}

// ------------------------------------------------ contract negotiation (#292)

/// A versioned-request gate refusal (issue #292): the status, the
/// stable error code, and the message the route family's body builder
/// replies with - `ok`-shaped for the trigger routes, `error`-shaped
/// for the store routes.
struct ContractRefusal {
    code: u16,
    error: &'static str,
    message: String,
}

/// The versioned-request gate (issue #292): classify one parsed request
/// body against its route's registered schema - the envelope's version
/// check, the named fields, and the opaque extensions. The unsupported
/// and invalid versions refuse before any effect (a capability
/// mismatch the client can read, never a silent drop).
fn contract_gate(
    route: &str,
    fields: serde_json::Map<String, Value>,
) -> Result<spiral_core::contract::ClassifiedBody, ContractRefusal> {
    match spiral_core::contract::classify_body(fields, route) {
        Ok(classified) => Ok(classified),
        Err(spiral_core::contract::SchemaError::Unsupported {
            requested,
            supported,
        }) => Err(ContractRefusal {
            code: 400,
            error: "schema_version",
            message: format!(
                "this server speaks the schema at most version {supported}; the request asked \
                 for {requested} (GET /api/manifest names what this build speaks)"
            ),
        }),
        Err(spiral_core::contract::SchemaError::Invalid(value)) => Err(ContractRefusal {
            code: 400,
            error: "schema_version",
            message: format!(
                "schema_version must be a positive integer the server supports; the body named \
                 {value}"
            ),
        }),
        Err(spiral_core::contract::SchemaError::UnknownRoute(route)) => Err(ContractRefusal {
            code: 500,
            error: "schema_registry",
            message: format!("no schema registry entry for {route}"),
        }),
    }
}

/// The extensions entry a record carries (issue #292): the request's
/// opaque extensions ride the recorded span as one `attrs` entry,
/// verbatim - and only when the body carried at least one, so a
/// pre-#292 client's records stay byte-shape-identical to the
/// pre-#292 ones.
fn record_extensions(
    attrs: &mut serde_json::Map<String, Value>,
    extensions: &serde_json::Map<String, Value>,
) {
    if !extensions.is_empty() {
        attrs.insert(
            spiral_core::contract::EXTENSIONS_FIELD.to_string(),
            serde_json::json!(extensions),
        );
    }
}

/// The server side of the manifest exchange (issue #292): the
/// capability manifest of this build - the contract pieces it speaks
/// plus the factory's modes and budgets as capability flags. A factory
/// that cannot be read folds to the minimal manifest: this is a
/// capability advertisement, fail-soft by construction, never a
/// load-time failure.
fn server_manifest() -> spiral_core::contract::CapabilityManifest {
    let factory = review_factory().map(|(factory, _)| factory);
    spiral_core::contract::CapabilityManifest::from_factory("spiral-serve", factory.as_ref())
}

/// `GET /api/manifest` (issue #292): this build's capability manifest
/// the schema version, the contract pieces, and the factory's
/// capabilities and budgets. `null`-free JSON, sealed with the
/// envelope like every response.
fn api_manifest_get(_options: &Options) -> Vec<u8> {
    match serde_json::to_vec(&server_manifest()) {
        Ok(body) => send(200, &body, "application/json; charset=utf-8"),
        // The manifest derives from serialisable structures; this arm
        // is the defensive answer, in the route family's error shape.
        Err(_) => send(
            500,
            b"{\"error\": \"manifest\", \"message\": \"the manifest could not be serialised\"}",
            "application/json; charset=utf-8",
        ),
    }
}

/// `POST /api/manifest` (issue #292): the schema handshake - the
/// client's capability manifest in, the negotiated common ground out:
/// the version both sides answer each other at, the capabilities they
/// share, per route the optional fields a request may carry, and the
/// client flags this server does not speak (`unsupported`) - a visible
/// mismatch, never a silent drop. The body's keys outside the manifest
/// schema ride the reply's `extensions` echo, verbatim. No state
/// changes: the read scope governs this POST.
fn api_manifest_handshake(request: &Request) -> Vec<u8> {
    if request.too_large {
        return send(
            413,
            b"{\"error\": \"body_too_large\", \"message\": \"the request body is over the \
             manifest endpoint's size cap\"}",
            "application/json; charset=utf-8",
        );
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) | Err(_) => {
            return send(
                400,
                b"{\"error\": \"bad_body\", \"message\": \"the manifest body must be one JSON \
                 object\"}",
                "application/json; charset=utf-8",
            )
        }
    };
    // The client manifest, read field by field - the manual read keeps
    // the body's unknown keys in hand for the reply's extensions echo,
    // instead of refusing them the way a plain derive would.
    let capabilities: std::collections::BTreeSet<String> = body
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut optional_fields = std::collections::BTreeMap::new();
    if let Some(routes) = body.get("optional_fields").and_then(Value::as_object) {
        for (route, fields) in routes {
            let named: std::collections::BTreeSet<String> = fields
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if !named.is_empty() {
                optional_fields.insert(route.clone(), named);
            }
        }
    }
    let client = spiral_core::contract::CapabilityManifest {
        component: body
            .get("component")
            .and_then(Value::as_str)
            .unwrap_or("unknown-client")
            .to_string(),
        schema_version: body
            .get("schema_version")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        capabilities,
        optional_fields,
    };
    // The extensions echo (issue #292): the body's keys outside the
    // manifest schema, verbatim - present in the reply only when the
    // body carried any, so the plain handshake reply stays stable.
    let extensions: serde_json::Map<String, Value> = body
        .iter()
        .filter(|(key, _)| !spiral_core::contract::MANIFEST_SCHEMA_FIELDS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let server = server_manifest();
    let deal = spiral_core::contract::negotiate(&server, &client);
    let mut reply = serde_json::json!({
        "schema_version": deal.schema_version,
        "server": server,
        "client": client,
        "negotiated": deal,
    });
    if !extensions.is_empty() {
        if let Value::Object(fields) = &mut reply {
            fields.insert("extensions".to_string(), serde_json::json!(extensions));
        }
    }
    send(
        200,
        reply.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

// -------------------------------------------------------- user-state API (#297)

/// One store error's HTTP answer (issue #297): the retryable busy is
/// the 503 the client's bounded replay tolerates, the refused
/// mutation is the 422 that names what was wrong with it, the
/// unreadable home and the fail-closed foreign schema are the 500s
/// they are.
fn user_state_error_response(error: &UserStateError) -> Vec<u8> {
    let (code, name): (u16, &str) = match error {
        UserStateError::Busy(_) => (503, "store_busy"),
        UserStateError::Refused(_) => (422, "refused"),
        UserStateError::Schema(_) => (500, "schema_mismatch"),
        UserStateError::Io(_) => (500, "store_unavailable"),
    };
    send(
        code,
        serde_json::json!({"ok": false, "error": name, "message": error.to_string()})
            .to_string()
            .as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// `GET /api/user_state` (issue #297): the caller's own key-value map
/// every namespaced entry sorted, or one namespace's entries when a
/// non-empty `?ns=` filters. An identity with no document reads as
/// the empty map of the first run; the store's lock-free read makes
/// no writer wait.
fn api_user_state_get(options: &Options, user: &str, query: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    // The `?ns=` filter (issue #297): a non-empty value narrows the
    // answer to one namespace; the absent (or empty) filter reads
    // whole - the client's merge wants everything.
    let namespace = parse_query(query)
        .into_iter()
        .find(|(name, _)| name == "ns")
        .map(|(_, value)| percent_decode(&value))
        .unwrap_or_default();
    let store = match UserStateStore::open(&resolve_home(options)) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                json!({"ok": false, "error": "store_unavailable",
                    "message": e.to_string()}),
            )
        }
    };
    let read = if namespace.is_empty() {
        store.read(user)
    } else {
        store.read_namespace(user, &namespace)
    };
    match read {
        Ok(entries) => json(200, json!({"ok": true, "user": user, "entries": entries})),
        Err(e) => user_state_error_response(&e),
    }
}

/// `POST /api/user_state` (issue #297): one namespaced key's upsert on
/// the caller's own map. The body carries `namespace`, `key`, `value`
/// and the optional compare-and-swap token `cas` - the store
/// `ts` the caller last saw - so a stale caller conflicts instead of
/// silently overwriting; the `ts` field is the caller's own stamp and
/// rides only the acknowledgment's echo, the store stamps the
/// authoritative moment (backend-authoritative). A conflict answers
/// 409 with the current entry: the moment and the value.
fn api_user_state_upsert(options: &Options, user: &str, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return send(
            413,
            b"{\"error\": \"body_too_large\", \"message\": \"the request body is over the \
             user-state endpoint's size cap\"}",
            "application/json; charset=utf-8",
        );
    }
    let fields = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) | Err(_) => {
            return json(
                400,
                json!({"ok": false, "error": "bad_body",
                    "message": "the user-state body must be one JSON object"}),
            )
        }
    };
    // The versioned-body gate (issue #292): the envelope check, the
    // named fields, and the opaque extensions in one classification,
    // before any effect.
    let classified = match contract_gate("/api/user_state", fields) {
        Ok(classified) => classified,
        Err(refusal) => {
            return json(
                refusal.code,
                json!({"ok": false, "error": refusal.error, "message": refusal.message}),
            )
        }
    };
    let fields = classified.fields;
    let Some(namespace) = fields.get("namespace").and_then(Value::as_str) else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "namespace is required"}),
        );
    };
    let Some(key) = fields.get("key").and_then(Value::as_str) else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "key is required"}),
        );
    };
    let Some(value) = fields.get("value") else {
        return json(
            400,
            json!({"ok": false, "error": "bad_body", "message": "value is required"}),
        );
    };
    // The compare-and-swap token (issue #297): absent or null means
    // "no belief" - the write takes; a number must be a `u64` moment;
    // anything else is the body's lie, refused before the store.
    let cas = match fields.get("cas") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => match number.as_u64() {
            Some(token) => Some(token),
            None => {
                return json(
                    400,
                    json!({"ok": false, "error": "bad_body",
                        "message": "cas must be a non-negative integer timestamp"}),
                )
            }
        },
        Some(_) => {
            return json(
                400,
                json!({"ok": false, "error": "bad_body",
                    "message": "cas must be a non-negative integer timestamp"}),
            )
        }
    };
    let store = match UserStateStore::open(&resolve_home(options)) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                json!({"ok": false, "error": "store_unavailable",
                    "message": e.to_string()}),
            )
        }
    };
    // The moment is the server's (backend-authoritative, issue #297):
    // the wall clock the serve process owns, in the same unix
    // milliseconds the store stores.
    let now = (system_now_f64() * 1000.0) as u64;
    match store.upsert(user, namespace, key, value.clone(), cas, now) {
        Ok(UpsertOutcome::Written { ts }) => json(
            200,
            json!({"ok": true, "namespace": namespace, "key": key, "ts": ts}),
        ),
        Ok(UpsertOutcome::Conflict { ts, value }) => json(
            409,
            json!({"ok": false, "error": "conflict", "namespace": namespace,
                "key": key, "ts": ts, "value": value}),
        ),
        Err(e) => user_state_error_response(&e),
    }
}

/// GET /api/reviews (issue #129): the review rounds and decisions read
/// back from every trace the store holds - the ledger's API view. One
/// row per item that ever opened a round; the merge verdict of the
/// current round rides along when a loadable factory gates the item's
/// repo, never otherwise.
fn api_reviews(options: &Options) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let home = resolve_home(options);
    let payload = match std::panic::catch_unwind(|| reviews_payload(&home)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({"reviews": [], "parse_errors": 0,
            "error": "RuntimeError: reviews read panicked"}),
    };
    json(200, payload)
}

/// The GET /api/reviews read (fail-soft, issue #129): rounds come off
/// the traces, everything else is computed - never stored twice.
fn reviews_payload(home: &PathBuf) -> Value {
    let on_error = |message: String| {
        serde_json::json!({
            "reviews": [],
            "parse_errors": 0,
            "error": message.chars().take(200).collect::<String>(),
        })
    };
    let store = match TraceStore::open(home) {
        Ok(store) => store,
        Err(e) => return on_error(format!("trace store: {e}")),
    };
    // The batch query layer (issue #179): the whole fleet in one bulk
    // fetch - the review spans and their folds read from it, never one
    // store query per item.
    let batch = match store.read_all_items() {
        Ok(batch) => batch,
        Err(e) => return on_error(format!("trace store listing: {e}")),
    };
    let parse_errors = batch.parse_errors();
    let (spans_by_item, _) = batch.into_spans();
    let views = state::fold_batch(&spans_by_item);
    let factory = review_factory();
    let mut rows: Vec<Value> = Vec::new();
    for (item, spans) in &spans_by_item {
        if !spans.iter().any(spiral_core::review::is_review_span) {
            continue;
        }
        let view = &views[item];
        let row = review_row(&item.to_string(), spans, view, &factory);
        rows.push(row);
    }
    serde_json::json!({"reviews": rows, "parse_errors": parse_errors})
}

/// GET /api/merge_gate (issue #235): the merge-gate tripwire's read -
/// the committed rule set and mode of the loadable factory, the
/// glob-gap warnings of that rule set and every recorded hold and
/// observation off the traces (item-bound and fleet spans). Fail-soft:
/// a store that cannot open or a factory that cannot load answers with
/// the pieces it still knows, never a 500 for the console's data face.
fn api_merge_gate(options: &Options) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let home = resolve_home(options);
    let payload = match std::panic::catch_unwind(|| merge_gate_payload(&home)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({"mode": "off", "rules": [], "warnings": [],
            "holds": [], "observations": [], "evaluations": 0,
            "error": "RuntimeError: merge gate read panicked"}),
    };
    json(200, payload)
}

/// The GET /api/merge_gate read (fail-soft, issue #235): everything the
/// tripwire's panel and audit need in one bounded answer.
fn merge_gate_payload(home: &PathBuf) -> Value {
    let on_error = |message: String| {
        serde_json::json!({
            "mode": "off",
            "rules": [],
            "warnings": [],
            "holds": [],
            "observations": [],
            "evaluations": 0,
            "error": message.chars().take(200).collect::<String>(),
        })
    };
    // The committed definition: mode, rules, warnings. No loadable
    // definition is honest `off` + empty - the tripwire has no say.
    let factory = review_factory();
    let (mode, rules, warnings) = match &factory {
        Some((factory, _)) => {
            let mut mode = merge_gate::mode_word(factory.merge_gate.mode);
            if factory.merge_gate.mode == MergeGateMode::Off {
                mode = "off";
            }
            let warnings = merge_gate::glob_gap_warnings(&factory.merge_gate);
            let rules: Vec<Value> = factory
                .merge_gate
                .rules
                .iter()
                .map(|rule| {
                    serde_json::json!({
                        "id": rule.id,
                        "reason": rule.reason,
                        "path_globs": rule.path_globs,
                        "content_patterns": rule.content_patterns,
                        "max_added": rule.max_added,
                        "max_removed": rule.max_removed,
                        "exclude_paths": rule.exclude_paths,
                    })
                })
                .collect();
            (mode, rules, warnings)
        }
        None => ("off", Vec::new(), Vec::new()),
    };
    // The recorded outcomes: holds, observations, evaluated count off
    // the traces, the item-bound spans plus the fleet ones.
    let mut holds: Vec<Value> = Vec::new();
    let mut observations: Vec<Value> = Vec::new();
    let mut evaluations = 0_usize;
    let mut note = |spans: &[Span]| {
        for span in spans {
            match span.kind.as_str() {
                "merge_gate_held" => holds.push(gate_row(span)),
                "merge_gate_observed" => observations.push(gate_row(span)),
                "merge_gate_evaluated" => evaluations += 1,
                _ => {}
            }
        }
    };
    match TraceStore::open(home) {
        Ok(store) => {
            match store.read_all_items() {
                Ok(batch) => {
                    let (spans_by_item, _) = batch.into_spans();
                    for spans in spans_by_item.values() {
                        note(spans);
                    }
                }
                Err(e) => return on_error(format!("trace store listing: {e}")),
            }
            for span in store.fleet_spans() {
                note(std::slice::from_ref(&span));
            }
        }
        Err(e) => return on_error(format!("trace store: {e}")),
    }
    serde_json::json!({
        "mode": mode,
        "rules": rules,
        "warnings": warnings,
        "holds": holds,
        "observations": observations,
        "evaluations": evaluations,
    })
}

/// One hold or observation row of the merge-gate panel: the item (when
/// the span carries one), the evaluated head, the fired rule ids, the
/// run and the stamp.
fn gate_row(span: &Span) -> Value {
    serde_json::json!({
        "item": span.item.as_ref().map(|item| item.to_string()),
        "sha": span.attrs.get("sha").cloned().unwrap_or(Value::Null),
        "rules": span
            .attrs
            .get("rules")
            .cloned()
            .unwrap_or_else(|| json!([])),
        "run": span.run,
        "ts": span.ts,
    })
}

/// GET /api/scheduling (issue #242): the fleet scheduler's read - the
/// loadable factory's `[scheduling]` configuration (absent = the inert
/// default), its rule validation against the invariants ceiling, the
/// folded fleet's scheduling snapshots, and the plan preview the pure
/// scheduler produces over that fleet: every non-terminal,
/// non-in-flight item reads as waiting, nothing reads as running (the
/// runner's queue lives in its own process - the preview reads the
/// same fold the runner's pass does). Fail-soft like the merge-gate
/// read: a store that cannot open or a factory that cannot load
/// answers with the pieces it still knows, never a 500.
fn api_scheduling(options: &Options) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let home = resolve_home(options);
    let payload = match std::panic::catch_unwind(|| scheduling_payload(&home)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({"config": null, "validation_errors": [],
            "load_errors": [], "fleet": [], "plan": null,
            "error": "RuntimeError: scheduling read panicked"}),
    };
    json(200, payload)
}

/// The GET /api/scheduling read (fail-soft, issue #242): the
/// configuration, its validation, the fleet snapshots and the plan
/// preview in one bounded answer.
fn scheduling_payload(home: &PathBuf) -> Value {
    let on_error = |message: String| {
        serde_json::json!({
            "config": null,
            "validation_errors": [],
            "load_errors": [],
            "fleet": [],
            "plan": null,
            "error": message.chars().take(200).collect::<String>(),
        })
    };
    // The loadable definition: the `[scheduling]` table as the
    // operator wrote it and the invariants ceiling the validation
    // reads. A definition that loads not carries its problems in
    // `load_errors` (the same collect `factory check` reports) - the
    // configuration reads honestly absent, the preview plans with the
    // inert default, never a guess.
    let (config, validation, load_errors, fleet_caps_option) =
        match spiral_store::factory_files::load_factory(std::path::Path::new(".")) {
            Ok((factory, invariants, _version)) => {
                let config = factory.scheduling;
                let validation = if config.is_absent() {
                    Vec::new()
                } else {
                    config.validation_errors(invariants.ceilings.retries_per_item)
                };
                // The declared fleets' concurrent-run ceilings (issue
                // #184): the preview consults the same declarations the
                // runner's pass does.
                let caps: BTreeMap<String, usize> = factory
                    .runner_fleets
                    .iter()
                    .filter_map(|fleet| {
                        fleet
                            .max_concurrent
                            .map(|cap| (fleet.name.clone(), cap as usize))
                    })
                    .collect();
                (Some(config), validation, Vec::new(), Some(caps))
            }
            Err(load) => (None, Vec::new(), load.errors, None),
        };
    let effective = config.clone().unwrap_or_else(SchedulingConfig::default);
    // The fleet read: the same batch fetch + fold the runner's pass
    // does, one store query; each item's scheduling snapshot and
    // whether the preview plans it as waiting (no state, queued, or a
    // failed item still inside its budget - the planner parks the
    // spent ones itself).
    let store = match TraceStore::open(home) {
        Ok(store) => store,
        Err(e) => return on_error(format!("trace store: {e}")),
    };
    let views = match spiral_exec::ingest_github::views_from_store(&store) {
        Ok(views) => views,
        Err(e) => return on_error(format!("trace store read: {e}")),
    };
    let waiting_state = |view: &ItemView| {
        matches!(
            view.state,
            None | Some(state::ItemState::Queued) | Some(state::ItemState::Failed)
        )
    };
    let fleet: BTreeMap<String, SchedItem> = views
        .iter()
        .map(|(item, view)| (item.to_string(), SchedItem::of_view(item, view)))
        .collect();
    let waiting: Vec<SchedItem> = views
        .iter()
        .filter(|(_, view)| waiting_state(view))
        .map(|(item, view)| SchedItem::of_view(item, view))
        .collect();
    let plan = scheduler::plan(
        &waiting,
        &fleet,
        &[],
        &effective,
        &fleet_caps_option.clone().unwrap_or_default(),
    );
    let fleet_rows: Vec<Value> = views
        .iter()
        .map(|(item, view)| {
            serde_json::json!({
                "item": item.to_string(),
                "labels": view.labels,
                "retries": view.retries,
                "state": view
                    .state
                    .map(|s| serde_json::to_value(s).unwrap_or(Value::Null)),
                "waiting": waiting_state(view),
            })
        })
        .collect();
    serde_json::json!({
        "config": config
            .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
            .unwrap_or(Value::Null),
        "validation_errors": validation,
        "load_errors": load_errors,
        "fleet": fleet_rows,
        "plan": serde_json::to_value(&plan).unwrap_or(Value::Null),
    })
}

// ------------------------------------------- usage per agent (issue #5127)

/// GET /api/usage?from=YYYY-MM-DD&to=YYYY-MM-DD - fail-soft like every
/// read here.
fn api_usage(options: &Options, query: &str) -> Vec<u8> {
    let bound = |key: &str| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='))
    };
    let payload =
        crate::agent_usage::usage_payload(&resolve_home(options), bound("from"), bound("to"))
            .unwrap_or_else(|e| serde_json::json!({"agents": [], "error": e}));
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// GET /api/skills?project=&provider=&model=&from=&to= (issue #5233) -
/// fail-soft like every read here.
fn api_skills(options: &Options, query: &str) -> Vec<u8> {
    let filters: Vec<(String, String)> = query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(key, value)| (key.to_string(), percent_decode(value)))
        .collect();
    let payload = crate::skill_usage::skills_payload(
        &resolve_home(options),
        &options.factory_root_path(),
        &filters,
    )
    .unwrap_or_else(|e| serde_json::json!({"skills": [], "unused": [], "error": e}));
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

// ------------------------- the cap forecast (#5008), stream alerts (#5240)

/// GET /api/forecast?window_minutes= and GET /api/alerts - fail-soft like
/// every read here.
fn api_watchouts(options: &Options, path: &str, query: &str) -> Vec<u8> {
    let home = resolve_home(options);
    let root = options.factory_root_path();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        });
    let payload = if path == "/api/forecast" {
        let window = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("window_minutes="));
        crate::watchouts::forecast_payload(&home, &root, window, now)
    } else {
        crate::watchouts::alerts_payload(&home, &root, now)
    };
    let payload = payload.unwrap_or_else(|e| serde_json::json!({"error": e}));
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

// ------------------------------------------------------ the DORA read (#239)

/// GET /api/dora (issue #239) - the DORA delivery metrics per
/// repository and ISO week, fail-soft like every read here: a store
/// that cannot open answers `{"rows": [], "warnings": [], "error": …}`,
/// never a 500 and never a panic past the HTTP surface. The optional
/// `?repo=owner/repo` narrows to one repository; `?from=YYYY-MM-DD&to=
/// YYYY-MM-DD` narrows to a week-granular range (the bounds' boundary
/// weeks included whole). An unreadable bound is no bound - the house
/// rule `?last=` and `?fresh_s=` follow: a typo never hides the report
/// behind an error.
fn api_dora(options: &Options, query: &str) -> Vec<u8> {
    let (repo, from, to) = parse_dora_query(query);
    let home = resolve_home(options);
    let payload = match std::panic::catch_unwind(|| {
        dora_payload(
            &home.to_string_lossy(),
            repo.as_deref(),
            from.as_deref(),
            to.as_deref(),
        )
    }) {
        Ok(Ok(payload)) => payload,
        Ok(Err(e)) => serde_json::json!({
            "rows": [],
            "warnings": [],
            "error": e.chars().take(200).collect::<String>(),
        }),
        Err(_) => serde_json::json!({
            "rows": [],
            "warnings": [],
            "error": "RuntimeError: dora read panicked",
        }),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// GET /api/integrations (issue #209) - the observability catalog and
/// the fan-out's per-destination delivery health, fail-soft like every
/// read here: an unopenable store answers the error envelope, never a
/// 500 and never a panic past the HTTP surface. A configured-but-broken
/// catalog surfaces in the payload (the fan-out stays off there too).
fn api_integrations(options: &Options) -> Vec<u8> {
    let home = resolve_home(options);
    let observability = options.observability.as_str().trim().to_string();
    let explicit = (!observability.is_empty()).then_some(observability.as_str());
    let payload = match std::panic::catch_unwind(|| observe::integrations_payload(&home, explicit))
    {
        Ok(Ok(payload)) => payload,
        Ok(Err(e)) => json!({
            "schema": 1,
            "configured": false,
            "error": e.chars().take(200).collect::<String>(),
            "catalog": Value::Null,
            "generation": Value::Null,
            "destinations": [],
            "updated_ts": Value::Null,
            "transitions": {},
        }),
        Err(_) => json!({
            "schema": 1,
            "configured": false,
            "error": "RuntimeError: integrations read panicked",
            "catalog": Value::Null,
            "generation": Value::Null,
            "destinations": [],
            "updated_ts": Value::Null,
            "transitions": {},
        }),
    };
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// GET /metrics (issue #209) - the Prometheus text exposition (the
/// delivery counters by destination plus the transitions family),
/// rendered from the persisted delivery health. A pass that has not
/// run yet is a comment-only body; a broken store is a 500 with the
/// error's words.
fn api_metrics_text(options: &Options) -> Vec<u8> {
    let home = resolve_home(options);
    match std::panic::catch_unwind(|| observe::metrics_exposition(&home)) {
        Ok(Ok(text)) => send(
            200,
            text.as_bytes(),
            "text/plain; charset=utf-8; version=0.0.4",
        ),
        Ok(Err(e)) => send(
            500,
            format!("# spiral observability exposition unavailable: {}\n", e).as_bytes(),
            "text/plain; charset=utf-8",
        ),
        Err(_) => send(
            500,
            b"# spiral observability exposition unavailable: panicked\n",
            "text/plain; charset=utf-8",
        ),
    }
}

/// The `?repo=&from=&to=` query of the DORA read - the repository
/// segment percent-decoded (the page links encode `owner/repo`), the
/// date bounds taken verbatim for the strict `YYYY-MM-DD` parse.
fn parse_dora_query(query: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut params = (None, None, None);
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("repo=") {
            params.0 = (!value.is_empty()).then(|| percent_decode(value));
        } else if let Some(value) = pair.strip_prefix("from=") {
            params.1 = (!value.is_empty()).then(|| value.to_string());
        } else if let Some(value) = pair.strip_prefix("to=") {
            params.2 = (!value.is_empty()).then(|| value.to_string());
        }
    }
    params
}

/// One item's review row: the current round (token, SHA, reviewer,
/// requested stamp), the fold state, the merge verdict when the factory
/// gates the repo, and the item's recorded decisions.
fn review_row(
    item_text: &str,
    spans: &[Span],
    view: &ItemView,
    factory: &Option<(spiral_core::factory::Factory, String)>,
) -> Value {
    // The current round: the item's newest `review_requested` span.
    let round = spans.iter().rfind(|span| {
        span.source == spiral_core::review::SOURCE
            && span.kind == spiral_core::review::REVIEW_REQUESTED
    });
    let rules = factory.as_ref().and_then(|(factory, _)| {
        let owner_repo = item_text.split('#').next().unwrap_or_default();
        let trusted = &factory.trusted_authors;
        factory
            .target
            .iter()
            .find(|target| target.repo == owner_repo)
            .and_then(|target| spiral_core::review::ReviewRules::for_target(target, trusted))
    });
    let decision = |value: &str| {
        spiral_core::review::Decision::parse(value)
            .map(|parsed| json!(parsed.as_str()))
            .unwrap_or_else(|| json!(value))
    };
    let decisions: Vec<Value> = spiral_core::review::decisions_from_spans(spans, item_text)
        .iter()
        .map(|record| {
            serde_json::json!({
                "reviewer": record.reviewer,
                "decision": decision(&record.decision),
                "ts": record.ts,
                "token": record.token,
                "superseded": record.superseded,
            })
        })
        .collect();
    let mut row = serde_json::json!({
        "item": item_text,
        "state": view.state.map(|s| serde_json::to_value(s).unwrap_or_default())
            .unwrap_or(Value::Null),
        "decisions": decisions,
    });
    if let Some(object) = row.as_object_mut() {
        if let Some(round) = round {
            object.insert(
                "round".into(),
                serde_json::json!({
                    "token": round.attrs.get("token").cloned().unwrap_or(Value::Null),
                    "sha": round.attrs.get("sha").cloned().unwrap_or(Value::Null),
                    "reviewer": round.attrs.get("reviewer").cloned().unwrap_or(Value::Null),
                    "requested_ts": round.ts,
                }),
            );
        }
        let verdict_text = match rules {
            None => Value::Null,
            Some(rules) => match spiral_core::review::merge_verdict(spans, Some(&rules)) {
                spiral_core::review::Verdict::Allow => json!("allow"),
                spiral_core::review::Verdict::Block(reason) => json!(reason.as_str()),
            },
        };
        object.insert("merge".into(), verdict_text);
    }
    row
}

/// POST /api/reviews (issue #129): record one human review decision.
/// Body: `{"item", "reviewer", "decision", "token"}` - the item ref, a
/// validated reviewer, `approve` | `reject` | `dismiss`, and the round
/// token. Validation runs the pure gate ([`spiral_core::review::validate_decision`])
/// over the store's freshest spans; a success appends exactly one span
/// (the `(item, token)` span-id dedupe is the unique index), and the
/// error map says which edge case refused the write.
/// List all active error slots (issue #334).
fn api_error_slots(_options: &Options) -> Vec<u8> {
    // The error slots are per-dashboard-instance state, not persisted.
    // For now, return an empty list since we don't have access to the
    // dashboard instance here. In a full implementation, this would be
    // passed through the request context or stored in a shared registry.
    let json = serde_json::json!({
        "error_slots": [],
        "count": 0,
        "note": "Error slots are per-connection and not persisted across requests"
    });
    serde_json::to_vec(&json).unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec())
}

/// Clear an error slot for a specific agent role (issue #334).
fn api_error_slot_clear(_options: &Options, request: &Request) -> Vec<u8> {
    // Parse the request body to get the agent role
    let body_str = String::from_utf8_lossy(&request.body);
    let parsed: serde_json::Value = match serde_json::from_str(&body_str) {
        Ok(v) => v,
        Err(_) => {
            return send(
                400,
                br#"{"error":"invalid_json","message":"request body must be valid JSON"}"#,
                "application/json; charset=utf-8",
            );
        }
    };

    let agent_role = match parsed.get("agent_role").and_then(|v| v.as_str()) {
        Some(role) => role,
        None => {
            return send(
                400,
                br#"{"error":"missing_agent_role","message":"request must include 'agent_role' field"}"#,
                "application/json; charset=utf-8",
            );
        }
    };

    // In a full implementation, this would clear the specific agent's slot
    // from the dashboard's error_slots registry. For now, return success.
    let json = serde_json::json!({
        "ok": true,
        "cleared": agent_role,
        "note": "Error slots are per-connection; this endpoint is a placeholder"
    });
    serde_json::to_vec(&json).unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec())
}

/// Reset all error slots (issue #334).
fn api_error_slots_reset(_options: &Options) -> Vec<u8> {
    // In a full implementation, this would clear all error slots from
    // the dashboard's error_slots registry. For now, return success.
    let json = serde_json::json!({
        "ok": true,
        "note": "Error slots are per-connection; this endpoint is a placeholder"
    });
    serde_json::to_vec(&json).unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec())
}

/// List corrupted items (issue #334).
fn api_corrupted_items(options: &Options) -> Vec<u8> {
    use spiral_store::corrupted;

    let daemon_dir = if options.daemon_dir.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(&options.daemon_dir)
    };

    match corrupted::list_corrupted_items(&daemon_dir) {
        Ok(items) => {
            let json = serde_json::json!({
                "corrupted_items": items,
                "count": items.len(),
            });
            serde_json::to_vec(&json).unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec())
        }
        Err(e) => {
            let json = serde_json::json!({
                "error": "corrupted_items_load",
                "message": e.to_string(),
            });
            serde_json::to_vec(&json).unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec())
        }
    }
}

/// Delete a corrupted item by ID (issue #334).
fn api_corrupted_item_delete(
    options: &Options,
    caller_id: Option<&str>,
    request: &Request,
) -> Vec<u8> {
    use spiral_store::corrupted;

    let daemon_dir = if options.daemon_dir.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(&options.daemon_dir)
    };

    // Parse the request body to get the item ID
    let body_str = String::from_utf8_lossy(&request.body);
    let parsed: serde_json::Value = match serde_json::from_str(&body_str) {
        Ok(v) => v,
        Err(_) => {
            return send(
                400,
                br#"{"error":"invalid_json","message":"request body must be valid JSON"}"#,
                "application/json; charset=utf-8",
            );
        }
    };

    let item_id = match parsed.get("id").and_then(|v| v.as_str()) {
        Some(id) => id,
        None => {
            return send(
                400,
                br#"{"error":"missing_id","message":"request must include 'id' field"}"#,
                "application/json; charset=utf-8",
            );
        }
    };

    let outcome = audited_delete(
        options,
        caller_id,
        request,
        "corrupted_item_delete",
        item_id,
        || {
            Ok::<_, std::io::Error>(
                corrupted::delete_corrupted_item(&daemon_dir, item_id)?
                    .then(|| corrupted::list_corrupted_items(&daemon_dir).map(|items| items.len())),
            )
        },
    );
    match outcome {
        Ok(true) => {
            let json = serde_json::json!({
                "ok": true,
                "deleted": item_id,
            });
            serde_json::to_vec(&json).unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec())
        }
        Ok(false) => {
            let json = serde_json::json!({
                "ok": false,
                "error": "not_found",
                "message": format!("corrupted item '{}' not found", item_id),
            });
            serde_json::to_vec(&json).unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec())
        }
        Err(RemovalError::Audit(e)) => audit_failed(&e),
        Err(RemovalError::Remove(e)) => {
            let json = serde_json::json!({
                "error": "delete_failed",
                "message": e.to_string(),
            });
            serde_json::to_vec(&json).unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec())
        }
    }
}

fn api_review_decision(options: &Options, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    // Body shape: exactly one JSON object; an oversized one is refused
    // unread, an unparsable one refused before any effect.
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the review endpoint's size cap"}),
        );
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the review body must be one JSON object"}),
            )
        }
        Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the review body must be one JSON object"}),
            )
        }
    };
    // The versioned-body gate (issue #292): the envelope check and the
    // named/extension split, before any gate validation or record.
    let classified = match contract_gate("/api/reviews", body) {
        Ok(classified) => classified,
        Err(refusal) => {
            return json(
                refusal.code,
                serde_json::json!({"error": refusal.error, "message": refusal.message}),
            )
        }
    };
    let body = classified.fields;
    let review_extensions = classified.extensions;
    let field_of = |name: &str| -> Option<String> {
        body.get(name)
            .and_then(Value::as_str)
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    };
    let item_text = field_of("item");
    let reviewer = field_of("reviewer");
    let decision_text = field_of("decision");
    let token = field_of("token");
    let Some(item_text) = item_text else {
        return json(
            400,
            serde_json::json!({"error": "bad_item",
                "message": "the review body must name an item (owner/repo#issue)"}),
        );
    };
    let item = match ItemRef::parse(&item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                &item_text, &e,
            ))
        }
    };
    let reviewer = match reviewer {
        Some(reviewer) => reviewer,
        None => {
            return json(
                400,
                serde_json::json!({"error": "bad_reviewer",
                    "message": "the review body must name a reviewer"}),
            )
        }
    };
    let decision = match decision_text
        .as_deref()
        .and_then(spiral_core::review::Decision::parse)
    {
        Some(decision) => decision,
        None => {
            return json(
                400,
                serde_json::json!({"error": "bad_decision",
                    "message": "the decision must be one of approve | reject | dismiss"}),
            )
        }
    };
    // The gate cannot read a factory it cannot load: refuse rather than
    // record an unvalidated review (issue #129).
    let Some((factory, factory_version)) = review_factory() else {
        return json(
            500,
            serde_json::json!({"error": "factory_unavailable",
                "message": "factory/factory.toml could not be loaded - no review can be validated"}),
        );
    };
    let owner_repo = format!("{}/{}", item.owner, item.repo);
    let target = factory
        .target
        .iter()
        .find(|target| target.repo == owner_repo);
    let rules = target.and_then(|target| {
        spiral_core::review::ReviewRules::for_target(target, &factory.trusted_authors)
    });
    let Some(rules) = rules else {
        // Gate off for the repo - or no such repo. Nothing to decide on.
        return json(
            404,
            serde_json::json!({"error": "not_found",
                "message": format!("{owner_repo}: no review gate is configured for this repo")}),
        );
    };
    let let_store = |code: u16, error: &str, message: String| {
        json(
            code,
            serde_json::json!({"error": error, "message": message}),
        )
    };
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => return let_store(500, "trace_store", format!("trace store: {e}")),
    };
    // The freshest spans govern: the validation and the append both read
    // the store, so a decision names the round the trace has now.
    let trace = store.read_item(&item);
    let existing = spiral_core::review::decisions_from_spans(&trace.spans, &item_text);
    let span = match spiral_core::review::validate_decision(
        &trace.spans,
        &item_text,
        &reviewer,
        decision,
        token.as_deref().unwrap_or_default(),
        Some(&rules),
        spiral_core::review::TokenScope::Merge,
        &existing,
    ) {
        Ok(()) => {
            let now = system_now_f64();
            let mut span = spiral_core::review::span_review_decision(
                lifecycle::iso(Some(now)).unwrap_or_default().as_str(),
                &item,
                &factory_version,
                decision,
                &reviewer,
                token.as_deref().unwrap_or_default(),
            );
            // The body's opaque extensions ride the recorded decision
            // (issue #292): one `attrs` entry, verbatim.
            record_extensions(&mut span.attrs, &review_extensions);
            span
        }
        Err(rejection) => {
            let (code, error, message) = match rejection {
                spiral_core::review::RecordError::NoRound => (
                    404,
                    "no_round",
                    format!("{item_text}: no open review round - nothing to decide on"),
                ),
                spiral_core::review::RecordError::ReviewerInvalid(what) => (
                    403,
                    "reviewer_invalid",
                    format!("{reviewer}: not a valid {what} (write access and human-only)"),
                ),
                spiral_core::review::RecordError::Scope => (
                    403,
                    "token_scope",
                    "the presenting token may not record review decisions".to_string(),
                ),
                spiral_core::review::RecordError::Duplicate => (
                    409,
                    "duplicate_decision",
                    format!("{item_text}: the round was already decided - a round decides once"),
                ),
                spiral_core::review::RecordError::Stale(reason) => {
                    let why = match reason {
                        spiral_core::review::StaleReason::MissingToken => {
                            "the decision carries no round token"
                        }
                        spiral_core::review::StaleReason::UnknownRound => {
                            "the token is not the current round's (the item moved on)"
                        }
                    };
                    (409, "stale_decision", format!("{item_text}: {why}"))
                }
                // Fencing is the runner-lease path (issue #129 keeps it
                // for the components that lease); the API presents no
                // lease at all - a defensive arm for a state the HTTP
                // surface never enters, still counted.
                spiral_core::review::RecordError::Fenced => (
                    409,
                    "fenced",
                    "the writer's lease expired - the decision was refused".to_string(),
                ),
            };
            return let_store(code, error, message);
        }
    };
    match store.append(&span) {
        Ok(_) => json(
            200,
            serde_json::json!({"ok": true, "item": item_text,
                "decision": decision.as_str(), "reviewer": reviewer,
                "token": token.as_deref().unwrap_or_default(),
                "span": span.id}),
        ),
        Err(_) => {
            // The store refuses a duplicate append by id and a malformed
            // span: the decision was already recorded by a concurrent
            // winner with the same (item, token) - the same conflict a
            // repeated POST reads as `duplicate_decision`.
            let_store(
                409,
                "duplicate_decision",
                format!("{item_text}: the round was already decided - a round decides once"),
            )
        }
    }
}

// ---------------------------------------------------- alias API (#1673)

use spiral_core::rename::{alias_cleared_span, alias_span};
pub use spiral_core::rename::{ALIAS_CLEARED_KIND, ALIAS_SET_KIND};

/// GET /api/aliases (issue #1673): the whole per-repo display-alias table.
/// `{"aliases": {"owner/repo#issue": "alias", ...}}` - an empty or missing
/// table reads as `{"aliases": {}}`, never an error (the app falls back to
/// raw identities).
fn api_aliases_list(options: &Options) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let home = resolve_home(options);
    let payload = match std::panic::catch_unwind(move || aliases_payload(&home)) {
        Ok(p) => p,
        Err(_) => serde_json::json!({"aliases": {},
            "error": "RuntimeError: alias read panicked"}),
    };
    json(200, payload)
}

/// The alias table read for [`api_aliases_list`] (fail-soft): the store is
/// optional - a broken or missing table ships as `{}` with the error text.
fn aliases_payload(home: &std::path::Path) -> Value {
    let store = match AliasStore::open(home) {
        Ok(store) => store,
        Err(e) => return serde_json::json!({"aliases": {}, "error": format!("{e}")}),
    };
    match store.list() {
        Ok(aliases) => serde_json::json!({"aliases": aliases}),
        Err(e) => serde_json::json!({"aliases": {}, "error": format!("{e}")}),
    }
}

/// GET /api/aliases/{item} (issue #1673): one item's alias. The item ref is
/// percent-decoded from the path segment; a missing alias reads as
/// `{"alias": null}` - a 404 would make the app's render path special-case
/// emptiness it can just as well treat as "no alias".
fn api_alias_get(options: &Options, item_text: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        Err(e) => {
            return json(
                400,
                serde_json::json!({"error": "bad_item", "message": format!("{item_text}: {e}")}),
            )
        }
    };
    let home = resolve_home(options);
    let store = match AliasStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "alias_store", "message": format!("{e}")}),
            )
        }
    };
    let alias = match store.get(&item) {
        Ok(alias) => alias,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "alias_store", "message": format!("{e}")}),
            )
        }
    };
    json(
        200,
        serde_json::json!({"item": item.to_string(), "alias": alias}),
    )
}

/// POST /api/aliases (issue #1673): set one item's display alias.
/// Body: `{"item", "alias"}` - the item ref and the new alias. The write
/// goes through [`AliasStore::set`], which is idempotent (re-setting the
/// same alias reports `written: false` and rewrites nothing) and refuses an
/// empty alias ("clear it instead"). A written alias appends exactly one
/// `alias_set` span; the raw issue identity is never rewritten anywhere.
fn api_alias_set(options: &Options, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    // Body shape: exactly one JSON object; an oversized one is refused
    // unread, an unparsable one refused before any effect.
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the aliases endpoint's size cap"}),
        );
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) | Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the alias body must be one JSON object"}),
            )
        }
    };
    let field_of = |name: &str| -> Option<String> {
        body.get(name)
            .and_then(Value::as_str)
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    };
    let Some(item_text) = field_of("item") else {
        return json(
            400,
            serde_json::json!({"error": "bad_item",
                "message": "the alias body must name an item (owner/repo#issue)"}),
        );
    };
    let Some(alias) = field_of("alias") else {
        return json(
            400,
            serde_json::json!({"error": "bad_alias",
                "message": "the alias body must carry a non-empty alias - clear the item instead"}),
        );
    };
    let item = match ItemRef::parse(&item_text) {
        Ok(item) => item,
        Err(e) => {
            return json(
                400,
                serde_json::json!({"error": "bad_item", "message": format!("{item_text}: {e}")}),
            )
        }
    };
    let home = resolve_home(options);
    let store = match AliasStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "alias_store", "message": format!("{e}")}),
            )
        }
    };
    let key = item.to_string();
    match store.set(&item, &alias) {
        Ok(outcome) => {
            let written = matches!(outcome, AliasSetOutcome::Written { .. });
            let previous = match &outcome {
                AliasSetOutcome::Written { previous } => previous.clone(),
                AliasSetOutcome::Unchanged => None,
            };
            if written {
                // The display history: one new span per written edit, linked
                // to the same work item - the alias table itself is the
                // truth; the span records the change. An idempotent re-set
                // stamps nothing (the table did not move).
                let now = system_now_f64();
                let trace_store = match TraceStore::open(&home) {
                    Ok(store) => store,
                    Err(e) => {
                        return json(
                            500,
                            serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                        )
                    }
                };
                let span = alias_span(&item, &alias, previous.as_deref(), now);
                match trace_store.append(&span) {
                    Ok(_) => json(
                        200,
                        serde_json::json!({"ok": true, "item": key, "alias": alias,
                            "written": true, "span": span.id}),
                    ),
                    Err(e) => json(
                        500,
                        serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                    ),
                }
            } else {
                // Already applied: the current value, no rewrite, no span.
                json(
                    200,
                    serde_json::json!({"ok": true, "item": key, "alias": alias,
                        "written": false}),
                )
            }
        }
        Err(e) => {
            let (error, message) = match &e {
                spiral_store::alias_store::AliasStoreError::Io(message) => {
                    ("alias_store", message.clone())
                }
                spiral_store::alias_store::AliasStoreError::Schema(_) => (
                    "alias_schema",
                    "the alias table is not readable - fix or remove aliases/aliases.json"
                        .to_string(),
                ),
            };
            json(500, serde_json::json!({"error": error, "message": message}))
        }
    }
}

/// POST /api/aliases/clear (issue #1673): remove one item's alias. Body:
/// `{"item"}`. Clearing a missing alias reports `written: false` and
/// rewrites nothing; a cleared alias appends exactly one `alias_cleared`
/// span (the raw identity stays in the store untouched).
fn api_alias_clear(options: &Options, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the aliases endpoint's size cap"}),
        );
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) | Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the alias-clear body must be one JSON object"}),
            )
        }
    };
    let item_text = body
        .get("item")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let Some(item_text) = item_text else {
        return json(
            400,
            serde_json::json!({"error": "bad_item",
                "message": "the alias-clear body must name an item (owner/repo#issue)"}),
        );
    };
    let item = match ItemRef::parse(&item_text) {
        Ok(item) => item,
        Err(e) => {
            return json(
                400,
                serde_json::json!({"error": "bad_item", "message": format!("{item_text}: {e}")}),
            )
        }
    };
    let home = resolve_home(options);
    let store = match AliasStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "alias_store", "message": format!("{e}")}),
            )
        }
    };
    let key = item.to_string();
    match store.clear(&item) {
        Ok(previous) => {
            if let Some(previous_alias) = previous {
                // The display history of the removal: one new span. The
                // removed alias rides in the attrs so a later reader can
                // tell what the item used to be called.
                let now = system_now_f64();
                let trace_store = match TraceStore::open(&home) {
                    Ok(store) => store,
                    Err(e) => {
                        return json(
                            500,
                            serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                        )
                    }
                };
                let span = alias_cleared_span(&item, &previous_alias, now);
                match trace_store.append(&span) {
                    Ok(_) => json(
                        200,
                        serde_json::json!({"ok": true, "item": key, "written": true,
                            "cleared": previous_alias, "span": span.id}),
                    ),
                    Err(e) => json(
                        500,
                        serde_json::json!({"error": "trace_store", "message": format!("{e}")}),
                    ),
                }
            } else {
                json(
                    200,
                    serde_json::json!({"ok": true, "item": key, "written": false}),
                )
            }
        }
        Err(e) => json(
            500,
            serde_json::json!({"error": "alias_store", "message": format!("{e}")}),
        ),
    }
}

/// The pending-replies snapshot handler (issue #1605): returns the list
/// of all pending records with their current state.
fn api_pending_replies_list(pending_replies: &PendingReplies) -> Vec<u8> {
    send(
        200,
        serde_json::json!({"records": pending_replies.snapshot()})
            .to_string()
            .as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The pending-replies submit handler (issue #1605): creates a new
/// pending reply record and returns its id and correlation key.
fn api_pending_submit(pending_replies: &PendingReplies, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the pending-replies endpoint's size cap"}),
        );
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) | Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the pending-reply submit body must be one JSON object"}),
            )
        }
    };
    let target = body
        .get("target")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let Some(target) = target else {
        return json(
            400,
            serde_json::json!({"error": "bad_target",
                "message": "the pending-reply submit body must name a target"}),
        );
    };
    let content = body.get("content").and_then(Value::as_str).unwrap_or("");
    let (id, correlation_key) = pending_replies.submit(&target, content);
    json(
        200,
        serde_json::json!({"ok": true, "id": id, "correlation_key": correlation_key}),
    )
}

/// The pending-replies settle handler (issue #1605): settles a pending
/// record by correlation key when the host confirms the reply.
fn api_pending_settle(pending_replies: &PendingReplies, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the settle endpoint's size cap"}),
        );
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) | Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the settle body must be one JSON object"}),
            )
        }
    };
    let correlation_key = body
        .get("correlation_key")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let Some(correlation_key) = correlation_key else {
        return json(
            400,
            serde_json::json!({"error": "bad_correlation_key",
                "message": "the settle body must name a correlation_key"}),
        );
    };
    let settled = pending_replies.settle(&correlation_key);
    json(200, serde_json::json!({"ok": true, "settled": settled}))
}

/// The pending-replies retry handler (issue #1605): retries a failed
/// record by id, reusing the same record and correlation key.
fn api_pending_retry(pending_replies: &PendingReplies, id: &str, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the retry endpoint's size cap"}),
        );
    }
    match pending_replies.retry(id) {
        Some(correlation_key) => json(
            200,
            serde_json::json!({"ok": true, "id": id, "correlation_key": correlation_key}),
        ),
        None => json(
            404,
            serde_json::json!({"error": "not_found",
                "message": format!("no failed pending-reply record with id '{id}'")}),
        ),
    }
}

/// The typed payload adapters of the operation API (issue #1599): one
/// builder per class, each the same pure payload builder the matching
/// GET route serves, wrapped in the panic guard and the sanitized error
/// taxonomy every api_* handler uses. The registry refuses a class with
/// no adapter - a visible error, never a silent empty result - so the
/// table registers exactly the classes the API names.
fn build_adapter_table(options: &Options) -> AdapterTable {
    let mut table = AdapterTable::new();
    // The view classes all read through the shared work-item view:
    // the queue, the in-flight set, the finished set and the assignment
    // map are the same fold, filtered - the filtering is the pure
    // `spiral_core::operations` vocabulary's business, and the builders
    // here stay the thin I/O the serve layer is allowed to be.
    let view = |states: &'static [&'static ItemState]| {
        let home = options.home.clone();
        Box::new(move |_home: &str| -> Value {
            let payload = match std::panic::catch_unwind(|| workitems_payload(&home)) {
                Ok(p) => p,
                Err(_) => {
                    return serde_json::json!({
                        "items": [],
                        "parse_errors": 0,
                        "error": "RuntimeError: workitems build panicked",
                    })
                }
            };
            let mut payload = payload;
            if let Some(items) = payload.get_mut("items").and_then(Value::as_array_mut) {
                items.retain(|item| {
                    item.get("state")
                        .and_then(Value::as_str)
                        .map(|state| states.iter().any(|wanted| wanted.event_name() == state))
                        .unwrap_or(false)
                });
            }
            payload
        }) as AdapterFn
    };
    table.register(OperationClass::Queue, view(&[&ItemState::Queued]));
    table.register(
        OperationClass::InFlight,
        view(&[
            &ItemState::Planning,
            &ItemState::Building,
            &ItemState::Verifying,
            &ItemState::ReviewPending,
        ]),
    );
    table.register(
        OperationClass::Finished,
        view(&[&ItemState::Merged, &ItemState::Released, &ItemState::Live]),
    );
    table.register(
        OperationClass::AssignmentMap,
        view(&[&ItemState::Seen, &ItemState::Queued]),
    );
    // Scorecards: the same payload GET /api/scorecards serves.
    {
        let home = options.home.clone();
        table.register(
            OperationClass::Scorecards,
            Box::new(move |_home: &str| -> Value {
                match std::panic::catch_unwind(|| scorecards_payload(&home)) {
                    Ok(p) => p,
                    Err(_) => serde_json::json!({
                        "scorecards": [],
                        "error": "RuntimeError: scorecards build panicked",
                    }),
                }
            }) as AdapterFn,
        );
    }
    // Cold scan: the lifecycle payload GET /api/collect serves - every
    // source on disk, read in one pass. This is the class the issue's
    // acceptance criterion exercises: a cold scan that outlives the
    // short read timeout still completes, and the handle retrieves it.
    {
        let opts = options.clone();
        table.register(
            OperationClass::ColdScan,
            Box::new(move |_home: &str| -> Value {
                match std::panic::catch_unwind(|| collect_payload(&opts)) {
                    Ok(p) => p,
                    Err(_) => serde_json::json!({
                        "error": "RuntimeError: collect build panicked",
                    }),
                }
            }) as AdapterFn,
        );
    }
    table
}

/// The operation enqueue handler (issue #1599): the POST body names the
/// class; the answer is the handle - `{id, state, timeout_class_s}` -
/// never the work. An unknown class or a missing adapter is a visible
/// error here, at the edge, not a silent empty result later.
fn api_operations_enqueue(
    operations: &Arc<OperationRegistry>,
    adapters: &Arc<AdapterTable>,
    options: &Options,
    request: &Request,
) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the operations endpoint's size cap"}),
        );
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) | Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the operation enqueue body must be one JSON object"}),
            )
        }
    };
    let class_name = body
        .get("class")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let Some(class_name) = class_name else {
        return json(
            400,
            serde_json::json!({"error": "bad_class",
                "message": "the operation enqueue body must name a class"}),
        );
    };
    let class = match OperationClass::parse(&class_name) {
        Some(class) => class,
        None => {
            return json(
                400,
                serde_json::json!({"error": "unknown_class",
                    "message": format!("no operation class '{class_name}'")}),
            )
        }
    };
    // The adapter gate at the edge: a class without an adapter is
    // refused now, visibly, instead of enqueuing work that can only
    // fail later.
    if let Err(error) = adapters.run(class, &resolve_home(options).to_string_lossy()) {
        // A missing adapter is the only failure this pre-flight can
        // produce (the run's payload is not inspected here); any other
        // error still refuses the enqueue - loudly.
        return match &error {
            OperationError::MissingAdapter { .. } => json(
                400,
                serde_json::json!({"error": error.code(), "message": error.message()}),
            ),
            _ => json(
                500,
                serde_json::json!({"error": error.code(), "message": error.message()}),
            ),
        };
    }
    let now = system_now_f64();
    let id = match operations.enqueue(class, now) {
        Ok(id) => id,
        Err(error) => {
            return json(
                500,
                serde_json::json!({"error": error.code(), "message": error.message()}),
            )
        }
    };
    // The worker thread: the operation runs off the request thread, so
    // a cold scan that outlives the request timeout still completes and
    // the handle retrieves it. The registry is shared; the adapter runs
    // on the worker; every timestamp is injected from the server clock.
    {
        let operations = Arc::clone(operations);
        let adapters = Arc::clone(adapters);
        let home = resolve_home(options);
        let worker_id = id.clone();
        std::thread::spawn(move || {
            if !operations
                .mark_running(&worker_id, system_now_f64())
                .unwrap_or(false)
            {
                return;
            }
            match adapters.run(class, &home.to_string_lossy()) {
                Ok(payload) => {
                    let _ = operations.complete(&worker_id, payload, system_now_f64());
                }
                Err(error) => {
                    let _ = operations.fail(&worker_id, error, system_now_f64());
                }
            }
        });
    }
    json(
        200,
        serde_json::json!({
            "ok": true,
            "id": id,
            "state": OperationState::Queued.as_str(),
            "timeout_class_s": spiral_core::operations::timeout_class_s(class),
        }),
    )
}

/// The operation status handler (issue #1599): the handle poll. The
/// record rides the response - state, timestamps, and the payload or
/// error once the worker settled. An id that names no record is a
/// visible 404, never an empty success.
fn api_operations_status(operations: &Arc<OperationRegistry>, id: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    match operations.get(id) {
        Some(record) => json(200, record.to_json()),
        None => json(
            404,
            serde_json::json!({"error": "not_found",
                "message": format!("no operation record with id '{id}'")}),
        ),
    }
}

/// The operation list handler (issue #1599): every record with its
/// state, in id order.
fn api_operations_list(operations: &Arc<OperationRegistry>) -> Vec<u8> {
    send(
        200,
        serde_json::json!({"operations": operations.snapshot()})
            .to_string()
            .as_bytes(),
        "application/json; charset=utf-8",
    )
}

// ------------------------------------------------- authorization middleware (#124)

// ------------------------------------------------ chat-session API (issue #149)

/// The chat-session routes (issue #149): `GET /api/sessions` (with an
/// optional `?item=` narrowing), `GET /api/sessions/{id}`, and the three
/// conversation writes `POST /api/sessions/open | /turn | /close`. All
/// of them are thin edges over the pure [`spiral_core::chat`] layer:
/// validation reads the store's freshest spans, a success appends
/// exactly one span, and the store's span-id dedupe is the idempotency
/// of every write.
fn session_json_value(session: &spiral_core::chat::ChatSession) -> Value {
    serde_json::to_value(session).unwrap_or(Value::Null)
}

/// Every chat session the store records, newest-first, plus the count of
/// unreadable item traces (the same fail-soft accounting the work-items
/// endpoint keeps). `filter` narrows to one work item (the `?item=`).
fn collect_sessions(
    store: &TraceStore,
    filter: Option<&ItemRef>,
) -> (Vec<spiral_core::chat::ChatSession>, usize) {
    let mut sessions = Vec::new();
    let parse_errors = 0usize;
    // The batch query layer (issue #179): a filtered listing reads its
    // one item through the explicit-identifier fetch, an unfiltered one
    // reads the whole fleet in a single bulk pass - never one store
    // query per item. A store that cannot list has no sessions, exactly
    // as the per-item scan degraded.
    let spans_by_item = match filter {
        Some(want) => store.read_items(std::slice::from_ref(want)).into_spans().0,
        None => store
            .read_all_items()
            .map(|batch| batch.into_spans().0)
            .unwrap_or_default(),
    };
    for spans in spans_by_item.values() {
        sessions.extend(spiral_core::chat::sessions_from_spans(spans));
    }
    // Newest opened session first (ISO timestamps sort), ties by id.
    sessions.sort_by(|a, b| {
        b.opened_ts
            .cmp(&a.opened_ts)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    (sessions, parse_errors)
}

/// `GET /api/sessions` and `GET /api/sessions?item=…`: the session list.
fn api_sessions_list(options: &Options, credential: &RequestCredential, query: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "trace_store", "message": format!("trace store: {e}")}),
            )
        }
    };
    let filter = parse_query(query)
        .iter()
        .find(|(name, _)| name == "item")
        .map(|(_, value)| percent_decode(value))
        .filter(|item| !item.is_empty());
    let filter = match filter {
        Some(text) => match ItemRef::parse(&text) {
            Ok(item) => Some(item),
            Err(e) => {
                return json(
                    400,
                    serde_json::json!({"error": "bad_item", "message": format!("{text}: {e}")}),
                )
            }
        },
        None => None,
    };
    let (sessions, parse_errors) = collect_sessions(&store, filter.as_ref());
    let mut payload = serde_json::Map::new();
    payload.insert(
        "sessions".into(),
        Value::Array(sessions.iter().map(session_json_value).collect()),
    );
    payload.insert("parse_errors".into(), json!(parse_errors));
    let mut value = Value::Object(payload);
    // The field gate rides the caller's credential like /api/workitems.
    gate_provenance(&mut value, credential);
    json(200, value)
}

/// `GET /api/sessions/{id}`: one session's detail (404 without it).
fn api_session_detail(options: &Options, session_id: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let home = resolve_home(options);
    let Some(store) = TraceStore::open(&home).ok() else {
        return json(
            500,
            serde_json::json!({"error": "trace_store", "message": "the trace store would not open"}),
        );
    };
    if let Some(session) = collect_sessions(&store, None)
        .0
        .into_iter()
        .find(|session| session.session_id == session_id)
    {
        return json(
            200,
            serde_json::json!({"session": session_json_value(&session)}),
        );
    }
    json(
        404,
        serde_json::json!({"error": "not_found", "message": format!("no chat session {session_id}")}),
    )
}

// ------------------------------------------------- work-session API (#1646)

/// The work-session routes (issue #1646): `GET /api/work-sessions` (with
/// optional `?repo=` and `?status=` narrows) and `GET
/// /api/work-sessions/{id}`. Both are thin edges over the pure
/// [`spiral_core::work_session`] fold - one session per issue, keyed by
/// the stable `ws-…` id of the issue's identity, grouped by normalized
/// repo identity. Distinct from the chat-session routes above: the names
/// never collide and the data never mixes.
fn work_session_json_value(session: &spiral_core::work_session::WorkSession) -> Value {
    serde_json::to_value(session).unwrap_or(Value::Null)
}

/// Every work session the store records - one per issue that ever had a
/// run, newest first - plus the count of unreadable item traces (the same
/// fail-soft accounting the work-items endpoint keeps). `repo` narrows to
/// one normalized repo identity; `states` narrows to lifecycle badges.
fn collect_work_sessions(
    store: &TraceStoreReader,
    repo: Option<&str>,
    states: &[ItemState],
) -> (Vec<spiral_core::work_session::WorkSession>, usize) {
    // The batch query layer (issue #179): the whole fleet in one bulk
    // pass - never one store query per item.
    let (spans_by_item, parse_errors) = match store.read_all_items() {
        Ok(batch) => batch.into_spans(),
        Err(_) => (Default::default(), 0),
    };
    let sessions =
        spiral_core::work_session::fold_work_sessions_batch(&collect_items(&spans_by_item));
    // The narrows (issue #1646): `?repo=` keeps the sessions of one
    // normalized identity (the fold's own normalization reads it), and
    // `?status=` keeps the sessions of the asked lifecycle badges.
    let sessions: Vec<_> = sessions
        .into_iter()
        .filter(|session| match repo {
            Some(wanted) => session.repo == spiral_core::work_session::normalize_repo(wanted),
            None => true,
        })
        .filter(|session| states.is_empty() || states.contains(&session.state))
        .collect();
    (sessions, parse_errors)
}

/// The `(ItemRef, Vec<Span>)` pairs of a span map, in the map's order -
/// the shape the work-session batch fold reads.
fn collect_items(
    spans_by_item: &std::collections::BTreeMap<ItemRef, Vec<Span>>,
) -> Vec<(ItemRef, Vec<Span>)> {
    spans_by_item
        .iter()
        .map(|(item, spans)| (item.clone(), spans.clone()))
        .collect()
}

/// The `?status=` filter of the work-sessions read (issue #1646): the
/// parsed item states, or an empty vec when the request names none. The
/// words are the fold's own event spellings ([`ItemState::parse_event`]),
/// the same vocabulary `/api/workitems` speaks.
fn parse_work_session_filter(query: &str) -> (Option<String>, Result<Vec<ItemState>, String>) {
    let repo = parse_query(query)
        .iter()
        .find(|(name, _)| name == "repo")
        .map(|(_, value)| percent_decode(value))
        .filter(|repo| !repo.is_empty());
    let mut states: Vec<ItemState> = Vec::new();
    let mut error = Ok(states.clone());
    for (name, value) in parse_query(query) {
        if name != "status" {
            continue;
        }
        for word in percent_decode(&value).split(',') {
            let word = word.trim();
            if word.is_empty() {
                continue;
            }
            match ItemState::parse_event(word) {
                Some(state) => {
                    if !states.contains(&state) {
                        states.push(state);
                    }
                }
                None => {
                    error = Err(format!(
                        "unknown status '{word}' - the accepted spellings are the item-state \
                         names: seen, queued, building, verifying, review_pending, merged, \
                         released, live, closed, answered, failed, parked, rolled_back, \
                         interrupted, partial, blocked, archived"
                    ));
                }
            }
        }
    }
    match error {
        Ok(_) => (repo, Ok(states)),
        Err(message) => (repo, Err(message)),
    }
}

/// `GET /api/work-sessions` and its `?repo=` / `?status=` narrows (issue
/// #1646): the session-centric fleet listing - one session per issue,
/// grouped by repo identity and lifecycle badge, newest first.
fn api_work_sessions_list(
    options: &Options,
    credential: &RequestCredential,
    query: &str,
) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let (repo, states) = parse_work_session_filter(query);
    let states = match states {
        Ok(states) => states,
        Err(message) => {
            return json(
                400,
                serde_json::json!({"error": "bad_status", "message": message}),
            )
        }
    };
    let home = resolve_home(options);
    let reader = TraceStoreReader::open(&home);
    let (sessions, parse_errors) = collect_work_sessions(&reader, repo.as_deref(), &states);
    // The sidebar's grouping: repo sections (pitfall 4 - one normalized
    // identity per repo) and, inside each, the lifecycle badges.
    let groups = spiral_core::work_session::group_sessions(&sessions);
    let repos = spiral_core::work_session::group_sessions_by_repo(&sessions);
    let mut payload = serde_json::Map::new();
    payload.insert(
        "sessions".into(),
        Value::Array(sessions.iter().map(work_session_json_value).collect()),
    );
    payload.insert(
        "groups".into(),
        Value::Array(groups.iter().map(|group| json!({
            "key": group.key,
            "label": group.label,
            "state": group.state.as_name(),
            "count": group.sessions.len(),
            "sessions": group.sessions.iter().map(work_session_json_value).collect::<Vec<_>>(),
        })).collect()),
    );
    payload.insert(
        "repos".into(),
        Value::Array(repos.iter().map(|group| json!({
            "key": group.key,
            "count": group.sessions.len(),
            "sessions": group.sessions.iter().map(work_session_json_value).collect::<Vec<_>>(),
        })).collect()),
    );
    payload.insert("parse_errors".into(), json!(parse_errors));
    let mut value = Value::Object(payload);
    // The field gate rides the caller's credential like /api/workitems.
    gate_provenance(&mut value, credential);
    json(200, value)
}

/// `GET /api/work-sessions/{id}` (issue #1646): one work session's detail
/// the session, its lifecycle group's siblings and its repo group's
/// siblings (404 without it). The id is the stable `ws-…` hash of the
/// issue's identity: a worktree deletion changes nothing, and no session
/// ever carries another's id.
fn api_work_session_detail(options: &Options, session_id: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let home = resolve_home(options);
    let reader = TraceStoreReader::open(&home);
    let (sessions, _) = collect_work_sessions(&reader, None, &[]);
    let Some(found) = sessions.iter().find(|session| session.id == session_id) else {
        return json(
            404,
            serde_json::json!({"error": "not_found", "message": format!("no work session {session_id}")}),
        );
    };
    let groups = spiral_core::work_session::group_sessions(&sessions);
    let repos = spiral_core::work_session::group_sessions_by_repo(&sessions);
    let group = groups
        .iter()
        .find(|group| group.state == found.state)
        .map(|group| {
            json!({
                "key": group.key,
                "label": group.label,
                "count": group.sessions.len(),
            })
        });
    let repo = repos
        .iter()
        .find(|repo| repo.key == found.repo)
        .map(|repo| {
            json!({
                "key": repo.key,
                "count": repo.sessions.len(),
            })
        });
    json(
        200,
        serde_json::json!({
            "session": work_session_json_value(found),
            "group": group,
            "repo": repo,
        }),
    )
}

/// The conversation-route body: exactly one JSON object of the shape the
/// route documents - an oversized body is refused unread, an unparsable
/// one refused before any effect (the review route's precedents).
fn session_body(request: &Request, cap: &str) -> Result<serde_json::Map<String, Value>, Vec<u8>> {
    let refusal = |code: u16, error: &str, message: String| {
        send(
            code,
            serde_json::json!({"error": error, "message": message})
                .to_string()
                .as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return Err(refusal(
            413,
            "body_too_large",
            format!("the request body is over the {cap} endpoint's size cap"),
        ));
    }
    match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(refusal(
            400,
            "bad_body",
            format!("the {cap} body must be one JSON object"),
        )),
    }
}

// --------------------------------------------------------------
// The conversation edges' shared plumbing (issue #176).
//
// Every /api/sessions write route - open (the run's conversation
// starts), turn (progress), close (the conversation completes) and the
// tool-class gate pair, confirm (the gate's placement) and action (the
// gate's consumption) - answers through exactly these five steps: one
// JSON sender, one (code, error, message) shaper, one `session_id`
// field read, one locate-or-404, one append. A fix in one of these
// reaches every edge at once; each route keeps only the fields its
// body uniquely carries and the shape its own span answers with. The
// codes and error names are contract (the dashboard and the contract
// tests read them), so the shared implementations reproduce the
// handlers' answers byte for byte.
// --------------------------------------------------------------

/// One JSON answer of a conversation edge.
fn session_json(code: u16, value: Value) -> Vec<u8> {
    send(
        code,
        value.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// One `(error, message)` shaped answer of a conversation edge.
fn session_refused(code: u16, error: &str, message: String) -> Vec<u8> {
    session_json(
        code,
        serde_json::json!({"error": error, "message": message}),
    )
}

/// The route's `session_id` field read: trimmed, non-empty; the
/// route's `bad_session` refusal otherwise, shaped like every edge's
/// (`the {cap} body must name a session id`).
fn session_id_field(body: &serde_json::Map<String, Value>, cap: &str) -> Result<String, Vec<u8>> {
    let session_id = body
        .get("session_id")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|id| !id.is_empty());
    match session_id {
        Some(id) => Ok(id),
        None => Err(session_refused(
            400,
            "bad_session",
            format!("the {cap} body must name a session id"),
        )),
    }
}

/// The located session's (store, item, spans) triple - the shared
/// locate-or-404 step: whatever edge names an unknown session answers
/// the same shape with the same locate wording.
fn session_located(
    options: &Options,
    session_id: &str,
) -> Result<(TraceStore, ItemRef, Vec<Span>), Vec<u8>> {
    locate_session(options, session_id).ok_or_else(|| {
        session_refused(
            404,
            "not_found",
            format!("no chat session {session_id} on any item's trace"),
        )
    })
}

/// The shared append step: one span into the located item's trace;
/// `false` on the store's span-id duplicate - the 409 each edge maps
/// with its own wording and error name.
fn session_append(store: &TraceStore, span: &Span) -> bool {
    store.append(span).is_ok()
}

/// The `X-Spiral-*`-free conversation edges' clock: now, as the span ts.
/// The nonce is a per-edge counter - distinct session ids for opens that
/// land inside the same clock tick (the store's dedupe and the pure
/// open-gate stay the real idempotency, the nonce only keeps the ids).
static SESSION_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn session_clock() -> (String, String) {
    let now = system_now_f64();
    let ts = lifecycle::iso(Some(now)).unwrap_or_default();
    let nonce = format!(
        "{:x}",
        SESSION_NONCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    (ts, nonce)
}

/// `POST /api/sessions/open` (issue #149): open a post-run chat session
/// on one work item's completed run. Body: `{"item", "parent_run"}`.
/// Validation runs the pure gate ([`spiral_core::chat::open_session`]);
/// a success appends exactly the opening span (whose id *is* the
/// session id, so a replayed open lands on the store's dedupe).
fn api_session_open(options: &Options, request: &Request) -> Vec<u8> {
    let body = match session_body(request, "session open") {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let item_text = body
        .get("item")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let Some(item_text) = item_text else {
        return session_refused(
            400,
            "bad_item",
            "the open body must name an item (owner/repo#issue)".to_string(),
        );
    };
    let item = match ItemRef::parse(&item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            let status = spiral_core::api_error::classify(
                &spiral_core::api_error::from_parse_error(&item_text, &e),
            );
            return session_refused(status.status, status.code, status.message);
        }
    };
    let parent_run = match body.get("parent_run").and_then(Value::as_u64) {
        Some(run) => run,
        None => {
            return session_refused(
                400,
                "bad_run",
                "the open body must name the parent run the session talks about".to_string(),
            )
        }
    };
    let home = resolve_home(options);
    let store = match TraceStore::open(&home) {
        Ok(store) => store,
        Err(e) => {
            return session_refused(500, "trace_store", format!("trace store: {e}"));
        }
    };
    let trace = store.read_item(&item);
    let (ts, nonce) = session_clock();
    match spiral_core::chat::open_session(&trace.spans, &item, parent_run, &ts, &nonce, "spiral") {
        Ok(opened) => {
            if session_append(&store, &opened.span) {
                session_json(
                    200,
                    serde_json::json!({"ok": true, "session": session_json_value(&opened.session)}),
                )
            } else {
                session_refused(
                    409,
                    "duplicate_session",
                    "the opening span was already recorded".to_string(),
                )
            }
        }
        Err(e) => {
            let (code, error) = match &e {
                spiral_core::chat::OpenError::ParentRunUnknown { .. } => (404, "unknown_run"),
                spiral_core::chat::OpenError::RunInFlight { .. } => (409, "run_in_flight"),
                spiral_core::chat::OpenError::Duplicate { .. } => (409, "duplicate_session"),
            };
            session_refused(code, error, e.to_string())
        }
    }
}

/// `POST /api/sessions/turn` (issue #149): append one conversational
/// exchange to an open session. Body: `{"session_id", "role", "text"}`.
fn api_session_turn(options: &Options, request: &Request) -> Vec<u8> {
    let body = match session_body(request, "session turn") {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let session_id = match session_id_field(&body, "turn") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let role = match body
        .get("role")
        .and_then(Value::as_str)
        .and_then(spiral_core::chat::TurnRole::parse)
    {
        Some(role) => role,
        None => {
            return session_refused(
                400,
                "bad_role",
                "the turn role must be one of user | agent".to_string(),
            )
        }
    };
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if text.trim().is_empty() {
        return session_refused(
            400,
            "bad_text",
            "the turn text must not be empty".to_string(),
        );
    }
    let (store, item, spans) = match session_located(options, &session_id) {
        Ok(triple) => triple,
        Err(resp) => return resp,
    };
    let (ts, _) = session_clock();
    let span = match spiral_core::chat::append_turn(&spans, &session_id, role, &text, &ts, "spiral")
    {
        Ok(span) => span,
        Err(spiral_core::chat::SessionError::UnknownSession(_)) => {
            return session_refused(404, "not_found", format!("no chat session {session_id}"))
        }
        Err(spiral_core::chat::SessionError::Closed(_)) => {
            return session_refused(
                409,
                "session_closed",
                format!("session {session_id} is closed - no turn reaches a closed session"),
            )
        }
    };
    if session_append(&store, &span) {
        session_json(
            200,
            serde_json::json!({"ok": true, "item": item.to_string(), "span": span.id}),
        )
    } else {
        session_refused(
            409,
            "duplicate_turn",
            "the turn was already recorded - the store's span-id dedupe holds".to_string(),
        )
    }
}

/// `POST /api/sessions/close` (issue #149): close an open session - the
/// tombstone span. Body: `{"session_id", "reason"}` (an empty reason is
/// allowed; the gate refuses unknown and already-closed sessions).
fn api_session_close(options: &Options, request: &Request) -> Vec<u8> {
    let body = match session_body(request, "session close") {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let session_id = match session_id_field(&body, "close") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let (store, item, spans) = match session_located(options, &session_id) {
        Ok(triple) => triple,
        Err(resp) => return resp,
    };
    let (ts, _) = session_clock();
    let span = match spiral_core::chat::close_session(&spans, &session_id, &reason, &ts, "spiral") {
        Ok(span) => span,
        Err(spiral_core::chat::SessionError::UnknownSession(_)) => {
            return session_refused(404, "not_found", format!("no chat session {session_id}"))
        }
        Err(spiral_core::chat::SessionError::Closed(_)) => {
            return session_refused(
                409,
                "session_closed",
                format!("session {session_id} is closed - the first close stands"),
            )
        }
    };
    if session_append(&store, &span) {
        session_json(
            200,
            serde_json::json!({"ok": true, "item": item.to_string(), "span": span.id}),
        )
    } else {
        session_refused(
            409,
            "duplicate_close",
            "the close was already recorded - the first close stands".to_string(),
        )
    }
}

/// The pure gate's refusal mapped onto the API's (code, error, message)
/// shape: the codes the conversation edges already answer, plus the
/// gate's own `confirmation_required` (403 would read as an
/// authorization failure - the caller is authorized, the *action* is
/// not yet confirmed, a 409 of the conversation's state).
fn action_error_parts(e: &spiral_core::action_class::ActionError) -> (u16, &'static str, String) {
    use spiral_core::action_class::ActionError;
    match e {
        ActionError::UnknownSession(_) => (404, "not_found", e.to_string()),
        ActionError::Closed(_) => (409, "session_closed", e.to_string()),
        ActionError::UnknownTool(_) => (400, "unknown_tool", e.to_string()),
        ActionError::NotConfirmable(_) => (400, "not_confirmable", e.to_string()),
        ActionError::ConfirmationRequired { .. } => (409, "confirmation_required", e.to_string()),
        ActionError::Conflicting { .. } => (409, "conflicting_request", e.to_string()),
    }
}

/// `POST /api/sessions/confirm` (issue #255): place one confirmation
/// gate inside a session - the human's yes to one tool's class. Body:
/// `{"session_id", "tool", "ttl_seconds"?}`; the ttl defaults to the
/// policy's [`spiral_core::action_class::GATE_TTL_SECONDS`] and clamps
/// to 1..=86400. The gate is single-use (the dispatch records the token
/// it consumed) and it expires (a held answer releases, never
/// deadlocks the session against its class).
fn api_session_confirm(options: &Options, request: &Request) -> Vec<u8> {
    let body = match session_body(request, "session confirm") {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let session_id = match session_id_field(&body, "confirm") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let Some(tool) = body
        .get("tool")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|tool| !tool.is_empty())
    else {
        return session_refused(
            400,
            "bad_tool",
            "the confirm body must name a tool".to_string(),
        );
    };
    let ttl = body
        .get("ttl_seconds")
        .and_then(Value::as_i64)
        .unwrap_or(spiral_core::action_class::GATE_TTL_SECONDS)
        .clamp(1, 86_400);
    let (store, item, spans) = match session_located(options, &session_id) {
        Ok(triple) => triple,
        Err(resp) => return resp,
    };
    // Now and now + ttl from one instant, and the per-edge nonce (the
    // open edge's convention): distinct ids for confirmations that
    // land inside the same clock tick.
    let now_f = system_now_f64();
    let now = lifecycle::iso(Some(now_f)).unwrap_or_default();
    let expires = lifecycle::iso(Some(now_f + ttl as f64)).unwrap_or_default();
    let nonce = format!(
        "{:x}",
        SESSION_NONCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let span = match spiral_core::action_class::confirm_action(
        &spans,
        &session_id,
        &tool,
        &now,
        &nonce,
        &expires,
        "spiral",
    ) {
        Ok(span) => span,
        Err(e) => {
            let (code, error, message) = action_error_parts(&e);
            return session_refused(code, error, message);
        }
    };
    let class = span.attrs.get("class").cloned();
    let token = span.attrs.get("token").cloned();
    if session_append(&store, &span) {
        session_json(
            200,
            serde_json::json!({
                "ok": true,
                "item": item.to_string(),
                "span": span.id,
                "gate": {
                    "tool": tool,
                    "class": class,
                    "token": token,
                    "expires_at": expires,
                },
            }),
        )
    } else {
        session_refused(
            409,
            "duplicate_confirmation",
            "the confirmation was already recorded - the first gate stands".to_string(),
        )
    }
}

/// `POST /api/sessions/action` (issue #255): request one action inside
/// a session. Body: `{"session_id", "tool", "request_id", "claimed"?,
/// "payload"?}`. The pure gate classifies the tool (the claimed class
/// is only ever a floor), demands a live confirmation for `propose`
/// and `execute`, and - on acceptance - appends the receipt span; the
/// same (`session_id`, `request_id`) with the same payload hash
/// replays the original receipt, with a different hash it is a
/// conflicting reuse, refused.
fn api_session_action(options: &Options, request: &Request) -> Vec<u8> {
    let body = match session_body(request, "session action") {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let session_id = match session_id_field(&body, "action") {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let Some(tool) = body
        .get("tool")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|tool| !tool.is_empty())
    else {
        return session_refused(
            400,
            "bad_tool",
            "the action body must name a tool".to_string(),
        );
    };
    let Some(request_id) = body
        .get("request_id")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|id| !id.is_empty())
    else {
        return session_refused(
            400,
            "bad_request_id",
            "the action body must carry the request's idempotency id".to_string(),
        );
    };
    // A spelled claimed class must parse: a typo'd class is a bad
    // request, never a silent reclassification.
    let claimed_text = body.get("claimed").and_then(Value::as_str);
    let claimed = claimed_text.and_then(spiral_core::action_class::ActionClass::parse);
    if claimed_text.is_some() && claimed.is_none() {
        return session_refused(
            400,
            "bad_class",
            "the claimed class must be one of read_only | propose | execute".to_string(),
        );
    }
    let payload = body.get("payload").cloned();
    let (store, item, spans) = match session_located(options, &session_id) {
        Ok(triple) => triple,
        Err(resp) => return resp,
    };
    let (ts, _) = session_clock();
    let action = spiral_core::action_class::ActionRequest {
        session_id: &session_id,
        tool: &tool,
        request_id: &request_id,
        claimed,
        payload: payload.as_ref(),
    };
    match spiral_core::action_class::dispatch_action(&spans, &action, &ts, "spiral") {
        Ok(spiral_core::action_class::Dispatched::Span(span)) => {
            let class = span.attrs.get("class").cloned();
            if session_append(&store, &span) {
                session_json(
                    200,
                    serde_json::json!({
                        "ok": true,
                        "replayed": false,
                        "item": item.to_string(),
                        "span": span.id,
                        "class": class,
                        "request_id": request_id,
                    }),
                )
            } else {
                session_refused(
                    409,
                    "duplicate_receipt",
                    "the receipt was already recorded - the first dispatch stands".to_string(),
                )
            }
        }
        Ok(spiral_core::action_class::Dispatched::Replayed { span }) => {
            let id = span.id.clone();
            let class = span.attrs.get("class").cloned();
            session_json(
                200,
                serde_json::json!({
                    "ok": true,
                    "replayed": true,
                    "item": item.to_string(),
                    "span": id,
                    "class": class,
                    "request_id": request_id,
                }),
            )
        }
        Err(e) => {
            let (code, error, message) = action_error_parts(&e);
            session_refused(code, error, message)
        }
    }
}

/// The conversation writes' shared read: find the chat session's item by
/// scanning the store, and hand back the (store, item, spans) triple the
/// pure gate reads. `None` when no item's trace records the session.
fn locate_session(options: &Options, session_id: &str) -> Option<(TraceStore, ItemRef, Vec<Span>)> {
    let home = resolve_home(options);
    let store = TraceStore::open(&home).ok()?;
    let items = store.list_items().ok()?;
    for item in items {
        let trace = store.read_item(&item);
        if spiral_core::chat::session_from_spans(&trace.spans, session_id).is_some() {
            return Some((store, item, trace.spans));
        }
    }
    None
}

// ------------------------------------------- per-task chat API (#187)

/// What one chat record did on both edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recorded {
    /// Fresh on the log and the trace.
    Appended,
    /// The log already held the entry id: nothing written.
    Duplicate,
}

/// The per-task chat edges (issue #187): the log store, the timeline
/// mirror and the state artifact's CAS, built once per request. The
/// handlers parse their bodies and call in.
struct TaskChatApi {
    chat: ChatStore,
    trace: TraceStore,
    item: ItemRef,
}

impl TaskChatApi {
    fn open(options: &Options, item: &ItemRef) -> Result<TaskChatApi, Value> {
        let home = resolve_home(options);
        let chat = ChatStore::open(&home)
            .map_err(|e| serde_json::json!({"error": "chat_store", "message": format!("{e}")}))?;
        let trace = TraceStore::open(&home)
            .map_err(|e| serde_json::json!({"error": "trace_store", "message": format!("{e}")}))?;
        Ok(TaskChatApi {
            chat,
            trace,
            item: item.clone(),
        })
    }

    /// The item's trace spans - the latest read every binding check and
    /// observation takes.
    fn spans(&self) -> Vec<Span> {
        self.trace.read_item(&self.item).spans
    }

    /// Record one entry on both edges: the log (deduplicated by entry
    /// id) and the item's trace (one `chat_message` span with the
    /// fold's chat write barrier - the conversation rides the timeline
    /// beside the run spans and never moves the work item it talks
    /// about; the span id derives from the entry id, so a re-recorded
    /// entry folds once).
    fn record(&self, entry: &ChatEntry) -> Result<Recorded, Value> {
        let status = self
            .chat
            .append(&self.item, entry)
            .map_err(|e| serde_json::json!({"error": "chat_store", "message": format!("{e}")}))?;
        self.trace
            .append(&self.timeline_span(entry))
            .map_err(|e| serde_json::json!({"error": "trace_store", "message": format!("{e}")}))?;
        Ok(match status {
            AppendStatus::Appended => Recorded::Appended,
            AppendStatus::Duplicate => Recorded::Duplicate,
        })
    }

    /// The timeline span of one chat entry.
    fn timeline_span(&self, entry: &ChatEntry) -> Span {
        let mut attrs = serde_json::Map::new();
        if let Some(request_id) = &entry.request_id {
            attrs.insert(ATTR_REQUEST_ID.into(), serde_json::json!(request_id));
        }
        if let Some(class) = &entry.class {
            attrs.insert(ATTR_CLASS.into(), serde_json::json!(class));
        }
        if let Some(run) = entry.run {
            attrs.insert(ATTR_BOUND_RUN.into(), serde_json::json!(run));
        }
        if let Some(question_id) = &entry.question_id {
            attrs.insert("question_id".into(), serde_json::json!(question_id));
        }
        if let Some(status) = &entry.status {
            attrs.insert("status".into(), serde_json::json!(status));
        }
        message_span(
            "spiral",
            &self.item,
            &entry.id,
            &entry.ts,
            &entry.author,
            entry.identity.as_deref(),
            &entry.kind,
            Some(&entry.text),
            attrs,
        )
    }

    /// One optimistic-concurrency mutation of the chat state (issue
    /// #187, pitfall 3): apply against the fresh version, write it
    /// under its expected version, and on a conflict retry once after
    /// the reload; the second conflict is the caller's 409 - the
    /// stale writer never silently wins.
    fn cas<F>(&self, mut apply: F) -> Result<u64, ChatStoreError>
    where
        F: FnMut(&mut ChatState),
    {
        let mut stale = None;
        for _ in 0..2 {
            let mut state = self.chat.load_state(&self.item)?;
            let expected = state.version;
            apply(&mut state);
            match self.chat.write_state(&self.item, expected, &state) {
                Ok(version) => return Ok(version),
                Err(e @ ChatStoreError::Conflict { .. }) => stale = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(stale.unwrap_or_else(|| ChatStoreError::Io("the chat state never settled".into())))
    }
}

/// One typed ledger transition's log entry (issue #187): the shape the
/// request/confirm/execute edges record, every field in place.
#[allow(clippy::too_many_arguments)]
fn lifecycle_entry(
    item_key: &str,
    entry_id: &str,
    kind: &str,
    author: &str,
    text: &str,
    ts: &str,
    request_id: Option<&str>,
    class: Option<&LifecycleClass>,
    status: Option<&RequestStatus>,
    run: Option<u64>,
) -> ChatEntry {
    ChatEntry {
        kind: kind.to_string(),
        request_id: request_id.map(|id| id.to_string()),
        class: class.map(|class| class.as_str().to_string()),
        status: status.map(|status| status.as_str().to_string()),
        run,
        ..ChatEntry::message(entry_id, item_key, author, None, text, ts)
    }
}

/// The HTTP body pair of a chat-store error: a state conflict is the
/// caller's 409 (pitfall 3), every other store failure a 500.
fn chat_http_error(error: ChatStoreError) -> (u16, Value) {
    match error {
        ChatStoreError::Conflict { .. } => (409, chat_error_value(&error)),
        _ => (500, chat_error_value(&error)),
    }
}

/// The replay body of an already-final request: the recorded status,
/// never a re-execution (the duplicate verdict is idempotent).
fn replay_status(record: &spiral_core::task_chat::LifecycleRecord) -> (u16, Value) {
    let code = match record.status {
        RequestStatus::Pending | RequestStatus::Confirmed => 202,
        RequestStatus::Executed | RequestStatus::Denied => 200,
    };
    (
        code,
        serde_json::json!({"ok": true, "request_id": record.request_id,
            "class": record.class.as_str(), "status": record.status.as_str(),
            "duplicate": true}),
    )
}

/// The JSON shape of one chat-store error.
fn chat_error_value(error: &ChatStoreError) -> Value {
    serde_json::json!({"error": error.code(), "message": error.to_string()})
}

/// The JSON shape of one ledger record (the API's `ledger` array).
fn chat_record_value(record: &spiral_core::task_chat::LifecycleRecord) -> Value {
    serde_json::json!({
        "request_id": record.request_id,
        "action": record.action,
        "payload_sha": record.payload_sha,
        "class": record.class.as_str(),
        "run": record.run,
        "status": record.status.as_str(),
        "created_ts": record.created_ts,
    })
}

/// The JSON shape of one chat entry (the API's `entries` array).
fn chat_entry_value(entry: &ChatEntry) -> Value {
    let mut value = serde_json::json!({
        "id": entry.id,
        "kind": entry.kind,
        "author": entry.author,
        "text": entry.text,
        "ts": entry.ts,
    });
    let object = value.as_object_mut().expect("an object");
    for (key, field) in [
        ("identity", &entry.identity),
        ("request_id", &entry.request_id),
        ("class", &entry.class),
        ("status", &entry.status),
        ("question_id", &entry.question_id),
    ] {
        if let Some(field) = field {
            object.insert(key.to_string(), serde_json::json!(field));
        }
    }
    if let Some(run) = entry.run {
        object.insert("run".into(), serde_json::json!(run));
    }
    value
}

/// The JSON shape of one pending question (the API's `questions` array).
fn chat_question_value(question: &PendingQuestion) -> Value {
    serde_json::json!({
        "question_id": question.question_id,
        "prompt": question.prompt,
        "asked_ts": question.asked_ts,
        "expires_at": question.expires_at,
        "run": question.run,
        "fallback": question.fallback,
    })
}

/// The per-task chat read (issue #187): `GET /api/items/{item}/chat` -
/// the work item's conversation log (file order) plus its lifecycle
/// state (the request ledger and the held questions). The read runs
/// the expiry pass first, so a GET after an expiry shows the released
/// holds and the `question_expired` system entries, never a stale hold.
fn api_task_chat_get(options: &Options, item_text: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let api = match TaskChatApi::open(options, &item) {
        Ok(api) => api,
        Err(value) => return json(500, value),
    };
    if let Err(e) = api.chat.sync(&item, system_now_f64()) {
        return json(500, chat_error_value(&e));
    }
    let entries = match api.chat.read(&item) {
        Ok(entries) => entries,
        Err(e) => {
            return json(
                500,
                serde_json::json!({"error": "chat_store", "message": e.to_string()}),
            )
        }
    };
    let state = match api.chat.load_state(&item) {
        Ok(state) => state,
        Err(e) => return json(500, chat_error_value(&e)),
    };
    let ledger = state
        .ledger
        .values()
        .map(chat_record_value)
        .collect::<Vec<_>>();
    json(
        200,
        serde_json::json!({
            "item": item.to_string(),
            "entries": entries.iter().map(chat_entry_value).collect::<Vec<_>>(),
            "state": {
                "version": state.version,
                "ledger": ledger,
                "questions": state.questions.iter().map(chat_question_value).collect::<Vec<_>>(),
            },
        }),
    )
}

/// The per-task chat write (issue #187): `POST /api/items/{item}/chat` -
/// one work item's conversation edge. The body's shape picks the edge:
///
/// - `{"text"}` - a plain conversational message; recorded in the log
///   and mirrored on the item's trace timeline (a `chat_message` span
///   with the fold's chat write barrier - it never moves the item).
/// - a **typed lifecycle request** - whenever the body names
///   `request_id` or `action` explicitly, or the text's first word is
///   a known action verb. Classified at intake into a
///   [`LifecycleClass`] (`observe` < `mutate` < `run_command`),
///   content-addressed: the full payload's hash is the request id's
///   fingerprint, a resend of the same id + payload is the duplicate
///   verdict (idempotent, never re-executed) and the same id with a
///   different payload is a conflict, 409. An observation executes at
///   once; a mutation or a run command answers `202
///   needs_confirmation` and waits for the confirm edge. A run
///   command binds one run at intake - a terminal run (live action)
///   or an in-flight one (resubmission) is a 409 - and the same rule
///   revalidates against the latest spans at execution time; the
///   enqueue-time check never stands alone.
/// - `{"confirm_request_id", "approve"}` - the confirm edge: approve
///   executes (a park appends the fold's real `parked` span - a
///   confirmed chat action **is** a state move; a re-queue appends
///   `retry_initiated`; the other run commands and mutations record
///   their executed timeline span, the run under `bound_run`), deny
///   records the refusal. Idempotent: an already-final request
///   replays its recorded status, never re-executes.
/// - `{"ask": {"prompt", "expires_in_s", "run", "fallback"}}` - the
///   bot's question: holds one pending answer until answered or, past
///   expiry, released by the store's expiry pass (the run resumes in
///   the recorded fallback; a born-expired question releases on the
///   next sync).
/// - `{"question_id", "answer"}` - the answer edge: releases the
///   hold, records the answer.
///
/// Every mutation of the thread's state names the artifact version it
/// was cut against; a stale writer is refused (`chat_state_conflict`,
/// 409) and retried once after the fresh reload (pitfall 3).
///
/// Responses: 200 recorded/executed, 202 needs_confirmation, 400 bad
/// shape, 404 unknown reference, 409 conflict / refused binding, 413
/// oversized body, 500 the store failed.
fn api_task_chat_post(options: &Options, item_text: &str, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the chat endpoint's size cap"}),
        );
    }
    let body = match serde_json::from_slice::<Value>(&request.body) {
        Ok(Value::Object(map)) => map,
        Ok(_) | Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the chat body must be one JSON object"}),
            )
        }
    };
    let item = match ItemRef::parse(item_text) {
        Ok(item) => item,
        // issue #282: the classification layer maps a malformed
        // reference to the not-found class - never a bogus 500.
        Err(e) => {
            return classified_error_response(&spiral_core::api_error::from_parse_error(
                item_text, &e,
            ))
        }
    };
    let item_key = item.to_string();
    let api = match TaskChatApi::open(options, &item) {
        Ok(api) => api,
        Err(value) => return json(500, value),
    };
    let now = system_now_f64();
    // The expiry pass rides every write edge too: a born-expired or
    // stale hold releases before the new entry observes it, and the
    // log records each release (`question_expired`) - the fallback
    // resumes, never a deadlock (pitfall 4).
    if let Err(e) = api.chat.sync(&item, now) {
        return json(500, chat_error_value(&e));
    }
    let (ts, nonce) = session_clock();
    let author = body
        .get("author")
        .and_then(Value::as_str)
        .map(|text| text.trim().chars().take(200).collect::<String>())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "human".to_string());
    let identity = body
        .get("identity")
        .and_then(Value::as_str)
        .map(|text| text.trim().chars().take(200).collect::<String>())
        .filter(|text| !text.is_empty());

    // ------------------------------------------------------- question ask
    if let Some(ask) = body.get("ask") {
        let Some(prompt) = ask
            .get("prompt")
            .and_then(Value::as_str)
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
        else {
            return json(
                400,
                serde_json::json!({"error": "bad_ask",
                    "message": "the ask must carry a non-empty prompt"}),
            );
        };
        let expires_in_s = ask
            .get("expires_in_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let run = ask.get("run").and_then(Value::as_u64);
        let fallback = ask
            .get("fallback")
            .and_then(Value::as_str)
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "continue".to_string());
        let question_id = message_entry_id(&item_key, "spiral", "question", &prompt, &ts, &nonce);
        let question = PendingQuestion {
            question_id: question_id.clone(),
            prompt: prompt.clone(),
            asked_ts: ts.clone(),
            expires_at: now + expires_in_s,
            run,
            fallback: fallback.clone(),
        };
        // The log entry rides first (the log is the conversation's
        // truth), the hold follows; on a store error the re-send lands
        // on the same entry id (Duplicate) and re-applies the hold -
        // deterministic either way.
        let entry = ChatEntry {
            kind: "question".to_string(),
            question_id: Some(question_id.clone()),
            run,
            ..ChatEntry::message(
                &question_id,
                &item_key,
                spiral_core::chat::SOURCE,
                None,
                &prompt,
                &ts,
            )
        };
        if let Err(value) = api.record(&entry) {
            return json(500, value);
        }
        let held = question.clone();
        if let Err(e) = api.cas(move |state| state.questions.push(held.clone())) {
            return json(
                409,
                serde_json::json!({"error": "chat_state_conflict",
                    "message": e.to_string()}),
            );
        }
        return json(
            200,
            serde_json::json!({"ok": true, "item": item_key,
                "question_id": question_id, "expires_at": question.expires_at,
                "fallback": fallback, "run": run}),
        );
    }

    // ---------------------------------------------------- question answer
    if let Some(answer) = body.get("answer").and_then(Value::as_str) {
        let Some(question_id) = body
            .get("question_id")
            .and_then(Value::as_str)
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
        else {
            return json(
                400,
                serde_json::json!({"error": "bad_answer",
                    "message": "the answer must name the question it answers"}),
            );
        };
        let state = match api.chat.load_state(&item) {
            Ok(state) => state,
            Err(e) => return json(500, chat_error_value(&e)),
        };
        if !state
            .questions
            .iter()
            .any(|question| question.question_id == question_id)
        {
            return json(
                404,
                serde_json::json!({"error": "unknown_question",
                    "message": format!("no pending question {question_id}")}),
            );
        }
        let answer = answer.trim().to_string();
        let entry_id = message_entry_id(&item_key, &author, "answer", &answer, &ts, &nonce);
        let entry = ChatEntry {
            kind: "answer".to_string(),
            question_id: Some(question_id.clone()),
            ..ChatEntry::message(
                &entry_id,
                &item_key,
                &author,
                identity.as_deref(),
                &answer,
                &ts,
            )
        };
        let held = question_id.clone();
        if let Err(e) = api.cas(move |state| {
            state
                .questions
                .retain(|question| question.question_id != held)
        }) {
            return json(409, chat_error_value(&e));
        }
        if let Err(value) = api.record(&entry) {
            return json(500, value);
        }
        return json(
            200,
            serde_json::json!({"ok": true, "item": item_key,
                "question_id": question_id, "answer": answer}),
        );
    }

    // --------------------------------------------------------- confirm edge
    if let Some(request_id) = body
        .get("confirm_request_id")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
    {
        let approve = match body.get("approve") {
            Some(Value::Bool(approve)) => *approve,
            _ => {
                return json(
                    400,
                    serde_json::json!({"error": "bad_approve",
                        "message": "the confirm body must carry an explicit \"approve\" boolean"}),
                )
            }
        };
        return match confirm_request(
            &api,
            &request_id,
            approve,
            &author,
            identity.as_deref(),
            now,
        ) {
            Ok(value) => json(200, value),
            Err((code, value)) => json(code, value),
        };
    }

    // ------------------------------------------------ message / new request
    let Some(text) = body
        .get("text")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
    else {
        return json(
            400,
            serde_json::json!({"error": "bad_text",
                "message": "the chat body must carry a non-empty \"text\" (or ask, answer, confirm)"}),
        );
    };
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let named_request_id = body
        .get("request_id")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    // A body names a typed request when it carries `request_id` or
    // `action` explicitly, or when the text's first word is a known
    // action verb. A plain conversational message just records.
    let typed = named_request_id.is_some()
        || action.is_some()
        || spiral_core::task_chat::names_action(&text);
    if !typed {
        let entry_id = message_entry_id(&item_key, &author, "message", &text, &ts, &nonce);
        let entry = ChatEntry::message(
            &entry_id,
            &item_key,
            &author,
            identity.as_deref(),
            &text,
            &ts,
        );
        return match api.record(&entry) {
            Ok(Recorded::Appended) => json(
                200,
                serde_json::json!({"ok": true, "item": item_key, "entry_id": entry_id}),
            ),
            Ok(Recorded::Duplicate) => json(
                200,
                serde_json::json!({"ok": true, "item": item_key, "entry_id": entry_id,
                    "duplicate": true}),
            ),
            Err(value) => json(500, value),
        };
    }
    // The typed request: classify at intake, bind (a run command),
    // ledger under CAS, policy-route.
    let action_text = action.unwrap_or_else(|| text.clone());
    let request_id = named_request_id.unwrap_or_else(|| {
        derived_request_id(
            &item_key,
            &serde_json::json!({"action": action_text, "text": text}),
        )
    });
    let class = classify_action(&action_text);
    // The bound run: the body's explicit `run` field, else the run
    // number the action text targets ("cancel run 7").
    let run = body
        .get("run")
        .and_then(Value::as_u64)
        .or_else(|| spiral_core::task_chat::target_run(&action_text));
    // The intake binding (pitfall 5's first leg): a run-affecting
    // command names one run, and the named run must sit at the right
    // lifecycle point. The refusal is a conflict, and nothing is
    // recorded - an unbinding request never enters the ledger.
    if class == LifecycleClass::RunCommand {
        let mode = binding_mode(&action_verb(&action_text).unwrap_or_default());
        if let Err(refusal) = bind(&api.spans(), run, mode) {
            return json(
                409,
                serde_json::json!({"error": refusal.code(), "message": refusal.to_string()}),
            );
        }
    }
    // The ledger intake (pitfall 2): the payload hash decides between
    // a new request, a duplicate (idempotent, never re-executed) and
    // a same-id different-payload conflict. The CAS retries once; a
    // surviving conflict is the 409 the caller retries from.
    let payload = serde_json::json!({"action": action_text, "text": text, "run": run});
    let mut verdict: Option<Intake> = None;
    if let Err(e) = api.cas(|state| {
        let intake = intake_request(
            &mut state.ledger,
            &request_id,
            &action_text,
            Some(&payload),
            run,
            &ts,
        );
        verdict = Some(intake);
    }) {
        return json(400, chat_error_value(&e));
    }
    let intake = verdict.expect("the intake closure ran against the artifact's every version");
    let record = match intake {
        Intake::Conflict {
            recorded_sha,
            payload_sha,
        } => {
            return json(
                409,
                serde_json::json!({"error": "request_conflict",
                    "message": format!(
                        "request {request_id} already carries a different payload \
                         ({recorded_sha} != {payload_sha})"),
                }),
            );
        }
        Intake::Duplicate(record) => {
            let (code, value) = replay_status(&record);
            return json(code, value);
        }
        Intake::New(record) => record,
    };
    // The policy route: an observation executes at once; a mutation
    // and a run command wait for the confirm edge.
    let policy = Policy::default();
    if policy.needs_confirmation(record.class) {
        let entry = lifecycle_entry(
            &item_key,
            &request_entry_id(&request_id, "requested"),
            "request",
            &author,
            &action_text,
            &ts,
            Some(&request_id),
            Some(&record.class),
            Some(&RequestStatus::Pending),
            run,
        );
        if let Err(value) = api.record(&entry) {
            return json(500, value);
        }
        return json(
            202,
            serde_json::json!({"ok": true, "item": item_key, "request_id": request_id,
                "class": record.class.as_str(), "status": "needs_confirmation",
                "run": run}),
        );
    }
    // An observation: the deterministic read-only reply, the ledger to
    // Executed, the executed entry on the log and the timeline.
    let entry = lifecycle_entry(
        &item_key,
        &request_entry_id(&request_id, "executed"),
        "executed",
        &author,
        &spiral_core::task_chat::observe_reply(&api.spans()),
        &ts,
        Some(&request_id),
        Some(&record.class),
        Some(&RequestStatus::Executed),
        run,
    );
    if let Err(e) = api.cas(|state| {
        if let Some(record) = state.ledger.get_mut(&request_id) {
            record.status = RequestStatus::Executed;
        }
    }) {
        return json(400, chat_error_value(&e));
    }
    if let Err(value) = api.record(&entry) {
        return json(500, value);
    }
    json(
        200,
        serde_json::json!({"ok": true, "item": item_key, "request_id": request_id,
            "class": record.class.as_str(), "status": "executed",
            "reply": entry.text}),
    )
}

/// The confirm edge (issue #187): approve executes the recorded action
/// (a live action or resubmission after the execution-time
/// revalidation against the latest spans), deny records the refusal.
/// Idempotent: an already-final request replays its recorded status,
/// never re-executes.
fn confirm_request(
    api: &TaskChatApi,
    request_id: &str,
    approve: bool,
    approver: &str,
    identity: Option<&str>,
    now: f64,
) -> Result<Value, (u16, Value)> {
    let item = &api.item;
    let item_key = item.to_string();
    let (ts, _) = session_clock();
    let state = api
        .chat
        .load_state(item)
        .map_err(|e| (500, chat_error_value(&e)))?;
    let Some(record) = state.ledger.get(request_id).cloned() else {
        return Err((
            404,
            serde_json::json!({"error": "unknown_request",
                "message": format!("no request {request_id} in this thread's ledger")}),
        ));
    };
    // An already-final request replays; the verdict never changes.
    if matches!(
        record.status,
        RequestStatus::Executed | RequestStatus::Denied
    ) {
        let (_, value) = replay_status(&record);
        return Ok(value);
    }
    Ok(if !approve {
        // The denial is a record, not an execution: the ledger to
        // Denied, the confirmation entry on the log and the timeline.
        let denied = request_id.to_string();
        api.cas(move |state| {
            if let Some(record) = state.ledger.get_mut(&denied) {
                record.status = RequestStatus::Denied;
            }
        })
        .map_err(chat_http_error)?;
        let entry = ChatEntry {
            request_id: Some(request_id.to_string()),
            class: Some(record.class.as_str().to_string()),
            status: Some(RequestStatus::Denied.as_str().to_string()),
            ..ChatEntry::message(
                &request_entry_id(request_id, "denied"),
                &item_key,
                approver,
                identity,
                "denied",
                &ts,
            )
        };
        api.record(&entry).map_err(|value| (500, value))?;
        serde_json::json!({"ok": true, "item": item_key, "request_id": request_id,
            "status": "denied"})
    } else {
        // The execution: the effective class is the recorded one only
        // ever raised (pitfall 1), the run command revalidates its
        // binding against the latest spans (pitfall 5), the run
        // commands that move state append the fold's real kinds.
        let action_text = record.action.clone();
        let verb = action_verb(&action_text).unwrap_or_default();
        let class = raise_class(record.class, &action_text);
        let run = record.run;
        if class == LifecycleClass::RunCommand {
            let Some(run) = run else {
                return Err((
                    409,
                    serde_json::json!({"error": "binding_missing_run",
                        "message": "the run-affecting command names no run to act on"}),
                ));
            };
            let mode = binding_mode(&verb);
            if let Err(refusal) = revalidate(&api.spans(), &RunBinding { run }, mode) {
                // The refusal is a recorded system note (the request
                // stays pending - the run may still be alive), and the
                // answer is the conflict the caller re-checks from.
                let entry = lifecycle_entry(
                    &item_key,
                    &request_entry_id(request_id, "refused"),
                    "system",
                    approver,
                    &refusal.to_string(),
                    &ts,
                    Some(request_id),
                    Some(&class),
                    Some(&RequestStatus::Pending),
                    Some(run),
                );
                let _ = api.record(&entry);
                return Err((
                    409,
                    serde_json::json!({"error": refusal.code(),
                        "message": refusal.to_string(), "request_id": request_id}),
                ));
            }
        }
        // The confirmatory step: the ledger to Confirmed for the
        // record (the execution follows in this same edge - a crash
        // between the two replays, the status gates it).
        let confirmed = request_id.to_string();
        api.cas(move |state| {
            if let Some(record) = state.ledger.get_mut(&confirmed) {
                record.status = RequestStatus::Confirmed;
            }
        })
        .map_err(chat_http_error)?;
        // The fold's real transition spans: a confirmed park is a
        // state move (a `parked` span - never carrying the chat
        // barrier), a re-queue is a `retry_initiated`; the other
        // run commands and the mutations have no fold move - the
        // executed entry + its barrier span record them.
        if class == LifecycleClass::RunCommand {
            if let Some(run) = run {
                let span_ts =
                    spiral_core::lifecycle::iso(Some(now)).unwrap_or_else(|| now.to_string());
                let fold_kind = match verb.as_str() {
                    "park" => Some(("parked", serde_json::Map::new())),
                    "retry" | "rerun" | "restart" | "requeue" => Some((
                        spiral_core::retry::RETRY_KIND,
                        serde_json::json!({
                            spiral_core::retry::OF_RUN_ATTR: run,
                        })
                        .as_object()
                        .cloned()
                        .expect("an object"),
                    )),
                    _ => None,
                };
                if let Some((kind, mut fold_attrs)) = fold_kind {
                    fold_attrs.insert(ATTR_REQUEST_ID.into(), serde_json::json!(request_id));
                    fold_attrs.insert(ATTR_BOUND_RUN.into(), serde_json::json!(run));
                    fold_attrs.insert("via".into(), serde_json::json!("chat"));
                    let span = Span::new(
                        span_id(
                            "spiral",
                            &format!("chat-command:{item_key}:{request_id}:{kind}"),
                        ),
                        span_ts,
                        Some(item.clone()),
                        None,
                        Stage::Run,
                        kind,
                        spiral_core::chat::SOURCE,
                        "unknown",
                        fold_attrs,
                    );
                    api.trace.append(&span).map_err(|e| {
                        (
                            500,
                            serde_json::json!({"error": "trace_store",
                            "message": format!("{e}")}),
                        )
                    })?;
                }
            }
        }
        // The executed record: the ledger to Executed, the entry on
        // the log and the timeline (this one always carries the chat
        // barrier - it is the conversation's record of the action).
        let executed = request_id.to_string();
        api.cas(move |state| {
            if let Some(record) = state.ledger.get_mut(&executed) {
                record.status = RequestStatus::Executed;
            }
        })
        .map_err(chat_http_error)?;
        let reply = if class == LifecycleClass::Observe {
            observe_reply(&api.spans())
        } else {
            format!("{verb}: executed")
        };
        let entry = ChatEntry {
            request_id: Some(request_id.to_string()),
            class: Some(class.as_str().to_string()),
            status: Some(RequestStatus::Executed.as_str().to_string()),
            run,
            ..ChatEntry::message(
                &request_entry_id(request_id, "executed"),
                &item_key,
                approver,
                identity,
                &reply,
                &ts,
            )
        };
        api.record(&entry).map_err(|value| (500, value))?;
        serde_json::json!({"ok": true, "item": item_key, "request_id": request_id,
            "class": class.as_str(), "status": "executed", "run": run,
            "reply": reply})
    })
}

// --------------------------------------------- desktop-control API (#1695)

/// The span kind the server appends when an open-folder request is
/// accepted (issue #1695): the request landed, the delivery status
/// rides its `status` attr. The kind is open (ADR-0001 D4); the state
/// fold does not map it (a desktop request never changes an item's
/// state), and the scorecard does not count it (it is not an outcome).
pub const DESKTOP_OPEN_REQUESTED: &str = "desktop_open_requested";

/// The span kind the server appends when a host reports the result of
/// a delivered command (issue #1695): the delivery status rides its
/// `status` attr (`delivered` or `host_error`).
pub const DESKTOP_OPEN_DELIVERED: &str = "desktop_open_delivered";

/// The `attrs` key carrying the delivery status on both span kinds
/// (issue #1695): `delivered`, `host_error`, `no-host`.
const DESKTOP_STATUS_ATTR: &str = "status";

/// The `attrs` key carrying the folder path on the requested span
/// (issue #1695).
const DESKTOP_PATH_ATTR: &str = "path";

/// The `attrs` key carrying the command id linking a request span to
/// its delivery span (issue #1695).
const DESKTOP_COMMAND_ATTR: &str = "command_id";

/// The `attrs` key carrying the host id on the delivered span
/// (issue #1695).
const DESKTOP_HOST_ATTR: &str = "host";

/// The POST /api/desktop/register route (issue #1695): a desktop host
/// announces itself (id, optional name) and heartbeats by re-posting.
/// The registry answers 200 with the live-host count so the host can
/// tell whether it is the first registration or a heartbeat.
fn api_desktop_register(
    _options: &Options,
    registry: &DesktopRegistry,
    request: &Request,
) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the desktop endpoint's size cap"}),
        );
    }
    let body: Value = match serde_json::from_slice(&request.body) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the register body must be a JSON object"}),
            )
        }
        Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the register body is not JSON"}),
            )
        }
    };
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(|id| id.trim().chars().take(120).collect::<String>());
    let Some(id) = id else {
        return json(
            400,
            serde_json::json!({"error": "bad_body",
                "message": "the register body must name a non-empty host id"}),
        );
    };
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .chars()
        .take(200)
        .collect::<String>();
    let now = system_now_f64();
    registry.register(&id, &name, now);
    let live = registry.live_hosts(now).len();
    json(
        200,
        serde_json::json!({"ok": true, "id": id, "live_hosts": live}),
    )
}

/// The POST /api/desktop/open-folder route (issue #1695): validate the
/// path against the known Spiral directories, record the request span,
/// queue the command, and report the delivery status - `delivered`
/// when a live host can take it, `no-host` when none is registered.
/// The request never "succeeds" in the background (the issue's
/// pitfall): a `no-host` answer is `ok: false` and no command is
/// queued.
fn api_desktop_open_folder(
    options: &Options,
    registry: &DesktopRegistry,
    request: &Request,
) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the desktop endpoint's size cap"}),
        );
    }
    let body: Value = match serde_json::from_slice(&request.body) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the open-folder body must be a JSON object"}),
            )
        }
        Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the open-folder body is not JSON"}),
            )
        }
    };
    let path = body
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty())
        .map(|path| path.trim().to_string());
    let Some(path) = path else {
        return json(
            400,
            serde_json::json!({"error": "bad_body",
                "message": "the open-folder body must name a non-empty path"}),
        );
    };
    let item = body
        .get("item")
        .and_then(Value::as_str)
        .filter(|item| !item.trim().is_empty())
        .map(|item| item.trim().to_string());
    // Path validation: the folder must exist and live under a known
    // Spiral directory (the trace store's traces/, the run logs'
    // logs/runs/, or a repo's wt/ worktree dirs). Anything else is
    // refused with 400 - the server never asks a desktop to open an
    // arbitrary path.
    let canonical = match canonicalize_known(&path, options) {
        Ok(canonical) => canonical,
        Err(reason) => {
            return json(
                400,
                serde_json::json!({"error": "path_refused",
                    "message": reason}),
            )
        }
    };
    let now = system_now_f64();
    let live = registry.live_hosts(now);
    let command_id = span_id("desktop", &format!("{path}|{now}"));
    // Record the request span before the delivery decision: a request
    // that lands is on the record whether or not a host takes it.
    let _ = append_desktop_span(
        options,
        DESKTOP_OPEN_REQUESTED,
        item.as_deref(),
        &command_id,
        &canonical,
        live_status(&live),
        now,
    );
    if live.is_empty() {
        // The pitfall made explicit: no host, no delivery, and the
        // answer says so. No command is queued - a request that can
        // never be delivered is refused, not silently dropped.
        return json(
            200,
            serde_json::json!({"ok": false, "status": "no-host",
                "command_id": command_id, "path": canonical}),
        );
    }
    let command = DesktopCommand {
        id: command_id.clone(),
        path: canonical.clone(),
        operator: String::new(),
        item: item.clone(),
        queued_at: now,
        claimed: false,
    };
    registry.enqueue(command);
    json(
        200,
        serde_json::json!({"ok": true, "status": "delivered",
            "command_id": command_id, "path": canonical}),
    )
}

/// The GET /api/desktop/commands route (issue #1695): a polling host
/// heartbeats by claiming its command. The answer is one command (or
/// an empty list when none is pending) plus the live-host count.
fn api_desktop_commands(_options: &Options, registry: &DesktopRegistry) -> Vec<u8> {
    let now = system_now_f64();
    // The poll itself is the heartbeat: re-stamp every host's liveness
    // so a host that polls keeps its slot without re-registering.
    registry.heartbeat_all(now);
    let (commands, dropped) = registry.claim_for_poll(now);
    let payload = serde_json::json!({
        "ok": true,
        "commands": commands.iter().map(|command| serde_json::json!({
            "id": command.id,
            "path": command.path,
            "item": command.item,
        })).collect::<Vec<_>>(),
        "dropped": dropped,
        "live_hosts": registry.live_hosts(now).len(),
    });
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The GET /api/desktop route (issue #1561): the isolated-desktop
/// provider's state - the backend's name, the startup detection
/// verbatim (the structured [`UnsupportedReason`] when the host is
/// unsupported), the factory's budgets, the used and ceiling disk, and
/// the live handles with their runs. The distinct sibling of the
/// desktop-control channel's poll at `/api/desktop/commands`.
fn api_desktop_state(_options: &Options, manager: &Arc<crate::desktop::DesktopManager>) -> Vec<u8> {
    let handles = manager.handles();
    let payload = serde_json::json!({
        "ok": true,
        "backend": manager.backend_name(),
        "support": manager.support(),
        "budgets": {
            "max_desktops": manager.budgets().max_desktops,
            "disk_ceiling_bytes": manager.budgets().disk_ceiling_bytes,
            "boot_deadline_seconds": manager.budgets().boot_deadline_seconds,
        },
        "used_disk_bytes": manager.used_disk(),
        "running": manager.running(),
        "handles": handles.iter().map(|handle| serde_json::json!({
            "id": handle.id,
            "workspace_id": handle.workspace_id,
            "run": handle.run,
            "disk_bytes": handle.disk_bytes,
        })).collect::<Vec<_>>(),
    });
    send(
        200,
        payload.to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// The POST /api/desktop/result route (issue #1695): a host reports
/// the outcome of one claimed command. The delivery span records
/// `delivered` (the host opened the folder) or `host_error` (the host
/// refused). Unknown command ids are answered 409 - the command was
/// already finished or expired.
fn api_desktop_result(options: &Options, registry: &DesktopRegistry, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if request.too_large {
        return json(
            413,
            serde_json::json!({"error": "body_too_large",
                "message": "the request body is over the desktop endpoint's size cap"}),
        );
    }
    let body: Value = match serde_json::from_slice(&request.body) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the result body must be a JSON object"}),
            )
        }
        Err(_) => {
            return json(
                400,
                serde_json::json!({"error": "bad_body",
                    "message": "the result body is not JSON"}),
            )
        }
    };
    let command_id = body
        .get("command_id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(|id| id.trim().to_string());
    let Some(command_id) = command_id else {
        return json(
            400,
            serde_json::json!({"error": "bad_body",
                "message": "the result body must name a non-empty command_id"}),
        );
    };
    let status = body
        .get("status")
        .and_then(Value::as_str)
        .filter(|status| *status == "delivered" || *status == "host_error")
        .map(|status| status.to_string());
    let Some(status) = status else {
        return json(
            400,
            serde_json::json!({"error": "bad_body",
                "message": "the result body must name status delivered or host_error"}),
        );
    };
    let host = body
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .chars()
        .take(200)
        .collect::<String>();
    // The delivery span: the command's fate on the record, on the
    // item's trace when the request named one. The command is taken
    // from the queue first so the span carries its item. A report for
    // a command the server no longer knows (already finished or
    // expired) is a conflict - the request span already holds that
    // verdict, so no orphan delivery span is written for it.
    let now = system_now_f64();
    let Some(dropped) = registry.finish_known(&command_id) else {
        return json(
            409,
            serde_json::json!({"error": "unknown_command",
                "message": "the command is not pending (already finished or expired)"}),
        );
    };
    let _ = append_desktop_span_result(
        options,
        &command_id,
        dropped.item.as_deref(),
        &status,
        &host,
        now,
    );
    json(
        200,
        serde_json::json!({"ok": true, "command_id": command_id, "status": status}),
    )
}

/// The delivery status of a live-host list (issue #1695): `delivered`
/// when at least one host can take the command, `no-host` when none.
fn live_status(live: &[DesktopHost]) -> &'static str {
    if live.is_empty() {
        "no-host"
    } else {
        "delivered"
    }
}

/// Append one desktop span (issue #1695) to the store. Best-effort:
/// the span records the request; a refused append must not fail the
/// route that asked for it (the host's delivery is what matters).
fn append_desktop_span(
    options: &Options,
    kind: &str,
    item: Option<&str>,
    command_id: &str,
    path: &str,
    status: &str,
    now: f64,
) -> Result<(), String> {
    let home = resolve_home(options);
    let store = TraceStore::open(&home).map_err(|e| format!("trace store: {e}"))?;
    let item_ref = match item {
        Some(text) => Some(ItemRef::parse(text).map_err(|e| e.to_string())?),
        None => None,
    };
    let mut attrs = serde_json::Map::new();
    attrs.insert(DESKTOP_COMMAND_ATTR.into(), serde_json::json!(command_id));
    attrs.insert(DESKTOP_PATH_ATTR.into(), serde_json::json!(path));
    attrs.insert(DESKTOP_STATUS_ATTR.into(), serde_json::json!(status));
    let id = span_id("desktop", &format!("{kind}|{command_id}"));
    let span = Span::new(
        id,
        lifecycle::iso(Some(now)).unwrap_or_else(|| format!("{now}")),
        item_ref,
        None,
        Stage::Run,
        kind,
        "desktop",
        "spiral/serve",
        attrs,
    );
    store
        .append(&span)
        .map(|_| ())
        .map_err(|e| format!("append: {e}"))
}

/// Append the delivery span (issue #1695): the command's fate, keyed
/// by the command id so the request and delivery spans of one command
/// are adjacent in the store. The command's item (when it had one)
/// carries the span onto the item's trace; without one it lands in
/// the fleet file.
fn append_desktop_span_result(
    options: &Options,
    command_id: &str,
    item: Option<&str>,
    status: &str,
    host: &str,
    now: f64,
) -> Result<(), String> {
    let home = resolve_home(options);
    let store = TraceStore::open(&home).map_err(|e| format!("trace store: {e}"))?;
    let item_ref = match item {
        Some(text) => Some(ItemRef::parse(text).map_err(|e| e.to_string())?),
        None => None,
    };
    let mut attrs = serde_json::Map::new();
    attrs.insert(DESKTOP_COMMAND_ATTR.into(), serde_json::json!(command_id));
    attrs.insert(DESKTOP_STATUS_ATTR.into(), serde_json::json!(status));
    if !host.is_empty() {
        attrs.insert(DESKTOP_HOST_ATTR.into(), serde_json::json!(host));
    }
    let id = span_id(
        "desktop",
        &format!("{}|{}", DESKTOP_OPEN_DELIVERED, command_id),
    );
    let span = Span::new(
        id,
        lifecycle::iso(Some(now)).unwrap_or_else(|| format!("{now}")),
        item_ref,
        None,
        Stage::Run,
        DESKTOP_OPEN_DELIVERED,
        "desktop",
        "spiral/serve",
        attrs,
    );
    store
        .append(&span)
        .map(|_| ())
        .map_err(|e| format!("append: {e}"))
}

/// The known-directory check (issue #1695): canonicalize the requested
/// path (it must exist) and verify it lives under one of the Spiral
/// directories the server knows:
///
/// - `<home>/traces` and `<home>/logs` - the trace store and run logs
///   under the store home (`$SPIRAL_HOME`, `--home`);
/// - each repo's `wt/` worktree directory - the builder's checkouts
///   named in `<home>/local.toml`'s `[repos]`.
///
/// The repo roots themselves are **not** allowed: only the worktree
/// dirs under them. `Err` carries the refusal reason for the route's
/// 400 message.
fn canonicalize_known(path: &str, options: &Options) -> Result<String, String> {
    let requested = std::path::Path::new(path);
    let canonical = requested
        .canonicalize()
        .map_err(|_| format!("the path {path} does not exist or cannot be read"))?;
    let home = resolve_home(options);
    let mut roots: Vec<std::path::PathBuf> = vec![home.join("traces"), home.join("logs")];
    // The repo worktree dirs out of local.toml (issue #41's runner
    // home): every configured repo's `wt/` directory.
    if let Ok(text) = std::fs::read_to_string(home.join("local.toml")) {
        if let Some(runner) = spiral_core::runner::runner_home_config(&text) {
            for checkout in runner.repos.values() {
                if !checkout.trim().is_empty() {
                    roots.push(std::path::Path::new(checkout).join("wt"));
                }
            }
        }
    }
    for root in &roots {
        let Ok(canonical_root) = root.canonicalize() else {
            continue;
        };
        if canonical.starts_with(&canonical_root) {
            return Ok(canonical.to_string_lossy().into_owned());
        }
    }
    Err(format!(
        "the path {path} is not under a known Spiral directory \
         (traces, logs, or a repo's wt/ worktree dirs)"
    ))
}

// ------------------------------------------------- authorization middleware (#124)

/// The default credential of a request that presents no credential at
/// all: the loopback dashboard's own console (`/` and its browser
/// fetches carry no headers). Loopback-only binding stays the network
/// boundary (issue #124 keeps it); presenting any `X-Spiral-*` header
/// drops this default and makes the presented scopes govern instead.
pub const DASHBOARD_CREDENTIAL_ID: &str = "dashboard";
/// The loopback console's scopes: every read of the shipped dashboard
/// plus its retry button, the real-time stream, the provenance fields
/// the work-item cards render, and the API contract's manifest
/// (issue #292).
pub const DASHBOARD_SCOPES: [&str; 63] = [
    "read:lifecycle",
    "read:client",
    "read:workitems",
    "read:scorecards",
    "read:experiments",
    "read:metrics",
    "read:stage_history",
    "read:hooks",
    "read:runs",
    "write:runs",
    "read:stream",
    "read:provenance",
    // The review gate's console (issue #129): the dashboard lists the
    // review rounds and records the reviewer's decision.
    "read:reviews",
    "write:reviews",
    // The merge-gate tripwire's console (issue #235): the dashboard
    // reads the committed rules, the warnings and the recorded holds.
    "read:merge_gate",
    // The triggers console (issue #131): the dashboard lists the rules
    // and manages them (create, patch, delete).
    "read:triggers",
    "write:triggers",
    // The post-run chat console (issue #149): the dashboard lists the
    // sessions and drives the conversation's open/turn/close writes.
    "read:sessions",
    "write:sessions",
    // The batch orchestration console (issue #264): the dashboard
    // submits batches and polls their status / JSONL export.
    "read:batch",
    "write:batch",
    // The pipeline control plane (issue #206): the dashboard lists,
    // stores, removes and observes the iterative pipeline definitions.
    "read:pipelines",
    "write:pipelines",
    // The scheduling console (issue #242): the dashboard reads the
    // fleet scheduler's configuration and the current plan preview.
    "read:scheduling",
    // The DORA metrics console (issue #239): the dashboard reads the
    // per-repository weekly delivery metrics for its fleet panel.
    "read:dora",
    // Token usage and cost per agent (issue #5127): a read off the traces.
    "read:usage",
    // The hourly cap forecast (issue #5008) and stream alerts (#5240).
    "read:forecast",
    "read:alerts",
    // Skill invocations per run (issue #5233): a read off the traces.
    "read:skills",
    // The integrations console (issue #209): the dashboard reads the
    // observability catalog and the fan-out's per-destination delivery
    // health.
    "read:integrations",
    // The action catalog's snapshot (issue #207): the dashboard reads
    // what the runner may dispatch - a static, read-only table.
    "read:actions",
    // The model-source switch's console (issue #199): the dashboard
    // previews a switch (read) and drives its confirm/rollback writes.
    // The routes gate on the canonical flag independently of scopes.
    "read:switch",
    "write:switch",
    // The per-task chat console (issue #187): the dashboard reads one
    // work item's conversation and posts to it - messages, typed
    // lifecycle requests and their confirmations.
    "read:chat",
    "write:chat",
    // The stage-action console (issue #188): the dashboard's stage
    // verbs move items through the catalog's guarded move and merge.
    "write:stage",
    // The user-state console (issue #297): the dashboard's identity
    // reads and writes its persisted key-value preferences.
    "read:user_state",
    "write:user_state",
    // The attention-event log (issue #298): the notifications record
    // the watcher writes and the operator reads.
    "read:notifications",
    // The API contract's console (issue #292): the dashboard reads the
    // capability manifest and drives the schema handshake.
    "read:manifest",
    // The factory spec lifecycle's console (issue #299): the dashboard
    // lists the installed specs and their outcome streams, and the
    // lifecycle's operations run through the factory write resource.
    "read:factory",
    "write:factory",
    // The model provider discovery console (issue #352): the dashboard
    // reads the provider-status view - reachability, model count and
    // last probe time - over the factory.toml provider list.
    "read:providers",
    // The readiness probe (issue #362): the console's health widget
    // reads the trace store's readiness; the route is permission-mapped
    // (not ungated) so the route-matrix test keeps one source of truth.
    "read:health",
    // The worktree graph reader (issue #1775): the commit graph of one
    // work item's worktree, read-only and bounded.
    "read:graph",
    // The worktree diff reader (issue #1567): one work item's
    // auto-refreshing diff (git diff HEAD + freshness stamp), read-only
    // and bounded - the desktop tab's and the JSON contract's source.
    "read:diff",
    // The environment-eligibility reader (issue #1699): the assignment
    // map's evaluation records and fallback decisions of one work item,
    // read-only - the trace's eligibility half, served as JSON.
    "read:eligibility",
    // The live branch of a work item's worktree (issue #4687).
    "read:branch",
    // The desktop-control channel (issue #1695): the dashboard console
    // hosts the registry and the open-folder requests; the poll reads
    // the queued commands.
    "read:desktop",
    "write:desktop",
    // The display-alias console (issue #1673): the dashboard lists,
    // sets and clears the per-repository display aliases of work items.
    "read:aliases",
    "write:aliases",
    // The automations panel's read (issue #1650): the dashboard lists
    // the `automation/` store's declared automations with their live
    // state, and the editor's YAML document travels the factory write
    // resource (no automations write route of its own).
    "read:automations",
    // The work-session console (issue #1646): the dashboard's
    // session-centric fleet list - sessions grouped by repo identity,
    // independent of the worktrees they ran in.
    "read:work_sessions",
    // The pending-replies console (issue #1605): the dashboard submits
    // queued replies, folds the host's confirmation by correlation key,
    // and retries a timed-out reply by id.
    "read:pending_replies",
    "write:pending_replies",
    // The operation handles (issue #1599): the dashboard enqueues scan
    // and view operations and polls their status by handle.
    "read:operations",
    "write:operations",
    // The outbox console (issue #1594): the dashboard lists the owner
    // notification outbox state and its delivery history.
    "read:outbox",
    // The unread activity feed and its read marks (issue #5049).
    "read:inbox",
    "write:inbox",
    // The agents' checkpoint questions and their answers (issue #4982).
    "read:questions",
    "write:questions",
];

/// The credential a request's headers present (issue #124): scope
/// headers (`X-Spiral-Scopes`, repeatable - all occurrences merged),
/// an optional registry key (`X-Spiral-Key`) whose stored scopes and
/// resource allow-list apply, and an optional allow-list override of
/// its own (`X-Spiral-Resources`, repeatable - used when the key's
/// allow-list is empty).
pub struct RequestCredential {
    /// The credential's id (registry id, `header` presentation, or the
    /// loopback console).
    pub id: String,
    /// The effective scope set (merged, first-appearance order).
    pub scopes: Vec<String>,
    /// The effective resource allow-list; empty = unrestricted.
    pub resources: Vec<String>,
    /// The request presented no credential of its own (the console
    /// default applies).
    pub anonymous: bool,
}

/// One route's permission (issue #124): the action/resource pair its
/// scope must cover, the item it names (item-scoped route), whether
/// the route is the WebSocket stream upgrade, and whether the route's
/// payload carries the gated fields in unstrippable form (the raw
/// trace download) - such a route additionally requires
/// [`FIELD_SCOPE`].
pub struct RoutePermission {
    pub action: &'static str,
    pub resource: &'static str,
    pub item: Option<String>,
    pub stream: bool,
    pub field_scope: bool,
}

/// The permission of an API route (issue #124) - the audit's one table
/// every route class shares. `None` for the un-routed methods (501) and
/// paths (404). The item segment is percent-decoded here: the same text
/// checks and dispatches.
pub fn route_permission(method: &str, path: &str, query: &str) -> Option<RoutePermission> {
    let resource_route = |resource: &'static str| {
        Some(RoutePermission {
            action: "read",
            resource,
            item: None,
            stream: false,
            field_scope: false,
        })
    };
    match (method, path) {
        ("GET", "/api/lifecycle") => resource_route("lifecycle"),
        ("GET", "/api/running_agents") => resource_route("lifecycle"), // issue #1709: same data, one fold
        ("GET", "/api/client") => resource_route("client"), // issue #1644: the bundled client state
        ("GET", "/api/workitems") => resource_route("workitems"),
        ("GET", "/api/scorecards") => resource_route("scorecards"),
        ("GET", "/api/experiments") => resource_route("experiments"),
        ("GET", "/api/metrics") => resource_route("metrics"),
        // The readiness probe (issue #362) is infrastructure, like the
        // static pages' and the metrics scrape's ungated reads - but it
        // is permission-mapped anyway so the route-matrix test keeps
        // one source of truth: a scoped credential sees it, and an
        // unconfigured dashboard (no token) serves it ungated as usual.
        ("GET", "/api/health") => resource_route("health"),
        ("GET", "/api/stage_history") => resource_route("stage_history"),
        ("GET", "/api/hooks") => resource_route("hooks"),
        ("GET", "/api/approvals") | ("GET", "/api/gates") => resource_route("runs"), // issue #3370
        ("GET", "/api/run-registry") | ("GET", "/api/runs/registry") => resource_route("runs"), // issue #3370        ("GET", "/api/memory") => resource_route("memory"), // issue #342
        ("GET", "/api/memory/search") => resource_route("memory"), // issue #5220
        ("GET", "/api/actions") => resource_route("actions"), // issue #207        ("GET", "/api/triggers") => resource_route("triggers"), // issue #131
        // The automations panel's read (issue #1650): the `automation/`
        // store's declared automations with their live state.
        ("GET", "/api/automations") => resource_route("automations"),
        ("GET", "/api/reviews") => resource_route("reviews"), // issue #129
        // The factory spec lifecycle's reads (issue #299): the
        // installed specs and the outcome streams.
        ("GET", "/api/factory/specs") => resource_route("factory"),
        ("GET", "/api/factory/outcomes") => resource_route("factory"),
        // The capability manifest (issue #292): the read that names
        // what this build speaks, and - at its POST twin - the
        // handshake that negotiates the common ground.
        ("GET", "/api/manifest") => resource_route("manifest"),
        ("GET", "/api/merge_gate") => resource_route("merge_gate"), // issue #235
        ("GET", "/api/scheduling") => resource_route("scheduling"), // issue #242
        // The model provider discovery's read (issue #352): the
        // dashboard's provider-status view - reachability, model count
        // and last probe time for every factory.toml provider.
        ("GET", "/api/providers") => resource_route("providers"),
        ("GET", "/api/dora") => resource_route("dora"), // issue #239
        ("GET", "/api/usage") => resource_route("usage"), // issue #5127
        ("GET", "/api/forecast") => resource_route("forecast"), // issue #5008
        ("GET", "/api/alerts") => resource_route("alerts"), // issue #5240
        ("GET", "/api/skills") => resource_route("skills"), // issue #5233
        ("GET", "/api/integrations") => resource_route("integrations"), // issue #209
        ("GET", "/api/sessions") => resource_route("sessions"), // issue #149
        // The work-session list (issue #1646): the session-centric fleet
        // view - one session per issue, grouped by normalized repo
        // identity, independent of worktrees. Distinct from the chat
        // session routes above.
        ("GET", "/api/work-sessions") => resource_route("work_sessions"),
        ("GET", "/api/batch") => resource_route("batch"), // issue #264
        ("GET", "/api/pipelines") => resource_route("pipelines"), // issue #206
        // The user-state store (issue #297): one identity's persisted
        // map, read whole (an `?ns=` filter narrows the answer, never
        // the credential).
        ("GET", "/api/user_state") => resource_route("user_state"), // issue #297
        // The attention-event log (issue #298): the watcher's record,
        // newest first (?limit= names the tail's length).
        ("GET", "/api/notifications") => resource_route("notifications"), // issue #298
        // The unread activity feed and its badge count (issue #5049).
        ("GET", "/api/inbox") => resource_route("inbox"),
        // The agents' checkpoint questions and their archive (#4982).
        ("GET", "/api/questions") => resource_route("questions"),
        // The desktop-control channel's poll (issue #1695): a read of
        // the queued commands.
        ("GET", "/api/desktop/commands") => resource_route("desktop"),
        // The isolated-desktop provider's state (issue #1561): the
        // startup detection, the budgets and the live handles.
        ("GET", "/api/desktop") => resource_route("desktop"),
        ("GET", "/api/outbox") => resource_route("outbox"), // issue #1594
        // The activity list and its search (issue #5183): `?item=`
        // narrows the answer and its permission to one work item.
        ("GET", "/api/activity") => Some(RoutePermission {
            action: "read",
            resource: "workitems",
            item: query_text(query, "item"),
            stream: false,
            field_scope: false,
        }),
        // The stream upgrade: `?item=` narrows the subscription (and
        // its permission) to one work item, no query streams the board.
        ("GET", "/api/stream") => {
            let item = parse_query(query)
                .iter()
                .find(|(name, _)| name == "item")
                .map(|(_, value)| value.clone())
                .filter(|item| !item.is_empty())
                .map(|item| percent_decode(&item));
            Some(RoutePermission {
                action: "read",
                resource: "stream",
                item,
                stream: true,
                field_scope: false,
            })
        }
        _ => {
            if method == "POST" {
                // The schema handshake (issue #292): the manifest
                // exchange performs no write - the read scope governs
                // the POST, exactly like its GET twin.
                if path == "/api/manifest" {
                    return Some(RoutePermission {
                        action: "read",
                        resource: "manifest",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The user-state upsert (issue #297): one write
                // resource, item-less (the body names the namespace
                // and key).
                if path == "/api/user_state" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "user_state",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // A person's answer to a checkpoint (issue #4982).
                if path == "/api/questions/answer" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "questions",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The inbox's read marks (issue #5049).
                if path == "/api/inbox/read" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "inbox",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The trigger rules' CRUD (issue #131): one write
                // resource, item-less (the body names the rule id).
                if path == "/api/triggers"
                    || path == "/api/triggers/update"
                    || path == "/api/triggers/delete"
                {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "triggers",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // Approval gate decisions and run stop/confirm-stop writes
                // (issue #3370): item-less route, body names the item.
                if matches!(
                    path,
                    "/api/approvals/decision"
                        | "/api/approvals/decide"
                        | "/api/gates/decision"
                        | "/api/runs/confirm-stop"
                        | "/api/confirm-stop"
                        | "/api/runs/stop/confirm"
                        | "/api/runs/stop"
                        | "/api/runs/stop/ack"
                ) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The review decision route (issue #129): one write
                // resource, item-less (the body names the item).
                // Issue #362: the corrupted-item delete (issue #334) is
                // the same resource the corrupted-items read names -
                // one diagnostic resource's write.
                if path == "/api/corrupted_items/delete" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "corrupted_items",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // Issue #362: the error-slot clear/reset (issue #334) is
                // the same resource the error-slots read names - one
                // diagnostic resource's write.
                if path == "/api/error_slots/clear" || path == "/api/error_slots/reset" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "error_slots",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                if path == "/api/reviews" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "reviews",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The factory spec lifecycle's write routes (issue
                // #299): one write resource, item-less (the body names
                // the spec and the operation).
                if path == "/api/factory/specs" || path == "/api/factory/outcomes" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "factory",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The pull-request import (issue #196): one write
                // resource, item-less (the body names the target repo
                // and the owning line). A POST with `dry_run: true`
                // plans only, but the route is the import's write
                // resource either way.
                if path == "/api/pr_import" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "pr_import",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The chat-session conversation writes (issues #149,
                // #255): one write resource, item-less (the body names
                // the session id) - the open/turn/close of the
                // conversation and the confirm/action gate edges.
                if path == "/api/sessions/open"
                    || path == "/api/sessions/turn"
                    || path == "/api/sessions/close"
                    || path == "/api/sessions/confirm"
                    || path == "/api/sessions/action"
                {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "sessions",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The credential-session mint/revoke (issue #296): the
                // sessions write resource - the bearer gate runs
                // first, and the endpoints answer only the master.
                if path == "/api/auth/sessions" || path == "/api/auth/sessions/revoke" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "sessions",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The batch submission write (issue #264): one write
                // resource, item-less (the body names the batch).
                if path == "/api/batch" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "batch",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The pipeline control plane's writes (issue #206): one
                // write resource, item-less (the body names the
                // definition).
                if path == "/api/pipelines" || path == "/api/pipelines/delete" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "pipelines",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The model-source switch's routes (issue #199): the
                // preview is a read (it plans and writes nothing - the
                // zero-write contract), the confirm and the rollback
                // are the two writes. The canonical flag gates all
                // three at dispatch, independently of scopes.
                if path == "/api/switch/preview" {
                    return Some(RoutePermission {
                        action: "read",
                        resource: "switch",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                if path == "/api/switch/confirm" || path == "/api/switch/rollback" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "switch",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The stage-action route (issue #188): one write
                // resource, item-less (the body names the item and the
                // caller's run); the merge rides the same check, and
                // only the guarded one is reachable here.
                if path == "/api/stage_action" || path == "/api/mcp" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "stage",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The alias routes (issue #1673): one write resource,
                // item-less - the body names the item (the same shape
                // as the review and trigger routes).
                if path == "/api/aliases" || path == "/api/aliases/clear" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "aliases",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // Putting a work item away (issue #5190): the same
                // write resource the archive names.
                if let Some(item) = agent_archive_item(path) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                if let Some(item) = retry_item(path) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                // The manual-run route (issue #141): the same write
                // resource the retry names - one work item's queue.
                if let Some(item) = force_start_item(path) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                // The rename write (issue #1595): the same write
                // resource the retry names - one work item's display
                // title.
                if let Some(item) = rename_item(path) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                // The archive and restore writes (issue #189): the same
                // write resource the retry names - one work item's board.
                if let Some(item) = archive_item(path) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                if let Some(item) = restore_item(path) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                // The run-lifecycle writes (issue #339): the same write
                // resource the retry names - one work item's run.
                if let Some(item) = pause_item(path) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                if let Some(item) = resume_item(path) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                if let Some(item) = stop_item(path).or_else(|| continue_item(path)) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                if let Some(item) = cancel_item(path) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "runs",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                // The desktop-control channel (issue #1695): registration,
                // the open-folder request and the result report are writes.
                if path == "/api/desktop/register"
                    || path == "/api/desktop/open-folder"
                    || path == "/api/desktop/result"
                {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "desktop",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The per-task chat write (issue #187): one work item's
                // conversation - a message, a typed lifecycle request,
                // its confirmation, or a question's ask/answer. The
                // same write resource names both the log and the run
                // bookkeeping the write touches, item-scoped.
                if let Some(item) = item_segment(path, "/api/items/", "/chat") {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "chat",
                        item: Some(item),
                        stream: false,
                        field_scope: false,
                    });
                }
                // The pending-replies writes (issue #1605): submit, settle,
                // and retry are all the same write resource.
                if path == "/api/pending_replies" || path == "/api/pending_replies/settle" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "pending_replies",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                if let Some(_id) = pending_retry_id(path) {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "pending_replies",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                // The operation enqueue (issue #1599): the POST is the
                // write resource; the status read is its GET twin below.
                if path == "/api/operations" {
                    return Some(RoutePermission {
                        action: "write",
                        resource: "operations",
                        item: None,
                        stream: false,
                        field_scope: false,
                    });
                }
                return None;
            }
            if method != "GET" {
                return None;
            }
            // Issue #362: the corrupted-item and error-slot diagnostic
            // reads (issue #334) - one diagnostic resource's read each.
            if path == "/api/corrupted_items" {
                return Some(RoutePermission {
                    action: "read",
                    resource: "corrupted_items",
                    item: None,
                    stream: false,
                    field_scope: false,
                });
            }
            if path == "/api/error_slots" {
                return Some(RoutePermission {
                    action: "read",
                    resource: "error_slots",
                    item: None,
                    stream: false,
                    field_scope: false,
                });
            }
            // The log retrieval route of issue #124: the run
            // transcripts of one work item (a `?run=` query picks one).
            if let Some(item) = item_segment(path, "/api/runs/", "/logs") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "runs",
                    item: Some(item),
                    stream: false,
                    field_scope: false,
                });
            }
            // The live tool calls of one run (issue #5310): transcript
            // content, scoped like the log.
            if let Some(item) = item_segment(path, "/api/runs/", "/activity") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "runs",
                    item: Some(item),
                    stream: false,
                    field_scope: false,
                });
            }
            // The result retrieval route of issue #2033: the workflow's
            // top-level output for one finished run (a `?run=` query picks one).
            if let Some(item) = item_segment(path, "/api/runs/", "/result") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "runs",
                    item: Some(item),
                    stream: false,
                    field_scope: false,
                });
            }
            // The chat-session detail route (issue #149): one session's
            // `{session_id}` segment is its read.
            if path.starts_with("/api/sessions/") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "sessions",
                    item: None,
                    stream: false,
                    field_scope: false,
                });
            }
            // The work-session detail route (issue #1646): one session's
            // `{id}` segment - the stable `ws-…` id of a work campaign.
            if path.starts_with("/api/work-sessions/") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "work_sessions",
                    item: None,
                    stream: false,
                    field_scope: false,
                });
            }
            // The batch status and JSONL export reads (issue #264):
            // `/api/batch/{id}` and `/api/batch/{id}/export` - the
            // batch id segment is path-safe by construction.
            if batch_read_route(path) {
                return Some(RoutePermission {
                    action: "read",
                    resource: "batch",
                    item: None,
                    stream: false,
                    field_scope: false,
                });
            }
            // The pipeline control-plane reads (issue #206): one
            // definition or its live loop fold. The name segment is
            // path-safe by construction (the store's `BadName` check
            // refuses the rest at dispatch), item-less - a pipeline is
            // not a work item.
            if pipeline_read_route(path).is_some() {
                return Some(RoutePermission {
                    action: "read",
                    resource: "pipelines",
                    item: None,
                    stream: false,
                    field_scope: false,
                });
            }
            // The file download route of issue #124: one item's raw
            // trace file - its bytes carry the provenance fields, so the
            // route additionally requires the field scope.
            if let Some(item) = item_segment(path, "/api/items/", "/trace") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "workitems",
                    item: Some(item),
                    stream: false,
                    field_scope: true,
                });
            }
            // The failure-log route (issue #193): one work item's
            // failed/parked/rolled-back run's diagnostic log. The bytes
            // are the same run-log bytes the `runs` scope guards, resolved
            // by the log name the item's terminal spans record.
            if let Some(item) = item_segment(path, "/api/items/", "/failure-log") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "runs",
                    item: Some(item),
                    stream: false,
                    field_scope: false,
                });
            }
            // The per-task chat read (issue #187): one work item's
            // conversation - the log and the thread's lifecycle state,
            // item-scoped.
            if let Some(item) = item_segment(path, "/api/items/", "/chat") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "chat",
                    item: Some(item),
                    stream: false,
                    field_scope: false,
                });
            }
            // The worktree graph route of issue #1775: the bounded commit
            // graph of one work item's worktree - a dedicated read scope
            // (`read:graph`) covers it, item-scoped like the other reads.
            if let Some(item) = item_segment(path, "/api/items/", "/graph") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "graph",
                    item: Some(item),
                    stream: false,
                    field_scope: false,
                });
            }
            // The worktree diff route of issue #1567: one work item's
            // auto-refreshing diff (its `git diff HEAD` plus the
            // freshness stamp) - a dedicated read scope (`read:diff`)
            // covers it, item-scoped like the other reads.
            if let Some(item) = item_segment(path, "/api/items/", "/diff") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "diff",
                    item: Some(item),
                    stream: false,
                    field_scope: false,
                });
            }
            // The live branch of one work item's worktree (issue #4687):
            // `read:branch`, item-scoped like the other reads.
            if let Some(item) = item_segment(path, "/api/items/", "/branch") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "branch",
                    item: Some(item),
                    stream: false,
                    field_scope: false,
                });
            }
            // The environment-eligibility route of issue #1699: one work
            // item's evaluation records and fallback decisions - the
            // assignment map's why and where - a dedicated read scope
            // (`read:eligibility`) covers it, item-scoped like the other
            // reads.
            if let Some(item) = item_segment(path, "/api/items/", "/eligibility") {
                return Some(RoutePermission {
                    action: "read",
                    resource: "eligibility",
                    item: Some(item),
                    stream: false,
                    field_scope: false,
                });
            }
            // The alias read routes (issue #1673): the list, or one
            // item's current alias.
            if path == "/api/aliases" {
                return Some(RoutePermission {
                    action: "read",
                    resource: "aliases",
                    item: None,
                    stream: false,
                    field_scope: false,
                });
            }
            if let Some(item) = path
                .strip_prefix("/api/aliases/")
                .and_then(|s| (!s.is_empty()).then(|| s.to_string()))
            {
                return Some(RoutePermission {
                    action: "read",
                    resource: "aliases",
                    item: Some(item),
                    stream: false,
                    field_scope: false,
                });
            }
            // The pending-replies snapshot read (issue #1605): the
            // correlation-key fold's list view.
            if path == "/api/pending_replies" {
                return Some(RoutePermission {
                    action: "read",
                    resource: "pending_replies",
                    item: None,
                    stream: false,
                    field_scope: false,
                });
            }
            // The operation reads (issue #1599): the list view and the
            // per-handle status read share the operations resource.
            if path == "/api/operations" || operations_id(path).is_some() {
                return Some(RoutePermission {
                    action: "read",
                    resource: "operations",
                    item: None,
                    stream: false,
                    field_scope: false,
                });
            }
            None
        }
    }
}

/// The `{item}` segment of an item-scoped route: the text between
/// `prefix` and `suffix`, percent-decoded; `None` for anything else.
fn item_segment(path: &str, prefix: &str, suffix: &str) -> Option<String> {
    let encoded = path.strip_prefix(prefix)?.strip_suffix(suffix)?;
    (!encoded.is_empty()).then(|| percent_decode(encoded))
}

/// The `{id}` segment of a batch read route (issue #264):
/// `/api/batch/{id}` and `/api/batch/{id}/export`; `None` for anything
/// else. Batch ids are checked path-safe (`batch::check_batch_id`) at
/// dispatch, so a segment carrying `/` falls through to a 404.
fn batch_read_route(path: &str) -> bool {
    let rest = match path.strip_prefix("/api/batch/") {
        Some(rest) => rest,
        None => return false,
    };
    let id = rest.strip_suffix("/export").unwrap_or(rest);
    !id.is_empty() && !id.contains('/')
}

/// The batch id a batch read route names (the dispatch's segment).
fn batch_read_id(path: &str) -> Option<String> {
    batch_read_route(path).then(|| {
        let rest = path.strip_prefix("/api/batch/").unwrap_or(path);
        percent_decode(rest.strip_suffix("/export").unwrap_or(rest))
    })
}

/// The pipeline name a pipeline read route names (issue #206):
/// `/api/pipelines/{name}` and `/api/pipelines/{name}/status` - the
/// second half of the pair says which. `None` for anything else -
/// including a GET of `/api/pipelines/delete` (a POST-only sub-path)
/// and any name segment carrying a `/`.
fn pipeline_read_route(path: &str) -> Option<(String, bool)> {
    let rest = path.strip_prefix("/api/pipelines/")?;
    if rest == "delete" || rest.is_empty() {
        return None;
    }
    let (name, status_wanted) = match rest.strip_suffix("/status") {
        Some(name) => (name, true),
        None => (rest, false),
    };
    (!name.is_empty() && !name.contains('/')).then(|| (percent_decode(name), status_wanted))
}

// -------------------------------------------------------- batch API (#264)

/// `POST /api/batch` (issue #264): submit a batch of work items. The
/// body walks the same fields the CLI submit takes (`items` as a
/// comma-separated reference string or an array of reference strings
/// and/or `{id, repo}` descriptors, plus the optional `concurrency`,
/// `timeout_secs`, `retry_limit`, `max_prs_per_repo`, `window_secs`,
/// `batch_id` and `worktree_root`); the orchestrator's state is
/// persisted in the spiral home's `batch/` directory before the 201.
/// Validation failures answer 400, a held batch id 409.
fn api_batch_create(options: &Options, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let fields = match trigger_body(request) {
        Ok(fields) => fields,
        Err(response) => return response,
    };
    let home = resolve_home(options);
    // A named id that is already held answers 409 before the general
    // validation, so a re-submit never looks like a bad request. A
    // non-path-safe id falls through to the shared validation (400).
    if let Some(Value::String(batch_id)) = fields.get("batch_id") {
        if batch::check_batch_id(batch_id).is_ok() {
            match batch::load(&home, batch_id) {
                Ok(Some(_)) => {
                    return json(
                        409,
                        json!({"ok": false, "error": "duplicate_batch",
                            "message": format!("batch id {batch_id:?} is already held - pick another")}),
                    )
                }
                Ok(None) => {}
                Err(e) => {
                    return json(
                        500,
                        json!({"ok": false, "error": "batch_store", "message": e}),
                    )
                }
            }
        }
    }
    let orchestrator = match batch::orchestrator_of_fields(&fields, &home) {
        Ok(orchestrator) => orchestrator,
        Err(batch::BatchFailure::Usage(message)) => {
            return json(
                400,
                json!({"ok": false, "error": "bad_batch", "message": message}),
            )
        }
        Err(batch::BatchFailure::Io(message)) => {
            return json(
                500,
                json!({"ok": false, "error": "batch_store", "message": message}),
            )
        }
    };
    if let Err(e) = batch::save(&home, &orchestrator) {
        return json(
            500,
            json!({"ok": false, "error": "batch_store", "message": e}),
        );
    }
    let counts = orchestrator.counts();
    json(
        201,
        json!({"ok": true, "created": true, "batch_id": orchestrator.batch_id,
               "tasks": counts.total, "queued": counts.queued}),
    )
}

// ------------------------------------------------------ the PR import (issue #196)

/// POST /api/pr_import (issue #196): the pull-request import's write
/// route - the open pull requests of the factory targets (one with
/// `repo`, every target without), each planned through the owner's
/// line selection (`line`; a definition declaring exactly one line
/// needs no pick) and landed as the queued span
/// [`crate::pr::import_pass`] builds, the state fold's own enqueue
/// spelling. Body `{"repo": "owner/name", "line": "owner/name",
/// "limit": 30, "dry_run": false}` - the POST is an explicit write, so
/// the plan applies by default and `dry_run: true` is the caller's
/// plan-only opt-in. A load that fails, a refusalled plan (unknown
/// line, an ambiguous definition, an unrenderable template) or a
/// failing GitHub read answers the named error, never a partial
/// import: the pass is all-or-nothing per pass, and the report reads
/// the same JSON the CLI's `spiral pr import` prints.
fn api_pr_import(options: &Options, request: &Request) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let fields = match trigger_body(request) {
        Ok(fields) => fields,
        Err(response) => return response,
    };
    let repo = fields
        .get("repo")
        .and_then(Value::as_str)
        .map(str::to_string);
    let line = fields
        .get("line")
        .and_then(Value::as_str)
        .map(str::to_string);
    let limit = fields
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 200) as usize;
    let dry_run = fields
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (factory, version) =
        match spiral_store::factory_files::load_factory(std::path::Path::new(".")) {
            Ok((factory, _, version)) => (factory, version),
            Err(e) => {
                return json(
                    422,
                    json!({"ok": false, "error": "factory_load",
                        "message": "the definition under the checkout root loads not",
                        "errors": e.errors}),
                )
            }
        };
    let flags = pr::ImportFlags {
        repo,
        line,
        limit,
        dry_run,
        root: String::from("."),
        home: None,
    };
    match pr::import_pass(
        &GhCli::new(),
        &factory,
        &version,
        &flags,
        &resolve_home(options),
        dry_run,
    ) {
        Ok(report) => json(200, report),
        Err((1, message)) => json(
            500,
            json!({"ok": false, "error": "store_write", "message": message}),
        ),
        Err((_, message)) => json(
            400,
            json!({"ok": false, "error": "pr_import", "message": message}),
        ),
    }
}

/// `GET /api/batch` (issue #264): the batch id list under the spiral
/// home's `batch/` directory, sorted - the read side of `load`.
fn api_batch_list(options: &Options) -> Vec<u8> {
    let home = batch::store_dir(&resolve_home(options));
    let mut ids: Vec<String> =
        match std::fs::read_dir(&home) {
            Ok(entries) => entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.strip_suffix(".json").map(str::to_string)
                })
                .filter(|id| batch::check_batch_id(id).is_ok())
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(_) => return send(
                500,
                b"{\"error\": \"batch_store\", \"message\": \"cannot list the batch directory\"}",
                "application/json; charset=utf-8",
            ),
        };
    ids.sort();
    send(
        200,
        serde_json::json!({"batches": ids}).to_string().as_bytes(),
        "application/json; charset=utf-8",
    )
}

/// `GET /api/batch/{id}` (issue #264): one batch's status view - the
/// counts and per-task states, live durations closed against now (the
/// optional `?now=` query pins the clock; the wall clock otherwise).
fn api_batch_status(options: &Options, batch_id: &str, query: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let home = resolve_home(options);
    let bad_id = match batch::check_batch_id(batch_id) {
        Ok(()) => false,
        Err(_) => true,
    };
    if bad_id {
        return json(
            400,
            json!({"error": "bad_batch_id", "message": format!("batch id {batch_id:?} is not path-safe")}),
        );
    }
    let now = match parse_query(query)
        .iter()
        .find(|(name, _)| name == "now")
        .map(|(_, value)| value)
    {
        Some(text) => match text.parse::<u64>() {
            Ok(secs) => secs,
            Err(_) => {
                return json(
                    400,
                    json!({"error": "bad_now", "message": "now must be unix seconds"}),
                )
            }
        },
        None => batch::unix_now(),
    };
    match batch::load(&home, batch_id) {
        Ok(Some(orchestrator)) => json(200, orchestrator.status(now)),
        Ok(None) => json(
            404,
            json!({"error": "no_batch",
                "message": format!("no batch of id {batch_id:?}")}),
        ),
        Err(e) => json(500, json!({"error": "batch_store", "message": e})),
    }
}

/// `GET /api/batch/{id}/export` (issue #264): the bulk JSONL export -
/// one JSON object per line, served as `application/x-ndjson`.
fn api_batch_export(options: &Options, batch_id: &str) -> Vec<u8> {
    let json = |code: u16, value: Value| {
        send(
            code,
            value.to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if batch::check_batch_id(batch_id).is_err() {
        return json(
            400,
            json!({"error": "bad_batch_id", "message": format!("batch id {batch_id:?} is not path-safe")}),
        );
    }
    match batch::load(&resolve_home(options), batch_id) {
        Ok(Some(orchestrator)) => send(
            200,
            format!("{}\n", orchestrator.export_jsonl(batch::unix_now())).as_bytes(),
            "application/x-ndjson; charset=utf-8",
        ),
        Ok(None) => json(
            404,
            json!({"error": "no_batch",
                "message": format!("no batch of id {batch_id:?}")}),
        ),
        Err(e) => json(500, json!({"error": "batch_store", "message": e})),
    }
}

/// The shared authorization verdict (issue #124): the scope set must
/// cover the route's (action, resource) and the resource allow-list
/// must reach the route's item (when the credential carries one).
/// `Err` is the JSON refusal the middleware writes for this route.
pub fn authorize(
    credential: &RequestCredential,
    permission: &RoutePermission,
) -> Result<(), Vec<u8>> {
    let denial = |mut value: serde_json::Map<String, Value>, code: u16| -> Vec<u8> {
        value.insert("action".into(), serde_json::json!(permission.action));
        value.insert("resource".into(), serde_json::json!(permission.resource));
        value.insert("item".into(), serde_json::json!(permission.item));
        send(
            code,
            Value::Object(value).to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    if !credential.allows(permission.action, permission.resource) {
        let needed = format!("{}:{}", permission.action, permission.resource);
        return Err(denial(
            [
                ("error".into(), serde_json::json!("insufficient_scope")),
                (
                    "message".into(),
                    serde_json::json!(format!(
                        "the credential {} lacks the scope this route requires",
                        credential.id
                    )),
                ),
                ("required_scope".into(), serde_json::json!(needed)),
                (
                    "missing_scopes".into(),
                    serde_json::json!(missing_scopes(permission)),
                ),
            ]
            .into_iter()
            .collect(),
            403,
        ));
    }
    if !credential.resource_allowed(permission.resource, permission.item.as_deref()) {
        return Err(denial(
            [
                ("error".into(), serde_json::json!("forbidden_resource")),
                (
                    "message".into(),
                    serde_json::json!(format!(
                        "the credential {} is not scoped to this resource",
                        credential.id
                    )),
                ),
            ]
            .into_iter()
            .collect(),
            403,
        ));
    }
    // The field gate of raw-data routes (issue #124): a payload the
    // gate cannot strip (the trace file's raw provenance) requires the
    // field scope outright.
    if permission.field_scope && !credential.reads_provenance() {
        return Err(denial(
            [
                ("error".into(), serde_json::json!("insufficient_scope")),
                (
                    "message".into(),
                    serde_json::json!(format!(
                        "the credential {} lacks the field scope this raw-data route requires",
                        credential.id
                    )),
                ),
                ("required_scope".into(), serde_json::json!(FIELD_SCOPE)),
            ]
            .into_iter()
            .collect(),
            403,
        ));
    }
    Ok(())
}

/// The scope tokens that would grant the route - the denial names them.
fn missing_scopes(permission: &RoutePermission) -> Vec<String> {
    vec![
        format!("{}:{}", permission.action, permission.resource),
        "*".to_string(),
    ]
}

impl RequestCredential {
    /// The (action, resource) scope check - the wildcard rules of
    /// [`spiral_core::authz::scopes_allow`].
    pub fn allows(&self, action: &str, resource: &str) -> bool {
        scopes_allow(&self.scopes, action, resource)
    }

    /// The resource allow-list check (the rules of
    /// [`spiral_core::authz::Credential::resource_allowed`]): an empty
    /// list is unrestricted; `*` covers; an item-scoped route checks
    /// the item ref (a resource-name entry covers every item of it).
    pub fn resource_allowed(&self, resource: &str, item: Option<&str>) -> bool {
        if self.resources.is_empty() {
            return true;
        }
        self.resources
            .iter()
            .any(|entry| entry == "*" || entry == resource || item == Some(entry.as_str()))
    }

    /// The field gate: does the credential see the gated optional
    /// fields ([`spiral_core::authz::FIELD_SCOPE`])?
    pub fn reads_provenance(&self) -> bool {
        self.allows("read", "provenance")
    }
}

fn request_credential(options: &Options, request: &Request) -> Result<RequestCredential, Vec<u8>> {
    let json = |code: u16, error: &str, message: &str| {
        send(
            code,
            serde_json::json!({"error": error, "message": message})
                .to_string()
                .as_bytes(),
            "application/json; charset=utf-8",
        )
    };
    let keys = request.header_all("x-spiral-key");
    let scope_values = request.header_all("x-spiral-scopes");
    let resource_values = request.header_all("x-spiral-resources");
    if keys.is_empty() && scope_values.is_empty() && resource_values.is_empty() {
        // The loopback console (issue #124): no credential presented -
        // the default dashboard credential governs, exactly the access
        // the shipped dashboard keeps.
        return Ok(RequestCredential {
            id: DASHBOARD_CREDENTIAL_ID.to_string(),
            scopes: DASHBOARD_SCOPES.iter().map(|s| s.to_string()).collect(),
            resources: Vec::new(),
            anonymous: true,
        });
    }
    if keys.len() > 1 {
        return Err(json(
            401,
            "invalid_credential",
            "only one X-Spiral-Key header is allowed per request",
        ));
    }
    let mut credential = if let Some(key) = keys.first() {
        // The registry resolves the key: an unknown key refuses.
        let home = if options.home.is_empty() {
            spiral_home()
        } else {
            PathBuf::from(&options.home)
        };
        let registry = match load_api_credentials(&home) {
            Ok(registry) => registry,
            Err(e) => {
                return Err(json(
                    500,
                    "credential_registry",
                    &format!("reading the API credential registry: {e}"),
                ))
            }
        };
        match registry
            .iter()
            .find(|(stored, _)| stored == key)
            .map(|(_, credential)| credential.clone())
        {
            Some(credential) => credential,
            None => {
                // The sealed index (issue #296): after the startup
                // migration the plaintext registry is gone and the
                // secure store holds the entries - resolve the key
                // through its sealed record. A miss answers the same
                // 401 the plaintext registry answered.
                match sealed_registry_credential(options, key) {
                    Some(credential) => credential,
                    None => {
                        return Err(json(
                            401,
                            "invalid_credential",
                            "unknown X-Spiral-Key - the registry does not hold it",
                        ))
                    }
                }
            }
        }
    } else {
        Credential {
            id: "header".to_string(),
            scopes: Vec::new(),
            resources: Vec::new(),
        }
    };
    // All scope headers merge into the effective set (issue #124): the
    // presented scopes join the keyed credential's own, never dropping
    // a later header's set.
    for scope in collect_scopes(&scope_values) {
        if !credential.scopes.contains(&scope) {
            credential.scopes.push(scope);
        }
    }
    // An allow-list: a keyed credential's own list caps everything; a
    // presentation without a key may restrict itself via headers.
    if credential.resources.is_empty() {
        credential.resources = collect_resources(&resource_values);
    }
    Ok(RequestCredential {
        id: credential.id,
        scopes: credential.scopes,
        resources: credential.resources,
        anonymous: false,
    })
}

/// The API credential registry file ([`API_CREDENTIALS_FILE`]) entries:
/// each maps a presented key to a parsed [`Credential`].
pub type ApiCredentials = Vec<(String, spiral_core::authz::Credential)>;

/// Load the credential registry: `{"credentials": [{"id", "key",
/// "scopes": [...], "resources": [...]}]}` - one JSON object per
/// credential, parsed by `spiral-core::authz::Credential::parse`. A
/// missing file is an empty registry; a malformed file is an Err.
pub fn load_api_credentials(home: &std::path::Path) -> Result<ApiCredentials, String> {
    let path = home.join(API_CREDENTIALS_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let text = String::from_utf8_lossy(&bytes);
    let document: Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(entries) = document.get("credentials").and_then(Value::as_array) else {
        return Err(format!("{}: no credentials array", path.display()));
    };
    let mut out = Vec::new();
    for entry in entries {
        let key = entry
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{}: a credential is missing its key", path.display()))?
            .to_string();
        let credential =
            spiral_core::authz::Credential::parse(entry).map_err(|e| format!("{path:?}: {e}"))?;
        out.push((key, credential));
    }
    Ok(out)
}

const API_CREDENTIALS_FILE: &str = "api_credentials.json";

// --------------------------------------------------- the stream upgrade (#124)

/// GET /api/stream (issue #124) - the real-time stream's WebSocket
/// upgrade, already authorized by the shared check:
///
/// - the handshake is completed only after authorization (a refusal
///   never reaches this handler, and a 101 never precedes one);
/// - the response is the RFC 6455 handshake (`Sec-WebSocket-Accept`),
///   then one `hello` frame and one `update` frame carrying the
///   subscription's gated snapshot;
/// - the loop keeps the connection: pings answer pongs, a close closes.
fn api_stream(
    stream: &mut TcpStream,
    options: &Options,
    credential: &RequestCredential,
    request: &Request,
    query: &str,
    events: &Arc<RunEventHub>,
) -> Result<(), ()> {
    let params = parse_query(query);
    let item = query_param(&params, "item")
        .filter(|item| !item.is_empty())
        .map(|item| percent_decode(&item));
    // The handshake classifies the query *before* the 101 upgrade is
    // written (issue #282): a malformed `item` reference is answered
    // as a classified not-found JSON body, never swallowed into an
    // open stream the client cannot read protocol data from.
    if let Some(item_text) = &item {
        if let Err(e) = ItemRef::parse(item_text) {
            let api = spiral_core::api_error::from_parse_error(item_text, &e);
            let resp = classified_error_response(&api);
            let _ = stream.write_all(&resp);
            let _ = stream.flush();
            return Err(());
        }
    }
    if !request.websocket_upgrade() {
        let resp = send(
            400,
            serde_json::json!({"error": "non_websocket",
                "message": "GET /api/stream speaks the WebSocket upgrade only"})
            .to_string()
            .as_bytes(),
            "application/json; charset=utf-8",
        );
        let _ = stream.write_all(&resp);
        let _ = stream.flush();
        return Err(());
    }
    let Some(key) = request.header("sec-websocket-key") else {
        let resp = send(
            400,
            serde_json::json!({"error": "non_websocket",
                "message": "the WebSocket upgrade needs Sec-WebSocket-Key"})
            .to_string()
            .as_bytes(),
            "application/json; charset=utf-8",
        );
        let _ = stream.write_all(&resp);
        let _ = stream.flush();
        return Err(());
    };
    let accept = websocket_accept(key);
    let head = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|_| ())?;
    let hello = serde_json::json!({
        "type": "hello", "schema": 1, "item": item, "server": SERVER_VERSION
    });
    stream
        .write_all(&ws_text_frame(&hello.to_string()))
        .and_then(|_| stream.flush())
        .map_err(|_| ())?;
    // One gated update: the item row (single-item subscription) or the
    // gated board snapshot - the same serialization with the same
    // field gate the JSON routes serve.
    let snapshot = stream_snapshot(options, credential, item.as_deref());
    stream
        .write_all(&ws_text_frame(&snapshot))
        .and_then(|_| stream.flush())
        .map_err(|_| ())?;
    // The events mode (issue #2029): after the snapshot the connection
    // registers on the item's run-event pipeline - replay from its
    // acknowledged sequence, a resync marker when the ring cannot serve
    // the reconnect floor, and then a writer thread streams ordered,
    // boundary-flushed frames while the reader loop below keeps pongs
    // and closes alive.
    let events_mode = params
        .iter()
        .any(|(name, value)| name == "events" && !value.is_empty() && value != "0");
    let mut shared = None;
    if events_mode {
        if let Some(item) = &item {
            match stream_events_register(stream, events, credential, item, &params) {
                Ok(EventsRegistration::Registered(socket)) => shared = Some(socket),
                Ok(EventsRegistration::Dead) => return Ok(()),
                Err(()) => return Ok(()),
            }
        }
    }
    let pong_socket = shared.clone();
    // The reader-side liveness guard: when this loop returns (peer
    // closed, close frame), the writer thread learns within one wake.
    let _reader_alive = shared.map(StreamLiveness);
    // The connection loop: pings answer pongs, a close closes, text and
    // binary frames are accepted and ignored (the subscription was
    // fixed at upgrade time).
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return Ok(()),
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
        while let Some((frame, used)) = ws_parse_frame(&buffer, true) {
            buffer.drain(..used);
            let bytes = match frame.opcode {
                0x8 => Some(ws_text_frame_empty(0x8)),
                0x9 => {
                    let mut pong = vec![0x8A];
                    pong.push(frame.payload.len() as u8);
                    pong.extend_from_slice(&frame.payload);
                    Some(pong)
                }
                _ => None,
            };
            if let Some(bytes) = bytes {
                let wrote = match &pong_socket {
                    // The events mode shares the socket with the writer
                    // thread: pongs ride the same lock, frames never
                    // interleave.
                    Some(socket) => (|| -> std::io::Result<()> {
                        let mut socket = socket
                            .lock()
                            .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
                        socket.write_all(&bytes)?;
                        socket.flush()?;
                        Ok(())
                    })()
                    .is_ok(),
                    None => stream
                        .write_all(&bytes)
                        .and_then(|_| stream.flush())
                        .is_ok(),
                };
                if !wrote {
                    return Ok(());
                }
                if frame.opcode == 0x8 {
                    return Ok(());
                }
            }
        }
    }
}

/// One connection's reader-loop liveness guard: dropping it (on any
/// return path) marks the socket dead, so its writer thread stops
/// parking forever on a peer that is gone.
struct StreamLiveness(Arc<Mutex<TcpStream>>);

impl Drop for StreamLiveness {
    fn drop(&mut self) {
        if let Ok(socket) = self.0.lock() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// The socket transport of one live events connection (issue #2029):
/// one [`run_events::Transport::write`] call carries one drained batch
/// the batch is broken into whole WebSocket frames and written
/// back-to-back on the loop, and the boundary flush is one syscall
/// after the last frame; intermediate frames are never awaited
/// individually (the batching regression, criterion a).
struct SocketTransport {
    socket: Arc<Mutex<TcpStream>>,
    scrubber: Option<spiral_core::filled_values::Scrubber>,
}

impl Transport for SocketTransport {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let mut socket = self
            .socket
            .lock()
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
        for line in bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            // Issue #1641: streamed events (including error and failure
            // frames) pass the same redaction boundary as HTTP bodies and
            // span ingest before leaving the server.
            let redacted = spiral_core::redact::redact(&String::from_utf8_lossy(line));
            let clean = match &self.scrubber {
                Some(s) => s.scrub(&redacted),
                None => spiral_core::filled_values::scrub_live(&redacted),
            };
            let frame = ws_text_frame(&clean);
            socket.write_all(&frame)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.socket
            .lock()
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?
            .flush()
    }
}

/// Per-connection ids for the events mode's default sessions (a missing
/// `?session=` gets a unique one: no takeover, no fencing).
static EVENT_CONNECTION_SEQ: AtomicU64 = AtomicU64::new(0);

/// What one events-mode registration produced.
enum EventsRegistration {
    /// Registered: the writer thread runs against this shared socket.
    Registered(Arc<Mutex<TcpStream>>),
    /// The socket died during the replay write; the connection is over.
    Dead,
}

/// Register a stream on its item's pipeline (issue #2029): one replay
/// or resync answer under the same lock the hello/snapshot wrote
/// through, then the writer thread. `Err` says the registration never
/// happened (the socket is gone).
fn stream_events_register(
    stream: &mut TcpStream,
    events: &Arc<RunEventHub>,
    _credential: &RequestCredential,
    item: &str,
    params: &[(String, String)],
) -> Result<EventsRegistration, ()> {
    let Ok(socket) = stream.try_clone() else {
        return Err(());
    };
    let socket = Arc::new(Mutex::new(socket));
    let session = params
        .iter()
        .find(|(name, _)| name == "session")
        .map(|(_, value)| value.clone())
        .filter(|session| !session.is_empty())
        .unwrap_or_else(|| {
            format!(
                "conn-{}",
                EVENT_CONNECTION_SEQ.fetch_add(1, Ordering::Relaxed)
            )
        });
    let from_seq = params
        .iter()
        .find(|(name, _)| name == "seq")
        .and_then(|(_, value)| value.parse::<u64>().ok());
    let pipeline = events.pipeline_for(item);
    let acquired = pipeline.acquire(&session, from_seq);
    let (writer, frames) = match acquired {
        Acquired::Active { writer, replay } => (
            Some(writer),
            replay.iter().map(|event| event.to_wire(item)).collect(),
        ),
        Acquired::Sync { writer, missed } => (
            Some(writer),
            vec![serde_json::json!({
                "item": item,
                "kind": KIND_RESYNC,
                "boundary": true,
                "payload": { "reason": "floor_out_of_range" },
                "gap": { "from": missed.0, "upto": missed.1 },
            })
            .to_string()],
        ),
    };
    if !frames.is_empty() {
        let mut batch = Vec::new();
        for frame in &frames {
            batch.extend_from_slice(frame.as_bytes());
            batch.push(b'\n');
        }
        let mut transport = SocketTransport {
            socket: Arc::clone(&socket),
            scrubber: None,
        };
        if transport.write(&batch).is_err() || transport.flush().is_err() {
            return Ok(EventsRegistration::Dead);
        }
    }
    if let Some(writer) = writer {
        spawn_event_writer(pipeline, writer, &socket);
    }
    Ok(EventsRegistration::Registered(socket))
}

/// The writer thread of one live events connection: wake, drain, write -
/// bounded batching, boundaries flushed, fences respected, and a dead
/// peer or a closed stream ends the thread within one wake.
fn spawn_event_writer(
    pipeline: Arc<RunEventPipeline>,
    mut writer: RunStreamWriter,
    socket: &Arc<Mutex<TcpStream>>,
) {
    let socket = Arc::clone(socket);
    std::thread::spawn(move || {
        let mut transport = SocketTransport {
            socket,
            scrubber: None,
        };
        loop {
            pipeline.wait(
                writer.delivered(),
                Duration::from_millis(EVENT_WATCH_POLL_MS * 4),
            );
            match writer.drain(&mut transport) {
                Ok(DrainOutcome::Sent { .. }) => continue,
                // A disconnecting client stops its stream (issue #3915):
                // the subscription is released, so nothing stays live
                // after the socket is gone. A Fenced writer stays put -
                // its session was taken over, not abandoned.
                Ok(DrainOutcome::Disconnected) => {
                    pipeline.cancel(writer.session(), Some("peer disconnected"));
                    return;
                }
                Ok(DrainOutcome::Ended) | Ok(DrainOutcome::Fenced) => return,
                Err(_) => {
                    pipeline.cancel(writer.session(), Some("stream failed"));
                    return;
                }
            }
        }
    });
}

/// The run event watcher (issue #2029): while at least one pipeline has
/// subscribers, fold every tracked item's spans and publish the events -
/// a state-fold transition as a boundary event, same-state span activity
/// as a batchable event, and one health tick per [`EVENT_HEALTH_TICKS`]
/// polls. The trace store is only ever read: ingestion stays
/// append-only and unblocked.
fn run_event_watcher(hub: Arc<RunEventHub>) {
    let poll = Duration::from_millis(EVENT_WATCH_POLL_MS);
    // Per-item last (state, last_ts) between polls: the watcher is one
    // long-lived thread, so a local map carries the diff keys.
    let mut previous = SeenItems::new();
    let mut ticks: u64 = 0;
    loop {
        std::thread::sleep(poll);
        let pipelines = hub.pipelines();
        if pipelines.is_empty() {
            continue;
        }
        ticks += 1;
        let store = match TraceStore::open(spiral_home()) {
            Ok(store) => store,
            Err(_) => continue,
        };
        let list = match store.list_items() {
            Ok(list) => list,
            Err(_) => continue,
        };
        let refs: HashMap<String, &ItemRef> =
            list.iter().map(|item| (item.to_string(), item)).collect();
        for pipeline in &pipelines {
            if pipeline.closed() {
                continue;
            }
            let item = pipeline.item().to_string();
            let Some(entry) = refs.get(&item) else {
                continue;
            };
            publish_item_events(pipeline, &store.read_item(entry).spans, &mut previous);
        }
        if ticks.is_multiple_of(EVENT_HEALTH_TICKS) {
            for pipeline in &pipelines {
                let _ = pipeline.publish_at(
                    KIND_HEALTH,
                    serde_json::json!({ "health": "ok", "poll_ms": EVENT_WATCH_POLL_MS }),
                    false,
                    production_stamp(),
                );
            }
        }
    }
}

/// The last (state, last_ts) the event watcher saw per item.
type SeenItems = HashMap<String, (Option<String>, Option<String>)>;

/// Publish what one item's spans changed since the last poll. Each event
/// carries the stored span's own stamp (issue #5323), never this poll's
/// clock: a state event the span that entered the state, a span event the
/// newest span. So a restarted server answers the same instants.
fn publish_item_events(pipeline: &RunEventPipeline, spans: &[Span], previous: &mut SeenItems) {
    let mut moves = Vec::new();
    let view = state::fold_traced(spans, Some(&mut moves));
    let state_text = view
        .state
        .and_then(|state| serde_json::to_value(state).ok())
        .and_then(|value| value.as_str().map(str::to_string));
    let was = previous
        .insert(
            pipeline.item().to_string(),
            (state_text.clone(), view.last_ts.clone()),
        )
        .unwrap_or((None, None));
    if was.0 != state_text {
        let entered = moves
            .pop()
            .filter(|last| last.to == view.state)
            .map(|last| last.ts);
        pipeline.publish_at(
            KIND_STATE,
            serde_json::json!({
                "state": state_text,
                "previous": was.0,
                "last_ts": view.last_ts,
            }),
            true,
            entered,
        );
    } else if was.1 != view.last_ts {
        pipeline.publish_at(
            KIND_SPAN,
            serde_json::json!({ "last_ts": view.last_ts }),
            false,
            view.last_ts,
        );
    }
}

/// The stamp of an event this process produces itself (health ticks and
/// worktree batches). `None` on a clock before the epoch: absent, never a
/// made-up 1970.
fn production_stamp() -> Option<String> {
    let now = system_now_f64();
    (now > 0.0).then(|| format_rfc3339_utc_secs(now as u64))
}

/// Per-item watch state the worktree watcher keeps between polls: the
/// last scan's snapshot (the baseline a change is compared against), the
/// freshness stamp the published events carry, and the debounce window
/// the writes are folding into (issue #1567).
#[derive(Default)]
struct WorktreeWatchState {
    snapshot: spiral_core::worktree_watch::FileSnapshot,
    window: Option<spiral_core::worktree_watch::DebouncedWindow>,
    freshness: spiral_core::worktree_watch::DiffFreshness,
    /// The item's worktree, re-resolved every poll (the checkout can
    /// move, the worktree is recreated): `None` when the repo or the
    /// worktree is not there yet.
    worktree: Option<std::path::PathBuf>,
}

/// The per-run worktree watcher (issue #1567): every poll, each live
/// pipeline's worktree is *scanned raw* - the directory walk and read
/// pitfall 1 of the issue demands - and the writes are folded into a
/// ~250 ms debounce window instead of being published per event. When
/// the window goes quiet the batch is published as one [`KIND_WORKTREE`]
/// event carrying the freshness payload the diff tab renders; a tab
/// that reads `/diff` between windows picks the same state up itself,
/// so the event is the push half and the route the pull half of one
/// mechanism.
///
/// The lifecycle maps to the run's: a pipeline's worktree is watched
/// while the pipeline streams, and when the pipeline closes its state
/// drops out of the map on the very poll that observes the close - no
/// watcher outlives the run it belongs to (the teardown is by
/// construction: the state *is* the map entry, and the map entry is
/// gone with the pipeline).
fn worktree_watch_thread(hub: Arc<RunEventHub>) {
    let mut states: HashMap<String, WorktreeWatchState> = HashMap::new();
    loop {
        std::thread::sleep(Duration::from_millis(EVENT_WATCH_POLL_MS));
        let pipelines = hub.pipelines();
        // Dispose first: closed pipelines (and their watch state) leave
        // the map before anything new is scanned, so a finished run's
        // watcher is gone on the very poll that observes the close.
        states.retain(|item, _| pipelines.iter().any(|p| p.item() == item && !p.closed()));
        if pipelines.is_empty() {
            continue;
        }
        let home = spiral_home();
        let now_ms = (system_now_f64() * 1000.0) as u64;
        for pipeline in &pipelines {
            if pipeline.closed() {
                continue;
            }
            let item = pipeline.item().to_string();
            let Ok(item_ref) = spiral_core::span::ItemRef::parse(&item) else {
                continue;
            };
            let Some(repo) = repo_checkout_for(&home, &item_ref) else {
                continue;
            };
            let worktree = worktree_dir_for(&repo, item_ref.issue);
            if !worktree.is_dir() {
                continue;
            }
            let state = states.entry(item.clone()).or_default();
            state.worktree = Some(worktree.clone());
            // The raw scan: the worktree as it is *now* versus the last
            // poll's snapshot - writes with no trace event behind them
            // still land here (pitfall 1).
            let snapshot = scan_worktree_snapshot(&worktree);
            let (added, removed, modified) =
                spiral_core::worktree_watch::scan_changes(&state.snapshot, &snapshot);
            let events: Vec<spiral_core::worktree_watch::WatchEvent> = added
                .iter()
                .chain(removed.iter())
                .chain(modified.iter())
                .filter_map(|path| snapshot.get(path).map(|stamp| (path, stamp)))
                .map(|(path, stamp)| spiral_core::worktree_watch::WatchEvent {
                    path: path.clone(),
                    len: stamp.len,
                    ts_ms: now_ms,
                })
                .collect();
            state.snapshot = snapshot;
            if events.is_empty() {
                // Quiet: a window that opened on an earlier poll and has
                // now gone quiet closes here, with the batch it folded.
                if let Some(window) = state.window.as_ref() {
                    if spiral_core::worktree_watch::window_quiet(window, now_ms) {
                        publish_worktree_batch(pipeline, state, &worktree);
                        state.window = None;
                    }
                }
                continue;
            }
            state.window =
                spiral_core::worktree_watch::fold_debounced(state.window.as_ref(), &events, now_ms);
            // Publish when the window went quiet on this poll - a burst
            // that stops between polls still produces exactly one event.
            if let Some(window) = state.window.as_ref() {
                if spiral_core::worktree_watch::window_quiet(window, now_ms) {
                    publish_worktree_batch(pipeline, state, &worktree);
                    state.window = None;
                }
            }
        }
    }
}

/// Publish one folded write batch as a [`KIND_WORKTREE`] event: the
/// window's files, the freshness stamp advanced by it, and the current
/// diff's payload so a subscriber that only reads events still sees
/// what changed. The freshness stamp is the watcher's own state - it
/// advances once per published window, never per write.
fn publish_worktree_batch(
    pipeline: &Arc<RunEventPipeline>,
    state: &mut WorktreeWatchState,
    worktree: &Path,
) {
    let window = match state.window.take() {
        Some(window) => window,
        None => return,
    };
    state.freshness.apply(&window);
    let changed: Vec<String> = window.files.keys().cloned().collect();
    // The diff text rides the event so an event-only subscriber sees
    // the batch's effect without a second request; a bounded read like
    // the route's (the tab's own refresh reads the route anyway).
    let diff = std::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["--no-pager", "diff", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            if text.len() > DIFF_MAX_BYTES {
                text.chars().take(DIFF_MAX_BYTES).collect()
            } else {
                text
            }
        })
        .unwrap_or_default();
    pipeline.publish_at(
        KIND_WORKTREE,
        serde_json::json!({
            "freshness": state.freshness.to_value(),
            "changed_files": changed,
            "diff": diff,
        }),
        false,
        production_stamp(),
    );
}

/// The stream's update frame payload (issue #124): the work-item board
/// serialization with the same scoped field gate, cut to the
/// subscribed item when one was named.
fn stream_snapshot(
    options: &Options,
    credential: &RequestCredential,
    item: Option<&str>,
) -> String {
    let mut payload = workitems_payload(&options.home);
    gate_provenance(&mut payload, credential);
    if let Some(item) = item {
        let items = payload
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let row = items
            .into_iter()
            .find(|row| row.get("item").and_then(Value::as_str) == Some(item));
        payload = serde_json::json!({
            "type": "update", "item": item,
            "state": row, "found": row.is_some(),
        });
    } else {
        payload["type"] = serde_json::json!("update");
    }
    payload.to_string()
}

/// A bare frame of one opcode (the server's close reply).
fn ws_text_frame_empty(opcode: u8) -> Vec<u8> {
    vec![opcode | 0x80, 0x00]
}

// ---------------------------------------------------- gated serialization (#124)

/// The field gate (issue #124): remove the provenance optional fields
/// from a serialized payload when the caller's credential does not
/// hold [`spiral_core::authz::FIELD_SCOPE`]. A no-op otherwise.
pub fn gate_provenance(payload: &mut Value, credential: &RequestCredential) {
    if credential.reads_provenance() {
        return;
    }
    strip_provenance(payload);
}

#[allow(clippy::too_many_arguments)]
fn handle_conn(
    mut stream: TcpStream,
    options: &Options,
    retry_guard: &RetryGuard,
    registry: &DesktopRegistry,
    row_locks: &RowLocks,
    sessions: &SessionVault,
    events: Arc<RunEventHub>,
    client: &Arc<ClientState>,
    pending_replies: &PendingReplies,
    operations: &Arc<OperationRegistry>,
    adapters: &Arc<AdapterTable>,
    desktop_manager: &Arc<crate::desktop::DesktopManager>,
) {
    // The request phase's deadline (issue #255): bounded per read - a
    // silent or dribbling client errors out of `parse_request` instead
    // of pinning the thread - and the write side too, so a client that
    // accepts a request but never reads the answer releases the thread
    // when the send buffer stays full. Both are cleared before any
    // dispatch hands the socket over to a long-lived route (the stream
    // upgrade), whose lifetime is its own.
    let _ = stream.set_read_timeout(Some(CONN_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONN_TIMEOUT));
    let Some(request) = parse_request(&mut stream) else {
        return;
    };
    let _ = stream.set_read_timeout(None);
    // The path routes, the query string parameterises (`/api/metrics`,
    // issue #36); every other route ignores it as before.
    let (path, query) = match request.path.split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (request.path.clone(), String::new()),
    };
    // ---------------------------------------------------------------
    // Shared authorization (issue #124): every API route checks its
    // (action, resource[, item]) permission against the caller's
    // credential before any dispatch - the same checker for the JSON
    // endpoints, the file download, the log retrieval and the stream
    // upgrade. A refusal answers JSON and never reaches the handler.
    // A token is a header no foreign page can send; without one, every
    // request must prove it is not from such a page.
    if !sessions.enabled() {
        if let Some(resp) = refuse_foreign_origin(&request) {
            let _ = stream.write_all(&resp);
            let _ = stream.flush();
            return;
        }
    }
    let mut credential: Option<RequestCredential> = None;
    if let Some(permission) = route_permission(&request.method, &path, &query) {
        // The bearer gate (issue #296): with the dashboard's auth
        // token configured, every routed request answers 401 before
        // any credential or scope resolution - the master token or a
        // valid minted session pair is the only way through.
        if let Some(resp) = bearer_gate(sessions, &request) {
            let _ = stream.write_all(&resp);
            let _ = stream.flush();
            return;
        }
        let resolved = match request_credential(options, &request) {
            Ok(credential) => credential,
            Err(resp) => {
                let _ = stream.write_all(&resp);
                let _ = stream.flush();
                return;
            }
        };
        if let Err(resp) = authorize(&resolved, &permission) {
            let _ = stream.write_all(&resp);
            let _ = stream.flush();
            return;
        }
        // The stream route owns the socket from here on: the authorized
        // WebSocket upgrade completes inline (101 + frames), the other
        // branches collect their bytes for the common write below.
        if permission.stream {
            // Keep the stream's own lifetime unbounded: it is a
            // long-lived subscription, not a request (issue #255 keeps
            // the request-phase deadlines scoped to exactly that).
            let _ = stream.set_write_timeout(None);
            let _ = api_stream(&mut stream, options, &resolved, &request, &query, &events);
            return;
        }
        credential = Some(resolved);
    }
    let resp = if request.method == "POST" {
        // The write routes (issues #115, #129, #131 and #141): the retry
        // of a failed run, the manual force-start of an invokable item,
        // the review decision write, and the trigger rules' CRUD. Any
        // other POST is Python-parity 501.
        if let Some(item) = retry_item(&path) {
            api_retry(options, retry_guard, &item, &request)
        } else if let Some(item) = force_start_item(&path) {
            // The manual-run write (issue #141).
            api_force_start(options, retry_guard, row_locks, &item, &request)
        } else if let Some(item) = rename_item(&path) {
            // The rename write (issue #1595).
            api_rename(options, row_locks, &item, &request)
        }
        // The archive/restore writes (issue #189).
        else if let Some(item) = archive_item(&path) {
            api_archive(options, retry_guard, &item, &request)
        } else if let Some(item) = restore_item(&path) {
            api_restore(options, retry_guard, &item, &request)
        } else if let Some(item) = agent_archive_item(&path) {
            // The agent-run archival write (issue #2115).
            api_agent_archive(options, retry_guard, row_locks, &item, &request)
        }
        // The run-lifecycle writes (issue #339): pause, resume and
        // cancel of one work item's run.
        else if let Some(item) = pause_item(&path) {
            api_run_control(
                options,
                retry_guard,
                &item,
                spiral_core::run_control::RunCommand::Pause,
                &request,
            )
        } else if let Some(item) = stop_item(&path) {
            api_interrupted_control(options, row_locks, &item, ControlAction::Stop, &request)
        } else if let Some(item) = continue_item(&path) {
            api_interrupted_control(options, row_locks, &item, ControlAction::Continue, &request)
        } else if let Some(item) =
            resume_item(&path).filter(|item| resumes_interrupted_run(options, item, &request))
        {
            // The same path un-pauses a paused item (issue #339) and
            // resumes an interrupted run (issue #4678).
            api_interrupted_control(options, row_locks, &item, ControlAction::Resume, &request)
        } else if let Some(item) = resume_item(&path) {
            api_run_control(
                options,
                retry_guard,
                &item,
                spiral_core::run_control::RunCommand::Resume,
                &request,
            )
        } else if let Some(item) = cancel_item(&path) {
            api_run_control(
                options,
                retry_guard,
                &item,
                spiral_core::run_control::RunCommand::Cancel,
                &request,
            )
        }
        // The per-task chat write (issue #187): one work item's
        // conversation - message / request / confirm / ask / answer.
        else if let Some(item) = item_segment(&path, "/api/items/", "/chat") {
            api_task_chat_post(options, &item, &request)
        }
        // The review decision write (issue #129): the body carries
        // the item, the store dedupes repeats by span id.
        else if path == "/api/reviews" {
            api_review_decision(options, &request)
        }
        // The trigger rules' CRUD (issue #131).
        else if path == "/api/triggers" {
            api_trigger_create(options, &request)
        }
        // The corrupted-item delete (issue #334): removes a corrupted
        // item from the registry without attempting to fetch child records.
        else if path == "/api/corrupted_items/delete" {
            api_corrupted_item_delete(
                options,
                credential.as_ref().map(|c| c.id.as_str()),
                &request,
            )
        }
        // The error-slot clear (issue #334): clears one agent's error slot.
        else if path == "/api/error_slots/clear" {
            api_error_slot_clear(options, &request)
        }
        // The error-slot reset-all (issue #334): clears all error slots.
        else if path == "/api/error_slots/reset" {
            api_error_slots_reset(options)
        } else if path == "/api/triggers/update" {
            api_trigger_update(options, &request)
        } else if path == "/api/triggers/delete" {
            api_trigger_delete(
                options,
                credential.as_ref().map(|c| c.id.as_str()),
                &request,
            )
        }
        // The factory spec lifecycle's writes (issue #299): the ops
        // share one dispatcher (`spiral_cli::factory_spec`), the body's
        // `op` names install / preflight / preview / apply / delete /
        // rename / patch; the outcomes endpoint appends.
        else if path == "/api/factory/specs" {
            api_factory_spec(options, &request)
        } else if path == "/api/factory/outcomes" {
            api_factory_outcomes(options, &request)
        }
        // The stage-action catalog (issue #188): the move route and
        // the MCP-style tool surface over the same executor.
        else if path == "/api/stage_action" {
            api_stage_action(options, &request)
        } else if path == "/api/mcp" {
            api_mcp(options, &request)
        }
        // The chat-session conversation writes (issues #149, #255):
        // the open/turn/close edges and the action-class gate edges.
        else if path == "/api/sessions/open" {
            api_session_open(options, &request)
        } else if path == "/api/sessions/turn" {
            api_session_turn(options, &request)
        } else if path == "/api/sessions/close" {
            api_session_close(options, &request)
        } else if path == "/api/sessions/confirm" {
            api_session_confirm(options, &request)
        } else if path == "/api/sessions/action" {
            api_session_action(options, &request)
        }
        // The batch submission write (issue #264).
        else if path == "/api/batch" {
            api_batch_create(options, &request)
        }
        // The credential-session security layer (issue #296): the
        // session mint and the revoke edge - both answered only to the
        // master token (a session cannot mint sessions).
        else if path == "/api/auth/sessions" {
            api_auth_session_mint(sessions, &request)
        } else if path == "/api/auth/sessions/revoke" {
            api_auth_session_revoke(sessions, &request)
        }
        // The pull-request import (issue #196): the open PRs of the
        // factory targets planned (and, without `dry_run`, landed as
        // queued spans) through the owner's line selection.
        else if path == "/api/pr_import" {
            api_pr_import(options, &request)
        }
        // The pipeline control plane's writes (issue #206): the
        // validated upsert and the delete-by-name.
        else if path == "/api/pipelines" {
            api_pipeline_create(options, &request)
        } else if path == "/api/pipelines/delete" {
            api_pipeline_delete(
                options,
                credential.as_ref().map(|c| c.id.as_str()),
                &request,
            )
        }
        // The schema handshake (issue #292): the client's manifest in,
        // the negotiated common ground out - a read-shaped POST, the
        // manifest route never writes.
        else if path == "/api/manifest" {
            api_manifest_handshake(&request)
        }
        // The user-state upsert (issue #297): one key's
        // compare-and-swap write inside the caller's own namespace -
        // the identity names the user, the body names the key, value
        // and the CAS token.
        else if path == "/api/questions/answer" {
            api_question_answer(options, credential.as_ref(), &request)
        } else if path == "/api/inbox/read" {
            api_inbox_read(options, credential.as_ref(), &request)
        } else if path == "/api/user_state" {
            match credential {
                Some(ref credential) => api_user_state_upsert(options, &credential.id, &request),
                None => send(
                    500,
                    serde_json::json!({"error": "authorization_state",
                        "message": "the user-state route reached dispatch without its credential"})
                    .to_string()
                    .as_bytes(),
                    "application/json; charset=utf-8",
                ),
            }
        }
        // The desktop-control channel (issue #1695): registration,
        // result report and the open-folder request (the poll is a GET).
        else if path == "/api/desktop/register" {
            api_desktop_register(options, registry, &request)
        } else if path == "/api/desktop/result" {
            api_desktop_result(options, registry, &request)
        } else if path == "/api/desktop/open-folder" {
            api_desktop_open_folder(options, registry, &request)
        }
        // The model-source switch's writes (issue #199): the confirm
        // (the atomic transaction) and the rollback (the saved
        // snapshot's restore), beside the preview POST - it plans and
        // writes nothing (the read scope, the zero-write contract).
        else if path == "/api/switch/confirm" {
            api_switch_confirm(options, &request)
        } else if path == "/api/switch/rollback" {
            api_switch_rollback(options, &request)
        } else if path == "/api/switch/preview" {
            api_switch_preview(options, &request)
        } else if path == "/api/aliases" {
            // The alias write (issue #1673): {"item", "alias"} - one
            // alias set, stamped as a span; an identical alias is a
            // no-op that returns the current value with "written": false.
            api_alias_set(options, &request)
        } else if path == "/api/aliases/clear" {
            api_alias_clear(options, &request)
        }
        // The pending-replies writes (issue #1605): submit, settle, and retry.
        else if path == "/api/pending_replies" {
            api_pending_submit(pending_replies, &request)
        } else if path == "/api/pending_replies/settle" {
            api_pending_settle(pending_replies, &request)
        } else if let Some(id) = pending_retry_id(&path) {
            api_pending_retry(pending_replies, &id, &request)
        }
        // The operation-handle writes (issue #1599): enqueue a scan or
        // view operation; the answer carries the handle, not the work.
        else if path == "/api/operations" {
            api_operations_enqueue(operations, adapters, options, &request)
        } else if path == "/api/approvals/decision"
            || path == "/api/approvals/decide"
            || path == "/api/gates/decision"
        {
            api_approval_decision(options, &request) // issue #3370
        } else if path == "/api/runs/confirm-stop"
            || path == "/api/confirm-stop"
            || path == "/api/runs/stop/confirm"
        {
            gate_confirm_stop(options, &request) // issue #3370
        } else if path == "/api/runs/stop" {
            gate_request_stop(options, &request, false) // issue #3370
        } else if path == "/api/runs/stop/ack" {
            gate_request_stop(options, &request, true)
        } else {
            send(
                501,
                b"{\"error\": \"unsupported method\"}",
                "application/json; charset=utf-8",
            )
        }
    } else if request.method != "GET" {
        // Python's BaseHTTPRequestHandler: unsupported method -> 501
        send(
            501,
            b"{\"error\": \"unsupported method\"}",
            "application/json; charset=utf-8",
        )
    } else if path == "/" || path == "/index.html" {
        // The dashboard page (issue #1644): when the build carries no
        // client, the page says the client is unavailable - loud and
        // distinguishable, never a silent empty serve.
        match &**client {
            ClientState::Unavailable { reason } => send(
                200,
                client_unavailable_page(reason).as_bytes(),
                "text/html; charset=utf-8",
            ),
            // The page carries the stamp of the client it is (issue #5041),
            // so an open tab can tell when the server serves another one.
            _ => send(
                200,
                crate::page::PAGE
                    .replacen("__SPIRAL_CLIENT__", client.version().unwrap_or(""), 1)
                    .as_bytes(),
                "text/html; charset=utf-8",
            ),
        }
    } else if path == "/favicon.png" || path == "/favicon.ico" {
        let body = favicon_bytes();
        if !body.is_empty() {
            send(200, body, "image/png")
        } else {
            send(404, b"favicon not found", "text/plain; charset=utf-8")
        }
    } else if path == "/api/lifecycle" {
        api_lifecycle(options, &query, client)
    } else if path == "/api/client" {
        // The client state (issue #1644): verified / unverified /
        // unavailable, with the version stamp when there is one.
        send(
            200,
            client.to_json().to_string().as_bytes(),
            "application/json; charset=utf-8",
        )
    } else if path == "/api/running_agents" {
        api_running_agents(options) // issue #1709
    } else if path == "/api/workitems" {
        // The field gate rides the caller's credential (issue #124):
        // every permission-mapped route computed one above, so the None
        // arm is unreachable - and fails soft (a refusal, never a
        // panic, never an ungated serialization).
        match credential {
            Some(ref credential) => api_workitems(options, credential, &query),
            None => send(
                500,
                serde_json::json!({"error": "authorization_state",
                    "message": "the work-items route reached dispatch without its credential"})
                .to_string()
                .as_bytes(),
                "application/json; charset=utf-8",
            ),
        }
    } else if path == "/api/scorecards" {
        api_scorecards(options, credential.as_ref())
    } else if path == "/api/experiments" {
        api_experiments(options)
    } else if path == "/api/metrics" {
        api_metrics(options, &query)
    } else if path == "/api/health" {
        // The readiness probe (issue #362): the trace store's open and
        // the batch read in one answer - 200 when serving is possible,
        // 503 with the cause when it is not.
        api_health(options, credential.as_ref())
    } else if path == "/api/stage_history" {
        api_stage_history(options, &query)
    } else if path == "/api/hooks" {
        api_hooks(options, &query)
    } else if path == "/api/memory" {
        api_memory(options, &query) // issue #342
    } else if path == "/api/memory/search" {
        api_memory_search(options, &query, credential.as_ref()) // issue #5220
    } else if path == "/api/notifications" {
        api_notifications(options, &query, credential.as_ref()) // issue #298
    } else if path == "/api/questions" {
        api_questions(options, credential.as_ref(), &request) // issue #4982
    } else if path == "/api/inbox" {
        api_inbox(options, credential.as_ref()) // issue #5049
    } else if path == "/api/activity" {
        api_activity(options, &query) // issue #5183
    } else if path == "/api/actions" {
        api_actions(options) // issue #207
    } else if path == "/api/aliases" {
        // The per-repo display aliases (issue #1673): the list. The
        // write rides POST /api/aliases and /api/aliases/clear above.
        api_aliases_list(options)
    } else if let Some(item) = path
        .strip_prefix("/api/aliases/")
        .and_then(|s| (!s.is_empty()).then(|| s.to_string()))
    {
        api_alias_get(options, &percent_decode(&item))
    } else if path == "/api/pending_replies" {
        // The pending-replies snapshot (issue #1605): the list of all
        // records with their current state.
        api_pending_replies_list(pending_replies)
    } else if path == "/api/operations" {
        // The operation list (issue #1599): every record with its state.
        api_operations_list(operations)
    } else if let Some(id) = operations_id(&path) {
        // One operation's status (issue #1599): the handle poll.
        api_operations_status(operations, &id)
    } else if path == "/api/reviews" {
        api_reviews(options) // issue #129
    } else if path == "/api/merge_gate" {
        api_merge_gate(options) // issue #235
    } else if path == "/api/scheduling" {
        api_scheduling(options) // issue #242
    } else if path == "/api/providers" {
        // The provider-status view (issue #352): every configured
        // factory.toml provider, probed live for its reachability and
        // model count.
        api_providers(options)
    } else if path == "/api/credits" {
        // The credit ledger view (issue #1866): account-level and per-window
        // folds, with assumptions for ambiguous-scope normalizations.
        api_credits(options, &query)
    } else if path == "/api/dora" {
        api_dora(options, &query) // issue #239
    } else if path == "/api/forecast" || path == "/api/alerts" {
        api_watchouts(options, &path, &query)
    } else if path == "/api/usage" {
        api_usage(options, &query) // issue #5127
    } else if path == "/api/skills" {
        api_skills(options, &query) // issue #5233
    } else if path == "/api/integrations" {
        api_integrations(options) // issue #209
    } else if path == "/metrics" {
        // The Prometheus exposition (issue #209): plain text over the
        // loopback the serve binds, beside the static pages' ungated
        // read policy (infrastructure scrape, not user data - and the
        // bind is loopback-enforced).
        api_metrics_text(options)
    } else if path == "/api/sessions" {
        // The session list (issue #149): the field gate rides the
        // caller's credential; `?item=` narrows one work item's
        // sessions.
        match credential {
            Some(ref credential) => api_sessions_list(options, credential, &query),
            None => send(
                500,
                serde_json::json!({"error": "authorization_state",
                    "message": "the sessions route reached dispatch without its credential"})
                .to_string()
                .as_bytes(),
                "application/json; charset=utf-8",
            ),
        }
    } else if path == "/api/work-sessions" {
        // The work-session list (issue #1646): the session-centric fleet
        // view - one session per issue, grouped by normalized repo
        // identity. Distinct from the chat-session route above.
        match credential {
            Some(ref credential) => api_work_sessions_list(options, credential, &query),
            None => send(
                500,
                serde_json::json!({"error": "authorization_state",
                    "message": "the work-sessions route reached dispatch without its credential"})
                .to_string()
                .as_bytes(),
                "application/json; charset=utf-8",
            ),
        }
    } else if let Some(session_id) = path
        .strip_prefix("/api/work-sessions/")
        .filter(|id| !id.is_empty())
    {
        // One work session's detail (issue #1646). No sub-path ever
        // collides with a `ws-…` id, so the 404 is honest.
        api_work_session_detail(options, &percent_decode(session_id))
    } else if let Some(session_id) = path
        .strip_prefix("/api/sessions/")
        .filter(|id| !id.is_empty())
    {
        // One session's detail (issue #149). `/api/sessions/close` and
        // the other write sub-paths read back as their own names - no
        // session ever carries those ids, so the 404 is honest.
        api_session_detail(options, &percent_decode(session_id))
    } else if let Some(item) = item_segment(&path, "/api/runs/", "/logs") {
        api_run_logs(options, &item, &query) // issue #124
    } else if let Some(item) = item_segment(&path, "/api/runs/", "/activity") {
        api_run_activity(options, &item, &query) // issue #5310
    } else if let Some(item) = item_segment(&path, "/api/runs/", "/result") {
        api_run_result(options, &item, &query) // issue #2033
    } else if let Some(item) = item_segment(&path, "/api/items/", "/trace") {
        api_item_trace(options, &item) // issue #124
    } else if let Some(item) = item_segment(&path, "/api/items/", "/failure-log") {
        api_item_failure_log(options, &item, &query) // issue #193
    } else if let Some(item) = item_segment(&path, "/api/items/", "/chat") {
        api_task_chat_get(options, &item) // issue #187
    } else if let Some(item) = item_segment(&path, "/api/items/", "/graph") {
        api_item_graph(options, &item) // issue #1775
    } else if let Some(item) = item_segment(&path, "/api/items/", "/diff") {
        api_item_diff(options, &item) // issue #1567
    } else if let Some(item) = item_segment(&path, "/api/items/", "/branch") {
        api_item_branch(options, &item) // issue #4687
    } else if let Some(item) = item_segment(&path, "/api/items/", "/eligibility") {
        api_item_eligibility(options, &item) // issue #1699
    } else if path == "/api/approvals" || path == "/api/gates" {
        api_approvals(options) // issue #3370
    } else if path == "/api/run-registry" || path == "/api/runs/registry" {
        api_run_registry(options)
    } else if path == "/api/triggers" {
        api_triggers(options) // issue #131
    } else if path == "/api/automations" {
        api_automations(options) // issue #1650
    } else if path == "/api/desktop/commands" {
        api_desktop_commands(options, registry) // issue #1695
    } else if path == "/api/desktop" {
        // The isolated-desktop provider's state (issue #1561): the
        // startup detection, the budgets and the live handles.
        api_desktop_state(options, desktop_manager)
    } else if path == "/api/corrupted_items" {
        api_corrupted_items(options) // issue #334
    } else if path == "/api/error_slots" {
        api_error_slots(options) // issue #334
    } else if path == "/api/factory/specs" {
        api_factory_specs_list(options) // issue #299
    } else if path == "/api/factory/outcomes" {
        api_factory_outcomes_list(options, &query) // issue #299
    } else if path == "/api/manifest" {
        api_manifest_get(options) // issue #292: the capability manifest
    } else if path == "/api/batch" {
        api_batch_list(options) // issue #264
    } else if path == "/api/pipelines" {
        api_pipelines_list(options) // issue #206
    } else if path == "/api/user_state" {
        // The caller's own key-value map (issue #297): the identity
        // names the user, `?ns=` narrows the answer's namespaces.
        match credential {
            Some(ref credential) => api_user_state_get(options, &credential.id, &query),
            None => send(
                500,
                serde_json::json!({"error": "authorization_state",
                    "message": "the user-state route reached dispatch without its credential"})
                .to_string()
                .as_bytes(),
                "application/json; charset=utf-8",
            ),
        }
    } else if let Some((name, status_wanted)) = pipeline_read_route(&path) {
        // The pipeline control-plane reads (issue #206): one
        // definition or its live loop fold - the `/status` suffix
        // picks the fold.
        if status_wanted {
            api_pipeline_status(options, &name, &query)
        } else {
            api_pipeline_get(options, &name)
        }
    } else if let Some(batch_id) = batch_read_id(&path) {
        // The batch status / export reads (issue #264); the export
        // suffix picks the JSONL body shape.
        if path.ends_with("/export") {
            api_batch_export(options, &batch_id)
        } else {
            api_batch_status(options, &batch_id, &query)
        }
    } else if path == "/api/outbox" {
        api_outbox(options) // issue #1594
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

/// Extract a run title from spans (issue #1841).
/// Looks for title in queued or event_seen span attrs, truncates to 60 UTF-16 units.
fn extract_run_title(spans: &[Span]) -> Option<String> {
    for span in spans {
        if let Some(Value::String(title)) = span.attrs.get("title") {
            let (truncated, _) = display::truncate_utf16(title, 60);
            return Some(truncated);
        }
        if let Some(Value::String(body)) = span.attrs.get("body") {
            let (truncated, _) = display::truncate_utf16(body, 60);
            return Some(truncated);
        }
    }
    None
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    /// The secret the fixture bodies carry (the openai token shape).
    const SECRET: &str = "sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6";

    /// Issue #304: a JSON response body that serialises a secret is
    /// scrubbed at the boundary and the document itself survives -
    /// quotes, escapes and neighbouring values are not in any token
    /// charset.
    #[test]
    fn a_json_body_redacts_its_secret_and_stays_json() {
        let body = format!(r#"{{"error":"401 for key {SECRET}","ok":false}}"#);
        let redacted = redact_body(body.as_bytes(), "application/json; charset=utf-8");
        let redacted = String::from_utf8(redacted).unwrap_or_default();
        assert!(
            redacted.contains(spiral_core::redact::REDACTED),
            "the body: {redacted:?}"
        );
        assert!(!redacted.contains("Q1w2E3r4T5y6"), "the body: {redacted:?}");
        assert_eq!(redacted, r#"{"error":"401 for key [REDACTED]","ok":false}"#);
    }

    /// The same pass over the `text/plain` spelling (the run-log
    /// route's content type): the log line scrubs, its neighbours stay.
    #[test]
    fn a_plain_text_body_redacts_secrets() {
        let body = format!("auth refused for {SECRET}\nplain line\n");
        let redacted = redact_body(body.as_bytes(), "text/plain; charset=utf-8");
        assert_eq!(
            String::from_utf8(redacted).unwrap_or_default(),
            "auth refused for [REDACTED]\nplain line\n"
        );
    }

    /// Responses outside the free-form types pass through
    /// byte-identical: the ndjson trace download (its spans are already
    /// redacted at the write), an HTML console asset, and an
    /// undecodable byte stream (not free-form text).
    #[test]
    fn other_content_types_pass_through_byte_identical() {
        let body = format!("item#0\t\"error\":\"401 for {SECRET}\"\n");
        for ctype in [
            "application/x-ndjson; charset=utf-8",
            "text/html; charset=utf-8",
        ] {
            assert_eq!(
                redact_body(body.as_bytes(), ctype),
                body.as_bytes(),
                "{ctype} passes through"
            );
        }
        // An undecodable body under a JSON content type passes through
        // whole: it is not free-form text, and a byte-wise scan is
        // exactly what would corrupt it.
        let mut binary = format!("401 for {SECRET}").into_bytes();
        binary.push(0xFF);
        binary.push(0xFE);
        assert_eq!(
            redact_body(&binary, "application/json; charset=utf-8"),
            binary,
            "undecodable body passes through"
        );
    }

    /// The full response shape: `send_extra` writes the scrubbed body
    /// with the declared length matching the body it actually wrote -
    /// redaction happens before the length is computed, and the
    /// declared count matches the redacted bytes (whatever the #292
    /// envelope added).
    #[test]
    fn a_sent_json_response_carries_the_redacted_length() {
        let body = format!(r#"{{"error":"401 for {SECRET}"}}"#);
        let sent = send(500, body.as_bytes(), "application/json; charset=utf-8");
        let text = String::from_utf8(sent.clone()).unwrap_or_default();
        let mut parts = text.splitn(2, "\r\n\r\n");
        let head = parts.next().unwrap_or("");
        let body_text = parts.next().unwrap_or("");
        let header_length = head
            .split("\r\n")
            .find(|line| line.starts_with("Content-Length: "))
            .and_then(|line| {
                line.trim_start_matches("Content-Length: ")
                    .parse::<usize>()
                    .ok()
            })
            .unwrap_or(0);
        let wrote = sent.len() - head.len() - 4;
        assert!(text.contains("[REDACTED]") && !text.contains("Q1w2E3r4T5y6"));
        assert_eq!(header_length, wrote, "the header: {head:?}");
        assert_eq!(header_length, body_text.len(), "the body: {body_text:?}");
    }
}

/// The run-stream cancellation at the loopback seam (issue #3915): real
/// loopback sockets, the real writer thread, the serve side's own
/// disconnect release.
#[cfg(test)]
mod run_stream_tests {
    use super::*;

    /// A disconnecting client stops its stream: the writer thread
    /// observes the dead socket at its next drain and releases the
    /// session - no live subscription is left behind, and the pipeline
    /// stays open for a fresh one.
    #[test]
    fn a_dead_peer_releases_its_run_stream_subscription() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|error| format!("the loopback listener: {error}"));
        let listener = match listener {
            Ok(listener) => listener,
            Err(report) => panic!("{report}"),
        };
        let port = listener.local_addr().map(|addr| addr.port()).unwrap_or(0);
        if port == 0 {
            panic!("the loopback listener answered no port");
        }
        let pipeline = RunEventPipeline::create("masoudghanbarii/spiral#41", 8);
        // The client connects; the serve side accepts and registers the
        // writer thread the registration would spawn.
        let connect = std::net::TcpStream::connect(("127.0.0.1", port))
            .map_err(|error| format!("the client socket: {error}"));
        let client = match connect {
            Ok(client) => client,
            Err(report) => panic!("{report}"),
        };
        let accept = listener
            .accept()
            .map_err(|error| format!("the serve socket: {error}"));
        let (server, _) = match accept {
            Ok(accepted) => accepted,
            Err(report) => panic!("{report}"),
        };
        let server = Arc::new(Mutex::new(server));
        let acquired = pipeline.acquire("conn-1", None);
        let Acquired::Active { writer, replay } = acquired else {
            panic!("expected an active writer on the fresh session");
        };
        if !replay.is_empty() {
            panic!("a fresh session replays nothing");
        }
        spawn_event_writer(pipeline.clone(), writer, &server);
        assert_eq!(pipeline.subscriptions(), 1);
        pipeline.publish(KIND_HEALTH, serde_json::json!({ "tick": 0 }), false);
        // The client disconnects: the socket is gone from its side.
        let shutdown = client
            .shutdown(std::net::Shutdown::Both)
            .map_err(|error| format!("the client's disconnect: {error}"));
        match shutdown {
            Ok(()) => {}
            Err(report) => panic!("{report}"),
        }
        drop(client);
        // One more event forces the writer's next drain onto the dead
        // socket: the first write may still land in the kernel's socket
        // buffer (a close is a FIN, not a reset), so publish within the
        // bounded window until the writer's drain observes the dead
        // peer and the serve side's release runs.
        let deadline = std::time::Instant::now() + Duration::from_millis(6000);
        while pipeline.subscriptions() != 0 {
            if std::time::Instant::now() > deadline {
                panic!(
                    "the dead peer's subscription is still live after the bounded wait \
                     ({} left)",
                    pipeline.subscriptions()
                );
            }
            let _ = pipeline.publish(KIND_HEALTH, serde_json::json!({ "tick": 1 }), false);
            std::thread::sleep(Duration::from_millis(150));
        }
        // The release leaves the run stream itself intact: producers
        // keep streaming (a cancel is the consumer's contract only).
        assert_eq!(
            pipeline.publish(KIND_HEALTH, serde_json::json!({ "tick": 2 }), false),
            spiral_core::run_events::PublishOutcome::Buffered
        );
    }
}

#[cfg(test)]
mod event_stamp_tests {
    use super::*;

    fn span(kind: &str, ts: &str) -> Span {
        Span::new(
            span_id("test", kind),
            ts.to_string(),
            None,
            Some(1),
            Stage::Run,
            kind,
            "test",
            "test",
            Default::default(),
        )
    }

    /// The `ts` of every event one watcher poll publishes, as a client
    /// reading `delay` late gets it.
    fn stamps(spans: &[&[Span]], delay: Duration) -> Vec<(String, String)> {
        struct Wire(Vec<u8>);
        impl Transport for Wire {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
                self.0.extend_from_slice(bytes);
                Ok(())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let pipeline = RunEventPipeline::create("o/r#1", 8);
        let Acquired::Active { mut writer, .. } = pipeline.acquire("s", None) else {
            return Vec::new();
        };
        let mut previous = SeenItems::new();
        for poll in spans {
            publish_item_events(&pipeline, poll, &mut previous);
        }
        std::thread::sleep(delay);
        let mut wire = Wire(Vec::new());
        let _ = writer.drain(&mut wire);
        String::from_utf8_lossy(&wire.0)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .map(|frame| {
                let text = |key: &str| frame[key].as_str().unwrap_or_default().to_string();
                (text("kind"), text("ts"))
            })
            .collect()
    }

    /// Issue #5323: events carry the stored spans' instants - not the
    /// read time, and the same after a restart. A state event names the
    /// span that entered the state, not a newer one in the same poll.
    #[test]
    fn events_carry_the_stored_span_stamp() {
        let spans = [
            span("queued", "2026-01-01T00:00:01Z"),
            span("run_started", "2026-01-01T00:00:05Z"),
            span("run_progress", "2026-01-01T00:00:09Z"),
            span("run_note", "2026-01-01T00:00:12Z"),
        ];
        let polls: [&[Span]; 3] = [&spans[..1], &spans[..3], &spans];
        let want = [
            (KIND_STATE, "2026-01-01T00:00:01Z"),
            (KIND_STATE, "2026-01-01T00:00:05Z"),
            (KIND_SPAN, "2026-01-01T00:00:12Z"),
        ]
        .map(|(kind, ts)| (kind.to_string(), ts.to_string()));
        assert_eq!(stamps(&polls, Duration::ZERO), want);
        assert_eq!(stamps(&polls, Duration::from_millis(1100)), want);
    }
}

#[cfg(test)]
mod fleet_finish_tests {
    use super::*;

    /// The work-items controls read a fleet day again only once it grew.
    #[test]
    fn an_unchanged_fleet_day_is_not_read_again() -> std::io::Result<()> {
        use std::io::Write as _;
        let home = std::env::temp_dir().join(format!("spiral-fleet-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let day = home.join("traces").join("_fleet");
        std::fs::create_dir_all(&day)?;
        let finish = |run: u64| {
            let span = Span::new(
                spiral_core::span::span_id("spiral", &format!("finish-{run}")),
                "2026-01-01T00:00:01+00:00".to_string(),
                None,
                Some(run),
                spiral_core::span::Stage::Run,
                "run_finished",
                "spiral",
                "test",
                Default::default(),
            );
            format!("{}\n", spiral_core::span::to_line(&span))
        };
        let path = day.join("2026-01-01.jsonl");
        std::fs::write(&path, finish(1))?;
        let reader = TraceStoreReader::open(&home);
        let mut cache = FleetFinishes::default();
        assert!(cache.by_run(&home, &reader).contains_key(&1));
        assert!(cache.by_run(&home, &reader).contains_key(&1));
        assert_eq!(cache.reads, 1);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(finish(2).as_bytes())?;
        assert!(cache.by_run(&home, &reader).contains_key(&2));
        assert_eq!(cache.reads, 2);
        std::fs::remove_dir_all(&home)
    }
}

#[cfg(test)]
mod run_owner_tests {
    use super::*;

    #[test]
    fn owners_are_the_ledgers_records_of_running_items_only() -> std::io::Result<()> {
        let home = tempfile::tempdir()?;
        let ledger = spiral_store::run_ownership::OwnershipStore::new(home.path());
        let item = |issue| spiral_core::span::ItemRef {
            owner: "o".into(),
            repo: "r".into(),
            issue,
        };
        ledger.claim(&item(1), "7", Some("worker-a"), None, 0)?;
        ledger.claim(&item(2), "3", None, None, 0)?;
        let running = [spiral_core::running::RunningAgent {
            agent_id: item(1).to_string(),
            run_id: 7,
            started_at: None,
            phase: "building".into(),
            elapsed_s: None,
        }];
        let owners = run_owners(home.path(), &running);
        assert_eq!(
            owners,
            serde_json::json!([{
                "item": "o/r#1",
                "run": "7",
                "epoch": 1,
                "holder": "worker-a",
                "claimed_iso": "1970-01-01T00:00:00+00:00",
            }])
        );
        // Reading claimed nothing.
        assert_eq!(ledger.load()?.items.len(), 2);

        std::fs::write(home.path().join("ownership/items.json"), "{")?;
        assert_eq!(run_owners(home.path(), &running), Value::Null);
        Ok(())
    }
}

/// Issue #1641: streamed WebSocket events (including error/failure payloads
/// and replay frames sharing `SocketTransport`) pass the scrubber before
/// framing, keeping valid JSON inside each frame.
#[cfg(test)]
mod filled_values_stream_tests {
    use super::*;
    use spiral_core::filled_values::{Scrubber, DEFAULT_MIN_FRAGMENT_LEN};
    use spiral_core::redact::REDACTED;

    #[test]
    fn json_response_boundary_redacts_title_url_and_error_values() -> Result<(), String> {
        let secret = "ServeBodySecret-76543210fedcbaZ";
        let scrubber = Scrubber::new([secret], DEFAULT_MIN_FRAGMENT_LEN);

        let body = serde_json::json!({
            "title": format!("Page title {secret}"),
            "window_title": format!("Window title: {secret}"),
            "url": format!("https://example.test/path?q={secret}"),
            "error": format!("panic while holding {secret}"),
            "ok": false,
        })
        .to_string();
        let body_part = String::from_utf8(redact_body_with(
            body.as_bytes(),
            "application/json; charset=utf-8",
            Some(&scrubber),
        ))
        .map_err(|e| format!("utf8 response: {e:?}"))?;
        assert!(
            !body_part.contains(secret),
            "JSON response leaked secret: {body_part}"
        );
        assert!(
            !body_part.contains("ServeBodySecret"),
            "fragment leaked: {body_part}"
        );
        assert!(body_part.contains(REDACTED), "marker missing: {body_part}");
        let parsed: Value =
            serde_json::from_str(&body_part).map_err(|e| format!("valid JSON: {e:?}"))?;
        assert_eq!(parsed["ok"], Value::Bool(false));
        Ok(())
    }

    #[test]
    fn streamed_websocket_events_and_error_frames_redact_live_values() -> Result<(), String> {
        let secret = "WsStreamSecret-abcdef0123456789Z";
        let scrubber = Scrubber::new([secret], DEFAULT_MIN_FRAGMENT_LEN);

        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("loopback listener: {e:?}"))?;
        let port = listener.local_addr().map_err(|e| format!("{e:?}"))?.port();
        let mut client = TcpStream::connect(("127.0.0.1", port))
            .map_err(|e| format!("client connect: {e:?}"))?;
        let (server, _) = listener.accept().map_err(|e| format!("accept: {e:?}"))?;
        let socket = Arc::new(Mutex::new(server));
        let mut transport = SocketTransport {
            socket,
            scrubber: Some(scrubber),
        };

        let title_line = serde_json::json!({
            "kind": "tool_output",
            "title": format!("window {secret}"),
            "url": format!("https://example.test/page?token={secret}"),
        })
        .to_string();
        let error_line = serde_json::json!({
            "kind": "run_failed",
            "error": format!("stack trace echoed {secret}"),
        })
        .to_string();
        let batch = format!("{title_line}\n{error_line}\n");
        transport
            .write(batch.as_bytes())
            .map_err(|e| format!("transport write: {e:?}"))?;
        transport
            .flush()
            .map_err(|e| format!("transport flush: {e:?}"))?;

        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| format!("{e:?}"))?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        let first = client
            .read(&mut buf)
            .map_err(|e| format!("first read: {e:?}"))?;
        raw.extend_from_slice(&buf[..first]);

        let mut payloads = Vec::new();
        let mut i = 0usize;
        while payloads.len() < 2 {
            while i + 2 > raw.len() {
                let n = client
                    .read(&mut buf)
                    .map_err(|e| format!("more header bytes: {e:?}"))?;
                assert!(n > 0, "socket closed mid-frame");
                raw.extend_from_slice(&buf[..n]);
            }
            assert_eq!(raw[i] & 0x0f, 0x1, "expected a websocket text frame");
            let mut len = (raw[i + 1] & 0x7f) as usize;
            let mut header = 2usize;
            if len == 126 {
                while i + 4 > raw.len() {
                    let n = client
                        .read(&mut buf)
                        .map_err(|e| format!("len16 bytes: {e:?}"))?;
                    assert!(n > 0, "socket closed in len16");
                    raw.extend_from_slice(&buf[..n]);
                }
                len = u16::from_be_bytes([raw[i + 2], raw[i + 3]]) as usize;
                header = 4;
            } else if len == 127 {
                panic!("unexpected 64-bit frame length in test");
            }
            while i + header + len > raw.len() {
                let n = client
                    .read(&mut buf)
                    .map_err(|e| format!("payload bytes: {e:?}"))?;
                assert!(n > 0, "socket closed mid-payload");
                raw.extend_from_slice(&buf[..n]);
            }
            payloads.push(
                String::from_utf8(raw[i + header..i + header + len].to_vec())
                    .map_err(|e| format!("utf8 frame payload: {e:?}"))?,
            );
            i += header + len;
        }

        assert_eq!(payloads.len(), 2, "expected two event frames: {payloads:?}");
        for payload in &payloads {
            assert!(
                !payload.contains(secret),
                "stream frame leaked secret: {payload}"
            );
            assert!(
                !payload.contains("WsStreamSecret"),
                "stream fragment leaked: {payload}"
            );
            assert!(
                payload.contains(REDACTED),
                "marker missing in frame: {payload}"
            );
            serde_json::from_str::<Value>(payload)
                .map_err(|e| format!("frame stays valid JSON: {e:?}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod gate_api_tests {
    use super::*;
    use std::fs;

    fn test_options(home: &std::path::Path) -> Options {
        Options {
            home: home.to_string_lossy().into_owned(),
            ..Options::empty()
        }
    }

    fn post(path: &str, body: &Value) -> Request {
        Request {
            method: "POST".into(),
            path: path.into(),
            body: body.to_string().into_bytes(),
            too_large: false,
            headers: Vec::new(),
        }
    }

    fn body_json(resp: &[u8]) -> Value {
        let text = String::from_utf8_lossy(resp);
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, b)| b)
            .or_else(|| text.split_once("\n\n").map(|(_, b)| b))
            .unwrap_or(&text);
        serde_json::from_str(body).unwrap_or_else(|e| panic!("bad JSON body {body:?}: {e}"))
    }

    fn claim_outer(
        r: std::io::Result<
            Result<spiral_store::run_registry::RunEntry, spiral_store::run_registry::RunEntry>,
        >,
    ) -> Result<
        Result<spiral_store::run_registry::RunEntry, spiral_store::run_registry::RunEntry>,
        Box<dyn std::error::Error>,
    > {
        Ok(r.map_err(|e| format!("registry io error: {e}"))?)
    }

    fn claim_one(
        r: std::io::Result<
            Result<spiral_store::run_registry::RunEntry, spiral_store::run_registry::RunEntry>,
        >,
    ) -> Result<spiral_store::run_registry::RunEntry, Box<dyn std::error::Error>> {
        Ok(r.map_err(|e| format!("registry io error: {e}"))?
            .map_err(|e| format!("claim blocked: {e:?}"))?)
    }

    #[test]
    fn approval_routes_permissioned_and_handlers_work() -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            route_permission("GET", "/api/approvals", "")
                .ok_or("missing route permission")?
                .action,
            "read"
        );
        assert_eq!(
            route_permission("POST", "/api/approvals/decision", "")
                .ok_or("missing route permission")?
                .action,
            "write"
        );
        assert_eq!(
            route_permission("POST", "/api/runs/confirm-stop", "")
                .ok_or("missing route permission")?
                .resource,
            "runs"
        );

        let serial = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| format!("clock: {e}"))?
            .as_nanos();
        let home =
            std::env::temp_dir().join(format!("spiral-gate-api-{}-{serial}", std::process::id()));
        fs::create_dir_all(&home)?;
        let options = test_options(&home);

        let mgr = GateManager::new(&home);
        let gate = mgr.open_gate(&GatePrompt::new("acme/app#501", "deploy to prod"))?;
        let list = body_json(&api_approvals(&options));
        assert_eq!(
            list["approvals"].as_array().ok_or("expected array")?.len(),
            1
        );

        let decision_resp = body_json(&api_approval_decision(
            &options,
            &post(
                "/api/approvals/decision",
                &serde_json::json!({"item": "acme/app#501", "decision": "approve"}),
            ),
        ));
        assert_eq!(decision_resp["ok"], true, "{decision_resp}");
        let answer_text = fs::read_to_string(&gate.answers_file)?;
        assert!(
            answer_text.contains("approve"),
            "API must write operator decision to answers file: {answer_text}"
        );
        let store = TraceStore::open(&home)?;
        let item_ref = ItemRef::parse("acme/app#501").map_err(|e| format!("item ref: {e:?}"))?;
        assert_eq!(
            state::fold(&store.read_item(&item_ref).spans).state,
            Some(spiral_core::state::ItemState::Building)
        );

        let registry = RunRegistry::shared(&home).map_err(|e| format!("registry: {e}"))?;
        claim_one(registry.claim("acme/app#502", "stale-1", Some(888_888), epoch_now()))?;
        registry.recover_stale(|_| false, epoch_now());
        assert!(claim_outer(registry.claim("acme/app#502", "dup", None, epoch_now()))?.is_err());

        let wp = workitems_payload(&options.home);
        let row = wp["items"]
            .as_array()
            .ok_or("expected items array")?
            .iter()
            .find(|r| r["item"] == "acme/app#502")
            .ok_or("stale run item surfaced in workitems payload")?;
        assert_eq!(row["stale"], true);
        assert_eq!(row["state"], "stale");

        claim_one(registry.claim("acme/app#503", "stop-1", Some(777), epoch_now()))?;
        let stop_resp = body_json(&gate_request_stop(
            &options,
            &post(
                "/api/runs/stop",
                &serde_json::json!({"item": "acme/app#503"}),
            ),
            false,
        ));
        assert_eq!(stop_resp["ok"], true);
        assert_eq!(stop_resp["run"]["stop_pending"], true);
        let wp2 = workitems_payload(&options.home);
        let row2 = wp2["items"]
            .as_array()
            .ok_or("expected items array")?
            .iter()
            .find(|r| r["item"] == "acme/app#503")
            .ok_or("expected stop-pending row")?;
        assert_eq!(row2["stop_pending"], true);
        assert!(claim_outer(registry.claim("acme/app#503", "new", None, epoch_now()))?.is_err());

        let cs = body_json(&gate_confirm_stop(
            &options,
            &post(
                "/api/runs/confirm-stop",
                &serde_json::json!({"item": "acme/app#502"}),
            ),
        ));
        assert_eq!(cs["ok"], true);
        assert_eq!(cs["cleared"], true);
        assert!(claim_outer(registry.claim("acme/app#502", "fresh", None, epoch_now()))?.is_ok());

        let _ = fs::remove_dir_all(&home);
        Ok(())
    }
}
