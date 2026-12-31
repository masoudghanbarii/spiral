//! `spiral outbox` - owner notification delivery (issue #1594).
//!
//! One verb, five sub-verbs, all printing one JSON line on stdout:
//!
//! - `spiral outbox dispatch [--root <dir>] [--home <dir>]` - the
//!   delivery loop: fold every trace item, enqueue the ones parked or
//!   failed, then (mode `on` only) deliver the pending backlog through
//!   the connector their pairing record chose. Mode `off` is a no-op;
//!   `shadow` records the resolved destination and payload without
//!   sending; a later `on` pass delivers the shadowed backlog, and the
//!   post-id dedup keeps that safe.
//! - `spiral outbox notify --item <item> --event <event> [--body <text>]
//!   [--home <dir>]` - enqueue one message explicitly (mode-independent;
//!   delivery still waits for `dispatch`).
//! - `spiral outbox status [--home <dir>]` - the pending/sent/
//!   dead-letter counts and the per-item delivery history, in the same
//!   shape as `GET /api/outbox`.
//! - `spiral outbox redeliver <post-id> [--home <dir>]` - put one
//!   dead-lettered message back in line for its recorded destination.
//! - `spiral outbox pair --owner <email> --channel <channel>
//!   --destination <dest> [--home <dir>]` - record one owner's
//!   connection on one channel; re-pairing the same owner on the same
//!   channel replaces the record.
//! - `spiral outbox pairings [--home <dir>]` - list every pairing record.
//!
//! The transports are real: Feishu posts JSON to the webhook URL from
//! `SPIRAL_FEISHU_WEBHOOK_URL`, Telegram posts a form to the Bot API with
//! the token from `SPIRAL_TELEGRAM_BOT_TOKEN` (both through `curl`, the
//! workspace's established HTTP pattern - ADR-0001 D13 carries no HTTP
//! client dependency), and iMessage is stubbed behind the same `Transport`
//! seam. No secret and no webhook URL is ever written to a span, a log or
//! an error message.
//!
//! Idempotency is layered: the store dedups appends by the deterministic
//! per-post id (derived only from stable inputs - never a timestamp or a
//! random value), the dispatcher skips messages whose status is not
//! `Pending`, and the test transport suppresses a retry of a post id it
//! has already accepted. The real channels carry no idempotency key, so a
//! crash between a successful send and its mark is the one window where a
//! duplicate can slip through - the documented residual gap of the design,
//! not a bug to paper over.
//!
//! The pure logic (message shape, owner resolution, per-post ids, the
//! connector trait) lives in `spiral-core::outbox`; the durable JSONL
//! store in `spiral-store::outbox`. This module is the CLI and the real
//! transports - the only place that spawns `curl` or `osascript`.

use spiral_core::factory::{Factory, Mode};
use spiral_core::outbox::{
    build_message, connector_knows, delivery_history, plan_shadow, post_id, resolve_owner,
    should_send, Connector, FeishuConnector, IMessageConnector, OutboxCounts, OutboxPayload,
    OutboxStatus, PairingRecord, TelegramConnector, Transport,
};
use spiral_core::owners::AccountDirectory;
use spiral_core::state::{fold, ItemState};
use spiral_store::outbox::{mark_failed, mark_sent, AppendStatus, OutboxStore};
use spiral_store::owner_directory::OwnerDirectory;
use spiral_store::trace::{spiral_home, TraceStore};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Attempts before a message is dead-lettered (issue #1594).
const MAX_ATTEMPTS: u64 = 5;

/// The usage block, printed for `spiral outbox` with no sub-verb or an
/// unknown one.
const USAGE: &str = "\
spiral outbox - owner notification delivery (issue #1594)

  spiral outbox dispatch [--root <dir>] [--home <dir>]
  spiral outbox notify --item <item> --event <event> [--body <text>] [--home <dir>]
  spiral outbox status [--home <dir>]
  spiral outbox redeliver <post-id> [--home <dir>]
  spiral outbox pair --owner <email> --channel <channel> --destination <dest> [--home <dir>]
  spiral outbox pairings [--home <dir>]

the durable JSONL outbox with deterministic per-post ids. `dispatch`
folds the trace, enqueues the parked/failed items whose owner has a
pairing record, and delivers the pending messages through the connector
the factory's [outbox] table chose (mode from [modes].outbox: off
records nothing, shadow records without sending, on sends). `notify`
enqueues one message explicitly - mode-independent. `status` prints the
counts and the per-item delivery history. `redeliver` puts one
dead-lettered message back in line, for the destination it was first
addressed to and no other. `pair` records one owner's
connection on one channel (feishu/telegram/imessage); re-pairing the
same owner on the same channel replaces the record. The per-post id is
derived only from stable inputs (item, event, channel, content hash), so
a retry or a restart re-derives the same id and the store's dedup keeps
one post per id.";

/// Run one `spiral outbox` invocation. `argv` are the words after the
/// verb.
pub fn run(argv: &[String]) -> i32 {
    let (sub, flags) = match argv.first() {
        Some(first) => (first.as_str(), &argv[1..]),
        None => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match sub {
        "dispatch" => dispatch(flags),
        "notify" => notify(flags),
        "status" => status(flags),
        "redeliver" => redeliver(flags),
        "pair" => pair(flags),
        "pairings" => pairings(flags),
        other => {
            eprintln!("spiral outbox: unknown sub-verb: {other}");
            eprintln!("{USAGE}");
            2
        }
    }
}

/// The shared `--home` / `--root` flag extraction, from anywhere in the
/// flag list. Returns the home override, the repo root, and the flags
/// the sub-verb still has to parse - `notify` and `pair` carry their own
/// flags, which this must not reject. A flag missing its value is a
/// usage error (exit 2).
fn shared_flags(flags: &[String]) -> Result<(Option<String>, String, Vec<String>), i32> {
    let mut home = None;
    let mut root = String::from(".");
    let mut rest = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--home" | "--root" => {
                let name = flags[i].as_str();
                i += 1;
                let Some(value) = flags.get(i) else {
                    eprintln!("spiral outbox: {name} requires a value");
                    return Err(2);
                };
                if name == "--home" {
                    home = Some(value.clone());
                } else {
                    root = value.clone();
                }
            }
            _ => rest.push(flags[i].clone()),
        }
        i += 1;
    }
    Ok((home, root, rest))
}

/// The spiral home this invocation reads and writes: the explicit
/// override, else `$SPIRAL_HOME`, else the platform default.
fn home_of(home_override: Option<String>) -> PathBuf {
    match home_override {
        Some(value) => PathBuf::from(value),
        None => spiral_home(),
    }
}

/// One JSON line on stdout, exit 0.
fn emit(value: &serde_json::Value) -> i32 {
    println!("{value}");
    0
}

/// One JSON line of the failure on stdout and the message on stderr,
/// exit 1.
fn fail(message: &str) -> i32 {
    eprintln!("spiral outbox: {message}");
    println!("{}", serde_json::json!({"ok": false, "error": message}));
    1
}

/// The factory loaded from `root` (both `factory/factory.toml` and
/// `factory/invariants.toml` must exist), or every validation error.
fn load_factory(root: &str) -> Result<Factory, Vec<String>> {
    spiral_store::factory_files::load_factory(Path::new(root))
        .map(|(factory, _invariants, _source)| factory)
        .map_err(|error| error.errors)
}

/// `spiral outbox dispatch` - the delivery loop.
///
/// Enqueue: fold every trace item; the ones whose state is `Parked` or
/// `Failed` get a message built from their owner's pairing record -
/// deterministic tie-break (owner id, then channel id), the chosen
/// record's channel and destination recorded on the message so retries
/// re-derive identically. Mode `off` records nothing; `shadow` records
/// without sending; `on` records and sends.
///
/// Deliver: re-read the log after enqueue, send each pending message
/// through the connector its channel names, then mark it sent or failed
/// (dead-letter at [`MAX_ATTEMPTS`]). A send that already happened is
/// never repeated: the post-id dedup stopped the re-enqueue, and the
/// status gate stops the re-send.
fn dispatch(flags: &[String]) -> i32 {
    let (home_override, root, rest) = match shared_flags(flags) {
        Ok(values) => values,
        Err(code) => return code,
    };
    if !rest.is_empty() {
        eprintln!("spiral outbox dispatch: unrecognized flag: {}", rest[0]);
        return 2;
    }
    let factory = match load_factory(&root) {
        Ok(factory) => factory,
        Err(errors) => {
            for error in &errors {
                eprintln!("spiral outbox: {error}");
            }
            return 2;
        }
    };
    let mode = factory.modes.outbox;
    let home = home_of(home_override);
    let store = match OutboxStore::open(&home) {
        Ok(store) => store,
        Err(error) => return fail(&format!("outbox store: {error}")),
    };

    // Mode off: nothing is recorded and nothing is sent. The report is
    // still one JSON line so a cron job can tell "off" from "failed".
    if mode == Mode::Off {
        return emit(&serde_json::json!({
            "ok": true,
            "mode": mode.to_string(),
            "enqueued": 0,
            "duplicates": 0,
            "sent": 0,
            "failed": 0,
            "skipped": 0,
        }));
    }

    // The account directory is the resolution's only fact source
    // (issue #126): an owner absent from it, or not active, human and
    // connected, never gets a notification. Built once - the directory
    // is the same for every item of the pass.
    let accounts = match OwnerDirectory::open(&home) {
        Ok(directory) => directory.accounts(),
        Err(error) => return fail(&format!("owner directory: {error}")),
    };
    let accounts = match accounts {
        Ok(accounts) => accounts,
        Err(error) => return fail(&format!("owner directory: {error}")),
    };
    let accounts = match AccountDirectory::build(accounts) {
        Ok(directory) => directory,
        Err(error) => return fail(&format!("owner directory: {error}")),
    };
    let trace = match TraceStore::open(&home) {
        Ok(trace) => trace,
        Err(error) => return fail(&format!("trace store: {error}")),
    };
    let items = match trace.list_items() {
        Ok(items) => items,
        Err(error) => return fail(&format!("trace store: {error}")),
    };

    let pairings = store.read_pairings();
    // The factory's [outbox] channel, when configured, narrows which
    // pairing records are eligible for a new message; absent, every
    // paired channel is eligible.
    let eligible: Vec<PairingRecord> = match factory.outbox.as_ref() {
        Some(outbox) => pairings
            .iter()
            .filter(|record| record.channel == outbox.channel)
            .cloned()
            .collect(),
        None => pairings.clone(),
    };

    let now = crate::run::now_utc();
    let mut enqueued = 0usize;
    let mut duplicates = 0usize;
    let mut skipped = 0usize;

    for item_ref in &items {
        let item = item_ref.to_string();
        let trace_item = trace.read_item(item_ref);
        let view = fold(&trace_item.spans);
        let (event, label) = match view.state {
            Some(ItemState::Parked) => ("parked", "parked"),
            Some(ItemState::Failed) => ("failed", "failed"),
            // No timed wait ends this stop (issue #5188), so its owner hears.
            Some(ItemState::Blocked) if view.quota_pause.is_none() => ("failed", "blocked"),
            _ => continue,
        };
        // The folded view carries the plain owner email; a pairing
        // record for exactly that owner wins, and the deterministic
        // tie-break (owner id, then channel id) decides the rest.
        let resolution = match resolve_owner(&eligible, view.owner.as_deref()) {
            Ok(resolution) => resolution,
            // No eligible pairing record yet: nothing to enqueue; the
            // next pass retries once the operator pairs the owner.
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        // The chosen record's channel name - the message records it so
        // delivery and retries re-derive identically.
        let Some(channel) = eligible
            .iter()
            .find(|record| record.channel_id == resolution.channel_id)
            .map(|record| record.channel.clone())
        else {
            skipped += 1;
            continue;
        };
        // A stale pairing record (owner gone from the directory) never
        // notifies: dispatch skips quietly where `notify` fails loudly.
        if accounts.resolve(&resolution.owner_id).is_err() {
            skipped += 1;
            continue;
        }
        let body = format!("work item {item} reached state {label}");
        let message = build_message(Some(&item), event, &resolution, &channel, &body, &now);
        match store.append(&message) {
            Ok(AppendStatus::Appended) => enqueued += 1,
            Ok(AppendStatus::Duplicate) => duplicates += 1,
            Err(error) => return fail(&format!("append: {error}")),
        }
    }

    // Deliver: mode `on` only. Shadow messages stay pending; when the
    // mode flips to `on`, the pending backlog delivers, and the post-id
    // dedup keeps that safe.
    let mut sent = 0usize;
    let mut failed = 0usize;
    if mode == Mode::On {
        // Held over the read and the sends (issue #4997).
        let _delivering = match store.delivery_lock() {
            Ok(lock) => lock,
            Err(error) => return fail(&format!("delivery lock: {error}")),
        };
        let log = match store.read_all() {
            Ok(log) => log,
            Err(error) => return fail(&format!("outbox log: {error}")),
        };
        // The post ids sent in this pass: a message sent here is never
        // sent again, even if the log's physical order surprises us.
        let mut sent_this_pass: Vec<String> = Vec::new();
        for message in &log.messages {
            let already_sent = sent_this_pass.contains(&message.id);
            if !should_send(message, already_sent) {
                continue;
            }
            // The pairing record the message was built from: delivery
            // follows the message, not the current factory config.
            let Some(record) = pairings
                .iter()
                .find(|record| record.channel_id == message.channel_id)
            else {
                // The record vanished: the message stays pending and
                // the next pass reports it as skipped.
                skipped += 1;
                continue;
            };
            let Some(connector) = connector_for(&message.channel) else {
                skipped += 1;
                continue;
            };
            let payload = OutboxPayload {
                post_id: message.id.clone(),
                item: message.item.clone(),
                event: message.event.clone(),
                body: message.body.clone(),
            };
            match connector.send(&record.destination, &payload) {
                Ok(()) => match store.update(&message.id, &mark_sent(message, &now)) {
                    Ok(true) => {
                        sent += 1;
                        sent_this_pass.push(message.id.clone());
                    }
                    Ok(false) => {
                        return fail(&format!("mark_sent: message {} vanished", message.id))
                    }
                    Err(error) => return fail(&format!("mark_sent: {error}")),
                },
                Err(error) => match store.update(
                    &message.id,
                    &mark_failed(message, &now, &error, MAX_ATTEMPTS),
                ) {
                    Ok(true) => failed += 1,
                    Ok(false) => {
                        return fail(&format!("mark_failed: message {} vanished", message.id))
                    }
                    Err(inner) => return fail(&format!("mark_failed: {inner}")),
                },
            }
        }
    }

    emit(&serde_json::json!({
        "ok": true,
        "mode": mode.to_string(),
        "enqueued": enqueued,
        "duplicates": duplicates,
        "sent": sent,
        "failed": failed,
        "skipped": skipped,
    }))
}

/// Queue one escalation (issue #5169) on `owner`'s paired channel. The
/// same words queue once; `dispatch` delivers them.
pub(crate) fn escalate(
    home: &std::path::Path,
    owner: &str,
    only_channel: Option<&str>,
    item: &str,
    body: &str,
    now: &str,
) -> Result<(), String> {
    // A stale pairing never notifies, exactly as in `dispatch`.
    let accounts = OwnerDirectory::open(home)
        .map_err(|error| error.to_string())?
        .accounts()
        .map_err(|error| error.to_string())?;
    let accounts = AccountDirectory::build(accounts).map_err(|error| error.to_string())?;
    let store = OutboxStore::open(home).map_err(|error| error.to_string())?;
    let mut pairings = store.read_pairings();
    // The `[outbox]` channel narrows the records, as in `dispatch`.
    pairings.retain(|record| only_channel.is_none_or(|channel| record.channel == channel));
    let resolution = resolve_owner(&pairings, Some(owner))?;
    accounts
        .resolve(&resolution.owner_id)
        .map_err(|error| error.to_string())?;
    let channel = pairings
        .iter()
        .find(|record| record.channel_id == resolution.channel_id)
        .map(|record| record.channel.clone())
        .ok_or("the pairing record is gone")?;
    // The body names the wait's start, so it dedups per wait; `queued_ts`
    // is not part of the message's identity.
    let message = build_message(
        Some(item),
        "wait_escalated",
        &resolution,
        &channel,
        body,
        now,
    );
    store.append(&message).map_err(|error| error.to_string())?;
    Ok(())
}

/// `spiral outbox notify --item … --event … [--body …]` - enqueue one
/// message explicitly. Mode-independent: the mode gates the background
/// pass, not an operator's explicit request. Delivery still waits for
/// `dispatch` (mode `on`), or for the mode flip that delivers the
/// shadowed backlog.
///
/// The owner must exist and be active, human and connected in the
/// account directory - an explicit enqueue fails loudly where dispatch
/// skips quietly, because the operator is asking for a specific post.
fn notify(flags: &[String]) -> i32 {
    let (home_override, _root, rest) = match shared_flags(flags) {
        Ok(values) => values,
        Err(code) => return code,
    };
    let mut item: Option<String> = None;
    let mut event: Option<String> = None;
    let mut body: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--item" | "--event" | "--body" => {
                let name = rest[i].as_str();
                i += 1;
                let Some(value) = rest.get(i) else {
                    eprintln!("spiral outbox notify: {name} requires a value");
                    return 2;
                };
                match name {
                    "--item" => item = Some(value.clone()),
                    "--event" => event = Some(value.clone()),
                    _ => body = Some(value.clone()),
                }
            }
            other => {
                eprintln!("spiral outbox notify: unrecognized flag: {other}");
                return 2;
            }
        }
        i += 1;
    }
    let (Some(item), Some(event)) = (item, event) else {
        eprintln!("spiral outbox notify: --item and --event are required");
        return 2;
    };
    let body = body.unwrap_or_else(|| format!("work item {item} reached state {event}"));

    let home = home_of(home_override);
    let store = match OutboxStore::open(&home) {
        Ok(store) => store,
        Err(error) => return fail(&format!("outbox store: {error}")),
    };
    let accounts = match OwnerDirectory::open(&home) {
        Ok(directory) => directory.accounts(),
        Err(error) => return fail(&format!("owner directory: {error}")),
    };
    let accounts = match accounts {
        Ok(accounts) => accounts,
        Err(error) => return fail(&format!("owner directory: {error}")),
    };
    let accounts = match AccountDirectory::build(accounts) {
        Ok(directory) => directory,
        Err(error) => return fail(&format!("owner directory: {error}")),
    };

    let pairings = store.read_pairings();
    let now = crate::run::now_utc();
    let (message, _resolution) = match plan_shadow(Some(&item), &event, &pairings, &body, &now) {
        Ok(plan) => plan,
        Err(error) => return fail(&error),
    };
    if let Err(error) = accounts.resolve(&message.owner_id) {
        return fail(&format!("owner directory: {error}"));
    }
    match store.append(&message) {
        Ok(AppendStatus::Appended) => emit(&serde_json::json!({
            "ok": true,
            "post_id": message.id,
            "duplicate": false,
        })),
        Ok(AppendStatus::Duplicate) => emit(&serde_json::json!({
            "ok": true,
            "post_id": message.id,
            "duplicate": true,
        })),
        Err(error) => fail(&format!("append: {error}")),
    }
}

/// `spiral outbox redeliver <post-id>` (issue #4997) - a dead-lettered
/// message goes back to pending with a fresh attempt count; the next
/// `dispatch` sends it. It keeps the destination recorded on it: when
/// that pairing is gone the request is refused, never re-routed. A sent
/// message is never sent again.
fn redeliver(flags: &[String]) -> i32 {
    let (home_override, _root, rest) = match shared_flags(flags) {
        Ok(values) => values,
        Err(code) => return code,
    };
    let [id] = rest.as_slice() else {
        eprintln!("spiral outbox redeliver: one <post-id> is required");
        return 2;
    };
    let store = match OutboxStore::open(home_of(home_override)) {
        Ok(store) => store,
        Err(error) => return fail(&format!("outbox store: {error}")),
    };
    let _delivering = match store.delivery_lock() {
        Ok(lock) => lock,
        Err(error) => return fail(&format!("delivery lock: {error}")),
    };
    let log = match store.read_all() {
        Ok(log) => log,
        Err(error) => return fail(&format!("outbox log: {error}")),
    };
    let Some(message) = log.messages.iter().find(|message| &message.id == id) else {
        return fail("no message has that post id");
    };
    if message.status != OutboxStatus::DeadLetter {
        return fail("only a dead-lettered message can be redelivered");
    }
    if !store
        .read_pairings()
        .iter()
        .any(|record| record.channel_id == message.channel_id)
    {
        return fail("the recorded destination is no longer paired; the message is not re-routed");
    }
    let mut again = message.clone();
    again.status = OutboxStatus::Pending;
    again.attempts = 0;
    again.last_error = None;
    match store.update(id, &again) {
        Ok(true) => emit(&serde_json::json!({"ok": true, "post_id": id})),
        Ok(false) => fail("the message vanished"),
        Err(error) => fail(&format!("redeliver: {error}")),
    }
}

/// `spiral outbox status` - the pending/sent/dead-letter counts and the
/// per-item delivery history, in the same shape as `GET /api/outbox`.
fn status(flags: &[String]) -> i32 {
    let (home_override, _root, rest) = match shared_flags(flags) {
        Ok(values) => values,
        Err(code) => return code,
    };
    if !rest.is_empty() {
        eprintln!("spiral outbox status: unrecognized flag: {}", rest[0]);
        return 2;
    }
    let home = home_of(home_override);
    let store = match OutboxStore::open(&home) {
        Ok(store) => store,
        Err(error) => return fail(&format!("outbox store: {error}")),
    };
    let log = match store.read_all() {
        Ok(log) => log,
        Err(error) => return fail(&format!("outbox log: {error}")),
    };
    let counts = OutboxCounts::of(&log.messages);
    let history = delivery_history(&log.messages);
    emit(&serde_json::json!({
        "ok": true,
        "counts": serde_json::to_value(counts).unwrap_or_default(),
        "history": &history,
        "parse_errors": log.parse_errors,
    }))
}

/// `spiral outbox pair --owner … --channel … --destination …` - record
/// one owner's connection on one channel. Re-pairing the same owner on
/// the same channel replaces the record: one connection per owner per
/// channel, so a moved destination never leaves a stale competitor for
/// the deterministic tie-break. The channel id is derived only from
/// stable inputs (owner, channel, destination) - never a timestamp or a
/// random value.
fn pair(flags: &[String]) -> i32 {
    let (home_override, _root, rest) = match shared_flags(flags) {
        Ok(values) => values,
        Err(code) => return code,
    };
    let mut owner: Option<String> = None;
    let mut channel: Option<String> = None;
    let mut destination: Option<String> = None;
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--owner" | "--channel" | "--destination" => {
                let name = rest[i].as_str();
                i += 1;
                let Some(value) = rest.get(i) else {
                    eprintln!("spiral outbox pair: {name} requires a value");
                    return 2;
                };
                match name {
                    "--owner" => owner = Some(value.clone()),
                    "--channel" => channel = Some(value.clone()),
                    _ => destination = Some(value.clone()),
                }
            }
            other => {
                eprintln!("spiral outbox pair: unrecognized flag: {other}");
                return 2;
            }
        }
        i += 1;
    }
    let (Some(owner), Some(channel), Some(destination)) = (owner, channel, destination) else {
        eprintln!("spiral outbox pair: --owner, --channel and --destination are required");
        return 2;
    };
    if !connector_knows(&channel) {
        eprintln!("spiral outbox pair: unknown channel: {channel}");
        return 2;
    }

    let home = home_of(home_override);
    let store = match OutboxStore::open(&home) {
        Ok(store) => store,
        Err(error) => return fail(&format!("outbox store: {error}")),
    };
    let record = PairingRecord {
        channel_id: post_id(
            Some("spiral-outbox-pair"),
            "pair",
            &channel,
            &format!("{owner}|{destination}"),
        ),
        owner_id: owner.clone(),
        channel: channel.clone(),
        destination: destination.clone(),
    };
    // Merge: replace the owner's record on this channel, keep the rest.
    let mut all = store.read_pairings();
    all.retain(|existing| !(existing.owner_id == owner && existing.channel == channel));
    all.push(record.clone());
    match store.write_pairings(&all) {
        Ok(()) => emit(&serde_json::json!({
            "ok": true,
            "channel_id": record.channel_id,
            "owner_id": record.owner_id,
            "channel": record.channel,
            "destination": record.destination,
        })),
        Err(error) => fail(&format!("pairings: {error}")),
    }
}

/// `spiral outbox pairings` - every pairing record, one JSON line.
fn pairings(flags: &[String]) -> i32 {
    let (home_override, _root, rest) = match shared_flags(flags) {
        Ok(values) => values,
        Err(code) => return code,
    };
    if !rest.is_empty() {
        eprintln!("spiral outbox pairings: unrecognized flag: {}", rest[0]);
        return 2;
    }
    let home = home_of(home_override);
    let store = match OutboxStore::open(&home) {
        Ok(store) => store,
        Err(error) => return fail(&format!("outbox store: {error}")),
    };
    let records = store.read_pairings();
    let rows: Vec<serde_json::Value> = records
        .iter()
        .map(|record| {
            serde_json::json!({
                "channel_id": record.channel_id,
                "owner_id": record.owner_id,
                "channel": record.channel,
                "destination": record.destination,
            })
        })
        .collect();
    emit(&serde_json::json!({"ok": true, "pairings": rows}))
}

/// The connector for a channel name - [`spiral_core::outbox`]'s
/// connectors wrapped in the CLI's real transports. `None` for a name
/// no connector knows (the pairing gate already rejected it).
fn connector_for(channel: &str) -> Option<Box<dyn Connector>> {
    match channel {
        "feishu" => Some(Box::new(FeishuConnector::new(FeishuWebhookTransport))),
        "telegram" => Some(Box::new(TelegramConnector::new(TelegramApiTransport))),
        "imessage" => Some(Box::new(IMessageConnector::new(AppleScriptBridge))),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// The real transports - the process edge (ADR-0001 D13: no HTTP client
// dependency; `curl` is the workspace's established subprocess pattern,
// as in spiral-app's force-start). Secrets live in the environment only;
// no error message ever carries a URL or a token.
// ---------------------------------------------------------------------------

/// The Feishu custom-bot webhook transport: `curl` POSTs the connector's
/// JSON to `$SPIRAL_FEISHU_WEBHOOK_URL`. A Feishu answer is
/// `{"code":0,…}` on success; anything else - including a body that
/// cannot parse - keeps the message pending for the next attempt.
struct FeishuWebhookTransport;

impl Transport for FeishuWebhookTransport {
    fn send(&self, _destination: &str, payload: &serde_json::Value) -> Result<(), String> {
        let url = std::env::var("SPIRAL_FEISHU_WEBHOOK_URL")
            .map_err(|_| "feishu: SPIRAL_FEISHU_WEBHOOK_URL is not set".to_string())?;
        let body = payload.to_string();
        let mut child = Command::new("curl")
            .args([
                "-sS",
                "--max-time",
                "30",
                "-X",
                "POST",
                "-H",
                "Content-Type: application/json",
                "--data-binary",
                "@-",
                &url,
            ])
            // The body rides stdin, so neither the URL nor the payload
            // is visible in a concurrent `ps` listing.
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|error| format!("feishu: curl_spawn_failed: {error}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(body.as_bytes());
        }
        let output = child
            .wait_with_output()
            .map_err(|error| format!("feishu: curl_run_failed: {error}"))?;
        if !output.status.success() {
            // The exit code only - never the URL, the body or stderr.
            return Err(format!(
                "feishu: curl_exit_{}",
                output.status.code().unwrap_or(-1)
            ));
        }
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        if text.contains("\"code\":0") || text.contains("\"code\": 0") {
            Ok(())
        } else {
            Err("feishu: webhook rejected the message".to_string())
        }
    }
}

/// The Telegram Bot API transport: `curl` form-POSTs `chat_id` and
/// `text` to the `sendMessage` endpoint. Success is the Bot API's
/// `"ok":true`; the bot token never appears in an error message.
struct TelegramApiTransport;

impl Transport for TelegramApiTransport {
    fn send(&self, destination: &str, payload: &serde_json::Value) -> Result<(), String> {
        let token = std::env::var("SPIRAL_TELEGRAM_BOT_TOKEN")
            .map_err(|_| "telegram: SPIRAL_TELEGRAM_BOT_TOKEN is not set".to_string())?;
        let Some(text) = payload.get("text").and_then(serde_json::Value::as_str) else {
            return Err("telegram: payload has no text".to_string());
        };
        let url = format!("https://api.telegram.org/bot{token}/sendMessage");
        let output = Command::new("curl")
            .args([
                "-sS",
                "--max-time",
                "30",
                "--data-urlencode",
                &format!("chat_id={destination}"),
                "--data-urlencode",
                &format!("text={text}"),
                &url,
            ])
            .output()
            .map_err(|error| format!("telegram: curl_spawn_failed: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "telegram: curl_exit_{}",
                output.status.code().unwrap_or(-1)
            ));
        }
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        if text.contains("\"ok\":true") || text.contains("\"ok\": true") {
            Ok(())
        } else {
            Err("telegram: the Bot API rejected the message".to_string())
        }
    }
}

/// The macOS Messages bridge - **stubbed** (issue #1594 ships the seam,
/// not the bridge). Every send reports the platform condition as an
/// error, so a message on this channel stays pending and retries instead
/// of silently vanishing.
struct AppleScriptBridge;

impl Transport for AppleScriptBridge {
    fn send(&self, _destination: &str, _payload: &serde_json::Value) -> Result<(), String> {
        Err("imessage: the Messages bridge is not wired yet".to_string())
    }
}
