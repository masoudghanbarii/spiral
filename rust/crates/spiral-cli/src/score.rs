//! `spiral score` — the scorecard command (ADR-0001 F7, issue #17).
//!
//! `spiral score [--item owner/repo#n]` folds the trace store into
//! scorecards and prints one JSON line per scorecard — for one item, or
//! for every item when `--item` is absent. After printing, every
//! scorecard whose outcome is not `in_flight` is appended to the store as
//! a `scorecard` span (kind `scorecard`, stage `improve`, source
//! `spiral`, `attrs` set to the scorecard, `id` from
//! `span_id("spiral", "scorecard:<item>:<run>:<finished_ts>")`) — so
//! running the command again appends nothing (the store drops the
//! duplicate, ADR-0001 D4). In-flight runs score but leave no span.
//!
//! Spans are stamped with the factory version of the checkout the command
//! runs in (ADR-0001 D9, issue #15); without a loadable factory they are
//! stamped "unversioned" with a warning on stderr, as `spiral ingest`
//! does.

use spiral_core::scorecard::{scorecards, Outcome, Scorecard};
use spiral_core::span::{span_id, ItemRef, Span, Stage};
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, ItemTrace, TraceStore};
use std::path::Path;

use crate::ingest::UNVERSIONED;
/// Run one score pass; returns the process exit code.
pub fn run(flags: &[String]) -> i32 {
    let mut item = None;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--item" => {
                i += 1;
                match flags.get(i) {
                    Some(value) => match ItemRef::parse(value) {
                        Ok(parsed) => item = Some(parsed),
                        Err(e) => {
                            eprintln!("spiral score: {e}");
                            return 2;
                        }
                    },
                    None => {
                        eprintln!("spiral: --item requires a value");
                        return 2;
                    }
                }
            }
            other => match other.strip_prefix("--item=") {
                Some(value) => match ItemRef::parse(value) {
                    Ok(parsed) => item = Some(parsed),
                    Err(e) => {
                        eprintln!("spiral score: {e}");
                        return 2;
                    }
                },
                None => {
                    eprintln!("spiral: unrecognized flag: {other}");
                    return 2;
                }
            },
        }
        i += 1;
    }

    let store = match TraceStore::open(spiral_home()) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("spiral score: could not open the trace store: {e}");
            return 1;
        }
    };

    // The factory version of the checkout the command runs in (ADR-0001
    // D9) — the stamp the appended `scorecard` spans carry.
    let factory_version = match load_factory(Path::new(".")) {
        Ok((_, _, version)) => version,
        Err(e) => {
            eprintln!(
                "spiral score: warning: factory files could not be loaded ({}); \
                 stamping spans as {UNVERSIONED:?}",
                e
            );
            UNVERSIONED.to_string()
        }
    };

    // The items to score: the one asked for, or every item of the store.
    let items = match item {
        Some(item) => vec![item],
        None => match store.list_items() {
            Ok(items) => items,
            Err(e) => {
                eprintln!("spiral score: could not list the trace store: {e}");
                return 1;
            }
        },
    };

    // The whole-store sweep reads in one bulk pass (issue #179); the
    // single-item read stays single.
    let traces: std::collections::BTreeMap<ItemRef, ItemTrace> = if items.len() > 1 {
        store.read_items(&items)
    } else {
        items
            .iter()
            .map(|it| (it.clone(), store.read_item(it)))
            .collect()
    };

    for (item, trace) in &traces {
        for mut card in scorecards(&trace.spans) {
            // The store file's item ref is authoritative (the spans of a
            // run may include runless ones that carry no ref).
            if card.item.is_none() {
                card.item = Some(item.clone());
            }
            println!("{}", serde_json::to_string(&card).unwrap_or_default());
            record_scorecard(&store, item, &card, &factory_version);
        }
    }
    0
}

/// Append the span of one finished scorecard, nothing for an in-flight
/// run. The store drops a span whose id is already in the item's file, so
/// re-running the command appends nothing (ADR-0001 D4).
fn record_scorecard(store: &TraceStore, item: &ItemRef, card: &Scorecard, factory_version: &str) {
    if card.outcome == Outcome::InFlight {
        return;
    }
    let finished_ts = match &card.finished_ts {
        Some(ts) => ts.clone(),
        None => return, // a finished run has a finished_ts; belt and braces
    };
    let attrs = match serde_json::to_value(card) {
        Ok(value) => match value.as_object() {
            Some(map) => map.clone(),
            None => return,
        },
        Err(_) => return,
    };
    let id_seed = format!("scorecard:{item}:{}:{finished_ts}", card.run);
    let span = Span::new(
        span_id("spiral", &id_seed),
        finished_ts,
        Some(item.clone()),
        Some(card.run),
        Stage::Improve,
        "scorecard",
        "spiral",
        factory_version,
        attrs,
    );
    match store.append(&span) {
        Ok(_) => {} // appended, or already there — both are success
        Err(e) => eprintln!("spiral score: could not record the scorecard span: {e}"),
    }
}
