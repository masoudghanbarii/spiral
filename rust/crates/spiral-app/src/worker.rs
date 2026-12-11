//! spiral-app::worker — the one background thread the app owns (ADR-0001
//! A1): it receives the core's [`Effect`]s, satisfies each by reading the
//! trace store through `spiral-store`, and answers with messages over a
//! channel. The UI thread never blocks on I/O: painting reads only the
//! [`spiral_core::app::AppState`] while this thread reads the store.
//!
//! Reads only, always (the app never writes to the trace store, ADR-0001
//! D15). Every failure — a missing store, an unreadable directory, a
//! vanished item file — becomes an empty answer, never a panic: the app
//! shows "No traces yet. Run `spiral ingest`." and nothing fails.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};

use spiral_core::app::{
    detail, Effect, ItemDetail, Msg, ReactorHealth, RunTail, StreamHealth, TAIL_MAX_BYTES,
};
use spiral_core::span::{ts_key, ItemRef};
use spiral_core::state::fold;
use spiral_store::run_logs::{daemon_home, find_run_log, tail_lines};
use spiral_store::trace::TraceStore;

/// The reader thread's whole life: one effect per message, one answer per
/// effect, until the app drops its end and the channel closes.
pub fn run(home: PathBuf, effects: Receiver<Effect>, out: Sender<Msg>) {
    while let Ok(effect) = effects.recv() {
        match effect {
            Effect::LoadItems => {
                let _ = out.send(Msg::ItemsLoaded(load_items(&home)));
            }
            Effect::LoadHealth => {
                let _ = out.send(Msg::HealthLoaded(load_health(&home)));
            }
            Effect::LoadDetail(item) => {
                let _ = out.send(Msg::DetailLoaded(load_detail(&home, &item)));
            }
            Effect::TailRunLog { item, run, offset } => {
                let _ = out.send(Msg::RunTailLoaded(tail_run_log(&item, run, offset)));
            }
        }
    }
}

/// Fold every item the store holds, in the store's order (owner, repo,
/// issue). Items whose fold lost their identity (an empty or vanished
/// file) are dropped: the list only shows items it can name.
fn load_items(home: &Path) -> Vec<spiral_core::state::ItemView> {
    let Some(store) = open_if_present(home) else {
        return Vec::new();
    };
    let Ok(items) = store.list_items() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| fold(&store.read_item(item).spans))
        .filter(|view| view.item.is_some())
        .collect()
}

/// One item's detail (ADR-0001 A3, issue #28): the item's spans read
/// from the store, handed to `spiral_core::app::detail` — pure — which
/// folds them into the [`ItemDetail`] the inspector paints. Every
/// failure — a missing store, a vanished item file — becomes the empty
/// detail (the item named, nothing else), never a panic.
fn load_detail(home: &Path, item: &ItemRef) -> ItemDetail {
    match open_if_present(home) {
        Some(store) => detail(item, store.read_item(item).spans.as_slice()),
        None => detail(item, &[]),
    }
}

/// One tail read of the selected item's latest run log (ADR-0001 A4,
/// issue #30): find the log under the daemon home the same way `spiral
/// serve` resolves its directory, then read at most
/// [`TAIL_MAX_BYTES`] of complete lines from `offset`. Every failure —
/// no daemon home, no log yet, an unreadable file — becomes the honest
/// answer (`found: false` for a missing log; an empty read with the
/// offset held, never a move backwards, for an unreadable one), never a
/// panic.
fn tail_run_log(item: &ItemRef, run: u64, offset: u64) -> RunTail {
    let mut answer = RunTail {
        item: item.clone(),
        run,
        found: false,
        lines: Vec::new(),
        offset,
    };
    let Some(daemon) = daemon_home() else {
        return answer;
    };
    let Some(log) = find_run_log(&daemon, run, item.issue) else {
        return answer;
    };
    answer.found = true;
    match tail_lines(&log, offset, TAIL_MAX_BYTES) {
        Ok((lines, offset)) => {
            answer.lines = lines;
            answer.offset = offset;
        }
        Err(_) => {
            answer.lines = Vec::new();
            answer.offset = offset;
        }
    }
    // A single line longer than one read's budget can never surface in
    // the bounded read: skip past it whole, so the tail keeps up with
    // the log rather than stalling on it.
    if answer.lines.is_empty() && answer.offset == offset {
        answer.offset = skip_oversized_line(&log, offset, TAIL_MAX_BYTES);
    }
    answer
}

/// The offset of the first line break past `offset + max_bytes`
/// ([`TAIL_MAX_BYTES`]), so an over-long single line is skipped whole;
/// an incomplete *tail* line (the writer is mid-line) and a line with no
/// break inside the scan horizon leave the offset where it was. The
/// scan is bounded at 16 MiB per call.
fn skip_oversized_line(log: &Path, offset: u64, max_bytes: u64) -> u64 {
    const SCAN_LIMIT: u64 = 16 * 1024 * 1024;
    let start = offset.saturating_add(max_bytes);
    let Ok(mut file) = std::fs::File::open(log) else {
        return offset;
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return offset;
    }
    let mut buffer = [0u8; 8192];
    let mut scanned = 0u64;
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return offset,
            Err(_) => return offset,
            Ok(bytes) => {
                if let Some(break_at) = buffer[..bytes].iter().position(|&byte| byte == b'\n') {
                    return start + scanned + break_at as u64 + 1;
                }
                scanned += bytes as u64;
                if scanned >= SCAN_LIMIT {
                    return offset;
                }
            }
        }
    }
}

/// The reactor health (ADR-0001 A1): the newest span timestamp across the
/// fleet, and the stream health. The trace store holds no stream spans
/// yet — the daemon's stream kinds arrive with [F3] — so the stream word
/// stays the honest `no-data` until then.
fn load_health(home: &Path) -> ReactorHealth {
    let Some(store) = open_if_present(home) else {
        return ReactorHealth::default();
    };
    let Ok(items) = store.list_items() else {
        return ReactorHealth::default();
    };

    let mut last_ingest_ts: Option<String> = None;
    for item in items {
        let view = fold(&store.read_item(&item).spans);
        if let Some(ts) = view.last_ts {
            if takes_over(ts.as_str(), last_ingest_ts.as_deref()) {
                last_ingest_ts = Some(ts);
            }
        }
    }

    ReactorHealth {
        last_ingest_ts,
        stream: StreamHealth::NoData,
    }
}

/// Open the store only where it already exists. `TraceStore::open` would
/// create the home and its directories, and the app must not create
/// anything in `$SPIRAL_HOME` as a side effect of merely starting: a
/// missing `traces/` directory reads as an empty fleet.
fn open_if_present(home: &Path) -> Option<TraceStore> {
    if !home.join("traces").exists() {
        return None;
    }
    TraceStore::open(home).ok()
}

/// Does `candidate` sort strictly after `incumbent`? Both timestamps need
/// a sort key (`ts_key`); a keyed timestamp beats a keyless one, and a
/// keyless incumbent only ever keeps if the candidate is keyless too.
fn takes_over(candidate: &str, incumbent: Option<&str>) -> bool {
    match (ts_key(candidate), incumbent.map(ts_key)) {
        (Some(a), Some(Some(b))) => a > b,
        (Some(_), _) => true,
        (None, _) => false,
    }
}
