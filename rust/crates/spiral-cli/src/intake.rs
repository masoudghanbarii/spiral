//! `spiral intake` — the Rust intake command (ADR-0001 D1, issue #40):
//! consume the replay stream, verify signatures, admit events through the
//! nine gates of `spiral_core::intake`, and append the spans. The runner
//! that drains the queue is D2 and deliberately absent here; with
//! `[modes] intake != "on"` the command exits 2 and does nothing.
//!
//! Secrets (`relay_url`, `hook_secret`) come from `$SPIRAL_HOME/local.toml`
//! and never leave these locals: they are not logged, not written to
//! spans, and not part of any error message.

use serde_json::Value;
use spiral_core::intake::{
    admit, event_seen_span, notify_only_span, parse_sse, queue_full_drop_span,
    signature_candidates, skipped_span, stream_error_span, stream_open_span, stream_recovered_span,
    verify_signature, EventView, IntakeState, SkipReason,
};
use spiral_exec::stream::{CurlEventSource, EventSource};
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::PathBuf;

/// The pure mode gate (tested): `spiral intake` must exit `2` unless the
/// factory's `[modes].intake` is `"on"` (ADR-0001 D10).
pub fn intake_mode_gate(mode: spiral_core::factory::Mode) -> i32 {
    if matches!(mode, spiral_core::factory::Mode::On) {
        0
    } else {
        2
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalConfig {
    relay_url: String,
    hook_secret: String,
}

/// Read `local.toml` from `$SPIRAL_HOME`. Errors name the file, never
/// the values.
fn read_local_config() -> Result<LocalConfig, String> {
    let path: PathBuf = spiral_home().join("local.toml");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let value: toml::Value =
        toml::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
    Ok(LocalConfig {
        relay_url: value
            .get("relay_url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("{}: missing relay_url", path.display()))?
            .to_string(),
        hook_secret: value
            .get("hook_secret")
            .and_then(|v| v.as_str())
            .ok_or_else(|| format!("{}: missing hook_secret", path.display()))?
            .to_string(),
    })
}

/// Append a span; an append failure is reported on stderr and the loop
/// continues (the Python daemon never crashes on a bad log line).
fn append_span(store: &TraceStore, span: &spiral_core::span::Span) {
    if let Err(e) = store.append(span) {
        eprintln!("span append failed: {e}");
    }
}

/// The intake loop; returns the process exit code when the source is
/// exhausted (it streams until the process is terminated).
pub fn run(_flags: &[String]) -> i32 {
    use spiral_core::factory::Mode;
    let (factory, factory_version) = match load_factory(std::path::Path::new(".")) {
        Ok((factory, _, version)) => (factory, version),
        Err(e) => {
            eprintln!("cannot load the factory definition: {e:?}");
            return 1;
        }
    };
    // The mode gate: `intake` must be explicitly on (ADR-0001 D10).
    if !matches!(factory.modes.intake, Mode::On) {
        eprintln!("intake mode is not on — refusing to start (ADR-0001 D10)");
        return 2;
    }
    let config = match read_local_config() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let store = match TraceStore::open(spiral_home()) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("cannot open the trace store: {e}");
            return 1;
        }
    };

    let mut source = CurlEventSource::new(config.relay_url.clone());
    let mut state = IntakeState::default();
    let mut last_open: Option<i64> = None;
    let mut down = false;

    loop {
        let now = unix_now();
        if !down {
            let ts = spiral_core::intake::iso(now);
            append_span(
                &store,
                &stream_open_span(&ts, &factory_version, source.describe()),
            );
        }
        let outcome = source.next_lines();
        let frame = match outcome {
            Ok(Some(frame)) => frame,
            other => {
                let now = unix_now();
                let ts = spiral_core::intake::iso(now);
                let error = match other {
                    Err(e) => e.to_string(),
                    _ => "stream ended".to_string(),
                };
                let gap = last_open.map(|open| (now - open) as u64);
                append_span(
                    &store,
                    &stream_error_span(&ts, &factory_version, source.describe(), &error, gap),
                );
                down = true;
                std::thread::sleep(std::time::Duration::from_secs(source.backoff_seconds()));
                continue;
            }
        };
        let now = unix_now();
        if down {
            let ts = spiral_core::intake::iso(now);
            let gap = last_open.map(|open| (now - open) as u64);
            append_span(
                &store,
                &stream_recovered_span(&ts, &factory_version, source.describe(), gap.unwrap_or(0)),
            );
            down = false;
        }
        last_open = Some(now);

        let lines: Vec<&str> = frame.iter().map(String::as_str).collect();
        let events = parse_sse(&lines);
        for sse in events {
            let Ok(delivery_frame) = serde_json::from_str::<Value>(&sse.data) else {
                continue; // not a smee JSON frame — ignore
            };
            let Some(event_name) = delivery_frame
                .get("x-github-event")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            let Some(header) = delivery_frame
                .get("x-hub-signature-256")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            let delivery_id = delivery_frame
                .get("x-github-delivery")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let Some(body) = delivery_frame.get("body") else {
                continue;
            };
            // The signature is verified over the canonical re-serializations
            // of the relayed body (the original bytes are gone through the
            // relay), exactly like the Python daemon. Fail-closed: an
            // unverified event is not even seen.
            let verified = signature_candidates(body)
                .iter()
                .any(|bytes| verify_signature(&config.hook_secret, bytes, &header));
            if !verified {
                continue;
            }
            let event = build_event_view(&event_name, &delivery_id, body);
            let now = unix_now();
            let ts = spiral_core::intake::iso(now);
            append_span(
                &store,
                &event_seen_span(&ts, &factory_version, &event, &event.delivery),
            );
            let item = format!("{}#{}", event.repo, event.issue);
            match admit(&event, &mut state, &factory, now) {
                spiral_core::intake::Admit::Queue(_) => {
                    let position = state.queue.len().saturating_sub(1);
                    append_span(
                        &store,
                        &queued_span_from(&ts, &factory_version, &event, &item, position),
                    );
                    // The queue drains through the D2 runner — deliberately
                    // not part of this issue.
                }
                spiral_core::intake::Admit::Skip(SkipReason::QueueFull) => {
                    append_span(
                        &store,
                        &queue_full_drop_span(
                            &ts,
                            &factory_version,
                            &event,
                            &item,
                            factory.budgets.max_pending,
                        ),
                    );
                }
                spiral_core::intake::Admit::Skip(reason) => {
                    append_span(&store, &skipped_span(&ts, &factory_version, &event, reason));
                }
                spiral_core::intake::Admit::NotifyOnly => {
                    append_span(
                        &store,
                        &notify_only_span(&ts, &factory_version, &event, &item),
                    );
                }
            }
        }
    }
}

/// Build the parsed event view from the relayed frame's body. The sender
/// login is corrected from the frame's top level after the call.
fn build_event_view(event: &str, delivery: &str, body: &Value) -> EventView {
    let sender = body
        .get("sender")
        .and_then(|s| s.get("login"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let repo = body
        .get("repository")
        .and_then(|r| r.get("full_name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let issue = body
        .get("issue")
        .and_then(|i| {
            i.get("number")
                .and_then(Value::as_u64)
                .or_else(|| i.get("number")?.as_str()?.parse::<u64>().ok())
        })
        .unwrap_or(0);
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let comment_body = body
        .get("comment")
        .and_then(|c| c.get("body"))
        .and_then(Value::as_str)
        .map(str::to_string);
    EventView {
        event: event.to_string(),
        action,
        repo: repo.to_string(),
        issue,
        sender: sender.to_string(),
        delivery: delivery.to_string(),
        comment_body,
    }
}

fn queued_span_from(
    ts: &str,
    factory_version: &str,
    event: &EventView,
    item: &str,
    position: usize,
) -> spiral_core::span::Span {
    spiral_core::intake::queued_span(ts, factory_version, event, item, position, None)
}
