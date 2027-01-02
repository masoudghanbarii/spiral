//! spiral_store::trace_index - the per-item span-kind index (issue #152).
//!
//! The item's JSONL is append-only, which makes (byte offset, byte length)
//! stable: the index records them once at append time, so a "give me every
//! span of one kind" query seeks directly instead of deserializing the
//! whole file. It rides a sidecar `<item>.idx.jsonl` (one JSON line per
//! kind: `{"kind": …, "offsets": [[off, len] …]}`); a legacy item file
//! without a sidecar rebuilds it on first open scan.
//!
//! Pure Rust, std-only; the store owns the I/O seams.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The kind → offsets map one sidecar carries.
pub type KindIndex = BTreeMap<String, Vec<Range>>;

/// One (byte offset, byte length) range of a span line in the item file.
pub type Range = (u64, u64);

/// Secret identifier → sorted run ids that had the secret in scope
/// (issue #470). Identifiers only — never secret values.
pub type SecretScopeIndex = BTreeMap<String, Vec<u64>>;

/// Build the secret-scope index from spans carrying `secret_scope`.
#[must_use]
pub fn build_secret_scope_index(spans: &[spiral_core::span::Span]) -> SecretScopeIndex {
    let mut sets: BTreeMap<String, std::collections::BTreeSet<u64>> = BTreeMap::new();
    for span in spans {
        let Some(run) = span.run else { continue };
        if let Some(ids) = span.secret_scope() {
            for id in ids {
                sets.entry(id).or_default().insert(run);
            }
        }
    }
    sets.into_iter()
        .map(|(id, runs)| (id, runs.into_iter().collect()))
        .collect()
}

/// Builds the index from the raw bytes of an item's JSONL (one JSON span
/// line per newline-terminated line). Reads the file once; the `kind`
/// read is a cheap substring over the line (JSONL is machine-written with
/// `"kind":"<kind>"` adjacent keys in a stable field order).
pub fn build(raw: &[u8]) -> KindIndex {
    let mut index: KindIndex = BTreeMap::new();
    let mut offset: u64 = 0;
    for line in raw.split(|b| *b == b'\n') {
        let len = line.len() as u64;
        let line_len = len + 1; // include the newline the file carries per line
        if len > 0 {
            if let Some(kind) = kind_of_line(line) {
                index
                    .entry(String::from_utf8_lossy(kind).into_owned())
                    .or_default()
                    .push((offset, line_len));
            }
        }
        offset += line_len;
    }
    index.retain(|_, ranges| !ranges.is_empty());
    index
}

/// Extracts the span kind of one raw JSONL line (the `"kind":"…"` token
/// the store's writer puts at a stable position; a lenient search keeps
/// the builder total even over foreign lines - they are simply unmapped
/// and never indexed).
fn kind_of_line(line: &[u8]) -> Option<&[u8]> {
    let needle = b"\"kind\":\"";
    let start = line.windows(needle.len()).position(|w| w == needle)?;
    let rest = &line[start + needle.len()..];
    let close = rest.iter().position(|b| *b == b'"')?;
    Some(&rest[..close])
}

/// Serialises the index into the sidecar's JSONL (one line per kind).
pub fn to_jsonl(index: &KindIndex) -> String {
    let mut out = String::new();
    for (kind, ranges) in index {
        let pairs = ranges
            .iter()
            .map(|(off, len)| format!("[{off},{len}]"))
            .collect::<Vec<_>>()
            .join(",");
        out += &format!("{{\"kind\":\"{kind}\",\"offsets\":[{pairs}]}}\n");
    }
    out
}

/// Parses a sidecar back into the index; a malformed line is skipped
/// (never a crash - the artifact is a cache, rebuildable by [`build`]).
pub fn from_jsonl(raw: &str) -> KindIndex {
    use serde_json::Value;
    let mut index: KindIndex = BTreeMap::new();
    for line in raw.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(kind) = value.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(offsets) = value.get("offsets").and_then(Value::as_array) else {
            continue;
        };
        let mut ranges = Vec::new();
        for pair in offsets {
            let Some(pair) = pair.as_array() else {
                continue;
            };
            if pair.len() != 2 {
                continue;
            }
            let Some(off) = pair[0].as_u64() else {
                continue;
            };
            let Some(len) = pair[1].as_u64() else {
                continue;
            };
            ranges.push((off, len));
        }
        if !ranges.is_empty() {
            index.insert(kind.to_string(), ranges);
        }
    }
    index
}

pub fn sidecar_path(item_file: &Path) -> PathBuf {
    item_file.with_extension("idx.jsonl")
}

/// Reads the sidecar if it exists; else [`None`] (the caller rebuilds).
pub fn read_sidecar(item_file: &Path) -> Option<KindIndex> {
    let raw = std::fs::read_to_string(sidecar_path(item_file)).ok()?;
    Some(from_jsonl(&raw))
}

/// Writes (overwrites) the sidecar atomically.
pub fn write_sidecar(item_file: &Path, index: &KindIndex) -> std::io::Result<()> {
    let path = sidecar_path(item_file);
    let tmp = crate::staged::beside(&path);
    crate::staged::or_remove(&tmp, || {
        std::fs::write(&tmp, to_jsonl(index))?;
        std::fs::rename(&tmp, &path)
    })
}
