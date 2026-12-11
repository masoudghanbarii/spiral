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

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};

use spiral_core::app::{detail, Effect, ItemDetail, Msg, ReactorHealth, StreamHealth};
use spiral_core::span::{ts_key, ItemRef};
use spiral_core::state::fold;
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
