//! The release-defaults versus local-configuration diff and merge
//! (issue #163): the pure comparison of two TOML documents — the
//! release's default configuration (`factory/factory.toml`) and the
//! user's local configuration (`$SPIRAL_HOME/local.toml`) — flattened
//! into dotted keys so every divergence is one visible line, plus the
//! merge that writes the local values on top of the defaults without
//! clobbering any intentional customization.
//!
//! The contract:
//!
//! - **diff** classifies every dotted key of either document:
//!   `added` (only the local file carries it), `removed` (only the
//!   defaults carry it — the release dropped or renamed a knob) and
//!   `changed` (both carry it, different values). This is the
//!   silent-misconfiguration visibility an upgrade needs: a default
//!   that moved, a field the release removed, a value the user edited
//!   long ago and forgot — each is one line, never a surprise.
//! - **merge** is the defaults document with the local values written
//!   on top: every local value preserved (the user's customization is
//!   never lost), every default the local document does not carry
//!   filled in. Structural differences stay structural: a table stays
//!   a table, an array stays an array (whole value, not merged
//!   element-wise — the user's array wins as one value).
//!
//! Both sides are compared as generic TOML values (`toml::Value`), not
//! against the `Factory` schema: the local document is machine-local
//! by design (`[repos]`, `agent_login`, `opencode_path`, …) and carries
//! fields the defaults schema never has.

use serde_json::{json, Map, Value};

/// One dotted key of the diff, and how the two documents disagree
/// about it: `added` (local only), `removed` (defaults only) or
/// `changed` (both, different values). `from` is the defaults' value,
/// `into` the local one; either is absent when only one side has the
/// key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub key: String,
    pub kind: String,
    pub from: Option<Value>,
    pub into: Option<Value>,
}

impl DiffEntry {
    /// The entry as one JSON object (the diff line's `diff` array).
    pub fn to_json(&self) -> Value {
        json!({
            "key": self.key,
            "kind": self.kind,
            "from": self.from,
            "into": self.into,
        })
    }
}

/// The diff's verdict counts (issue #163): how many keys each side
/// diverges on, and whether the two documents agree everywhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSummary {
    pub added: usize,
    pub removed: usize,
    pub changed: usize,
    pub clean: bool,
}

impl DiffSummary {
    /// The counts of `entries`, in the document order they were found.
    pub fn of(entries: &[DiffEntry]) -> Self {
        let mut added = 0;
        let mut removed = 0;
        let mut changed = 0;
        for entry in entries {
            match entry.kind.as_str() {
                "added" => added += 1,
                "removed" => removed += 1,
                _ => changed += 1,
            }
        }
        Self {
            added,
            removed,
            changed,
            clean: added + removed + changed == 0,
        }
    }

    /// The counts as one JSON object (the diff line's `summary`).
    pub fn to_json(&self) -> Value {
        json!({
            "added": self.added,
            "removed": self.removed,
            "changed": self.changed,
            "clean": self.clean,
        })
    }
}

/// The dotted keys of one document, in the document's own order:
/// top-level keys in their written order, nested tables dotted under
/// them, array-of-tables entries indexed (`models.list.0.model`).
/// Arrays stay whole values — an element-wise comparison would call
/// every reordered array a divergence, and the user's array is their
/// value, one by one. `Err` is a TOML parse error naming the side: a
/// document that does not parse is never silently compared as empty
/// (that would hide every key behind a parse failure — the silent
/// misconfiguration the diff exists to surface).
fn flatten(doc: &str, side: &str) -> Result<Vec<(String, toml::Value)>, String> {
    let mut out = Vec::new();
    let table = match toml::from_str::<toml::Value>(doc) {
        Ok(toml::Value::Table(table)) => table,
        Ok(_) => return Err(format!("the {side} document is not a TOML table")),
        Err(e) => return Err(format!("could not parse the {side} document: {e}")),
    };
    // The document's own key order, so the diff reads like the files.
    let mut keys: Vec<String> = Vec::new();
    for (key, _) in table.iter() {
        keys.push(key.clone());
    }
    for key in keys {
        let value = match table.get(&key) {
            Some(value) => value.clone(),
            None => continue,
        };
        flatten_into(&mut out, &key, &value);
    }
    Ok(out)
}

/// One key of one table, appended under `prefix` (the dotted path of
/// its parent table) with the array-of-tables indexing.
fn flatten_into(out: &mut Vec<(String, toml::Value)>, prefix: &str, value: &toml::Value) {
    match value {
        toml::Value::Table(table) => {
            for (key, inner) in table.iter() {
                let path = format!("{prefix}.{key}");
                flatten_into(out, &path, inner);
            }
        }
        other => out.push((prefix.to_string(), other.clone())),
    }
}

/// The diff of two TOML documents (issue #163), one entry per
/// diverging dotted key, in the defaults' order then the local-only
/// keys. Identical documents produce an empty diff. `Err` is a TOML
/// parse error on either side — the diff never guesses at a document
/// that does not parse.
pub fn diff_entries(defaults: &str, local: &str) -> Result<Vec<DiffEntry>, String> {
    let default_keys = flatten(defaults, "defaults")?;
    let local_keys = flatten(local, "local")?;
    let mut entries = Vec::new();
    for (key, from) in &default_keys {
        match local_keys.iter().find(|(other, _)| other == key) {
            Some((_, into)) => {
                if from != into {
                    entries.push(DiffEntry {
                        key: key.clone(),
                        kind: String::from("changed"),
                        from: Some(json_of(from)),
                        into: Some(json_of(into)),
                    });
                }
            }
            None => entries.push(DiffEntry {
                key: key.clone(),
                kind: String::from("removed"),
                from: Some(json_of(from)),
                into: None,
            }),
        }
    }
    for (key, into) in &local_keys {
        if !default_keys.iter().any(|(other, _)| other == key) {
            entries.push(DiffEntry {
                key: key.clone(),
                kind: String::from("added"),
                from: None,
                into: Some(json_of(into)),
            });
        }
    }
    Ok(entries)
}

/// The merge of two TOML documents (issue #163): the defaults
/// document with the local document's values written on top — every
/// local value preserved, every default the local document does not
/// carry filled in, structural differences kept structural. Tables are
/// filled key by key: a local table that carries only some of the
/// defaults' keys gets the missing ones filled in beneath it (the user
/// edited one knob of a table, not the table wholesale). Scalars and
/// arrays replace as whole values — the user's value wins, element-wise
/// array merging is never attempted. The merged document's text;
/// `Err` is a TOML parse error on either side.
pub fn merge_defaults(defaults: &str, local: &str) -> Result<String, String> {
    let mut merged = match toml::from_str::<toml::Value>(defaults) {
        Ok(toml::Value::Table(table)) => table,
        Ok(_) => return Err(String::from("the defaults are not a TOML table")),
        Err(e) => return Err(format!("could not parse the defaults: {e}")),
    };
    let local_table = match toml::from_str::<toml::Value>(local) {
        Ok(toml::Value::Table(table)) => table,
        Ok(_) => return Err(String::from("the local document is not a TOML table")),
        Err(e) => return Err(format!("could not parse the local document: {e}")),
    };
    for (key, value) in local_table.iter() {
        match (merged.get_mut(key), value) {
            // A shared table: fill in the keys the local table does
            // not carry, keep every local key as it is.
            (Some(toml::Value::Table(base)), toml::Value::Table(local)) => {
                fill_table(base, local);
            }
            // Everything else — scalars, arrays, a table replacing a
            // scalar and vice versa — the local value wins as one
            // value.
            _ => {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    toml::to_string(&toml::Value::Table(merged))
        .map_err(|e| format!("the merged document could not be written: {e}"))
}

/// The keys of `local` written on top of `base`: every local key wins,
/// every key `base` carries and `local` does not stays. Shared nested
/// tables recurse — the fill reaches every depth, so a local table
/// carrying one key of a deeply nested default never drops the
/// default's other keys.
fn fill_table(base: &mut toml::Table, local: &toml::Table) {
    for (key, value) in local.iter() {
        match (base.get_mut(key), value) {
            (Some(toml::Value::Table(inner)), toml::Value::Table(local_inner)) => {
                fill_table(inner, local_inner);
            }
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// The number of defaults the local document does not carry and the
/// merge therefore fills in (issue #163): the `added`-shaped count
/// from the merge's perspective — every dotted key of the defaults
/// the local document lacks. `Err` is a TOML parse error on either
/// side.
pub fn added_defaults(defaults: &str, local: &str) -> Result<usize, String> {
    let local_keys = flatten(local, "local")?;
    Ok(flatten(defaults, "defaults")?
        .iter()
        .filter(|(key, _)| !local_keys.iter().any(|(other, _)| other == key))
        .count())
}

/// The dotted keys of one document as JSON values (the diff's `from`
/// and `into` fields): `toml::Value` does not implement
/// `serde_json::Value`'s traits, so the conversion goes through the
/// generic JSON value.
fn json_of(value: &toml::Value) -> Value {
    match value {
        toml::Value::String(text) => json!(text),
        toml::Value::Integer(number) => json!(number),
        toml::Value::Float(number) => json!(number),
        toml::Value::Boolean(flag) => json!(flag),
        toml::Value::Datetime(stamp) => json!(stamp.to_string()),
        toml::Value::Array(items) => {
            json!(items.iter().map(json_of).collect::<Vec<Value>>())
        }
        toml::Value::Table(table) => {
            let mut out = Map::new();
            for (key, inner) in table.iter() {
                out.insert(key.clone(), json_of(inner));
            }
            json!(out)
        }
    }
}
