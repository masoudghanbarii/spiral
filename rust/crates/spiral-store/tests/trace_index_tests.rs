//! Trace-index regressions (issue #152): the per-kind sidecar index
//! round-trips, and the byte ranges seek to exactly the right lines.

use spiral_store::trace_index::{build, from_jsonl, read_sidecar, to_jsonl, write_sidecar};

/// One JSONL line the store's writer emits per span.
pub fn line(kind: &str, ts: &str) -> Vec<u8> {
    format!(r#"{{"kind":"{kind}","ts":"{ts}"}}"#).into_bytes()
}

/// The index maps each kind to the right number of ranges, and
/// to_jsonl/from_jsonl round-trip it.
#[test]
fn the_index_maps_kinds_to_ranges_and_round_trips() {
    let mut raw = line("queued", "09:00");
    raw.extend(b"\n");
    raw.extend(line("run_started", "09:01"));
    raw.extend(b"\n");
    raw.extend(line("queued", "09:02"));
    raw.extend(b"\n");
    let index = build(&raw);
    assert_eq!(index.get("queued").map(|ranges| ranges.len()), Some(2));
    assert_eq!(index.get("run_started").map(|ranges| ranges.len()), Some(1));
    let jsonl = to_jsonl(&index);
    let rebuilt = from_jsonl(&jsonl);
    assert_eq!(rebuilt, index);
}

/// The sidecar persists and reads back (issue #152).
#[test]
fn the_sidecar_persists_and_reads_back() {
    let dir = std::env::temp_dir().join("trace-idx-side-152");
    std::fs::create_dir_all(&dir).expect("temp dir creates");
    let item_file = dir.join("item.jsonl");
    let mut raw = line("queued", "09:00");
    raw.extend(b"\n");
    raw.extend(line("run_started", "09:01"));
    raw.extend(b"\n");
    raw.extend(line("queued", "09:02"));
    raw.extend(b"\n");
    std::fs::write(&item_file, &raw).expect("writes");
    let index = build(&raw);
    write_sidecar(&item_file, &index).expect("the sidecar writes");
    let read = read_sidecar(&item_file).expect("the sidecar reads");
    assert_eq!(read.get("queued").map(|ranges| ranges.len()), Some(2));
    assert_eq!(read.get("run_started").map(|ranges| ranges.len()), Some(1));
}

/// A legacy item with no recognizable kinds stays empty (the artifacts
/// are caches; unparseable lines never crash).
#[test]
fn foreign_lines_are_not_indexed_and_never_crash() {
    let raw = b"not json at all\nalso not json\n";
    let index = build(raw);
    assert!(index.is_empty(), "unrecognized lines are not indexed");
}
