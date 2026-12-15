//! spiral_core::factory_diff — the upgrade-diff tooling for the pipeline
//! definition file (issue #215): [`diff`] compares two `factory.toml`
//! documents as value trees, reporting the leaf paths the local file
//! added, dropped and changed against a reference; [`merge`] applies the
//! reference's new defaults into the local definition while preserving
//! every local customization, flagging the conflicts for manual review.
//!
//! Pure: takes TOML text, returns data. The trees are generic
//! [`toml::Value`]s, so the two sides may come from different Spiral
//! versions whose schemas disagree — a field the older reader never knew
//! diffs as added, one the newer reader dropped as removed, and neither
//! parse fails for a field the other side does not carry (that is the
//! point of the comparison; admitting or rejecting the live definition
//! stays [`crate::factory::parse`]'s job).
//!
//! Paths are dotted, the same shape the definition's validation errors
//! speak: `budgets.run_minutes`, `models.chain`, `target`. An array is
//! one leaf at its own path (an element address inside an upgrading
//! definition is noise — the array moves as a unit); a table folds down
//! to its leaves, and an empty table is its own leaf (it carries no
//! children, so the path itself is the fact).

use std::collections::BTreeMap;

/// One leaf entry of a definition tree: a full path with the value it
/// holds there.
pub type Tree = BTreeMap<String, toml::Value>;

/// The definition document's value tree: every path from the document
/// root to a scalar leaf or an array, with the value at it. Tables
/// recurse; an empty table is its own leaf.
pub fn flatten(value: &toml::Value) -> Tree {
    let mut tree = Tree::new();
    walk(value, String::new(), &mut tree);
    tree
}

fn walk(value: &toml::Value, path: String, tree: &mut Tree) {
    if let toml::Value::Table(table) = value {
        if table.is_empty() {
            if !path.is_empty() {
                tree.insert(path, value.clone());
            }
            return;
        }
        for (key, child) in table {
            let child_path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            walk(child, child_path, tree);
        }
        return;
    }
    // A non-table (scalar or array) is a leaf. An empty path names the
    // document root: a bare scalar carries no definition.
    if !path.is_empty() {
        tree.insert(path, value.clone());
    }
}

/// One value change: the path the two definitions disagree at, with
/// both values named (the local value and the reference value). The
/// two-sided shape is the report's contract: nothing is ever only
/// inferred.
#[derive(Debug, Clone, PartialEq)]
pub struct ValueChange {
    /// The local definition's value (`None` when the local side does
    /// not carry the path at all — the `added` case).
    pub local: Option<toml::Value>,
    /// The reference definition's value (`None` when the reference
    /// side does not carry the path at all — the `removed` case).
    pub reference: Option<toml::Value>,
}

/// The differences between two definition documents, keyed by the full
/// path: local-only, reference-only and value-changed. Every map sorts
/// by path, so the report reads in the definition's field order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DefinitionDiff {
    /// Paths only the reference carries (new defaults the local
    /// definition does not know yet).
    pub added: BTreeMap<String, toml::Value>,
    /// Paths only the local definition carries (customizations the
    /// reference dropped, or a reference behind the local's version).
    pub removed: BTreeMap<String, toml::Value>,
    /// Paths both carry with different values.
    pub changed: BTreeMap<String, ValueChange>,
}

impl DefinitionDiff {
    /// Whether the documents place no leaf differently at all.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

/// Parse one definition text as its value tree. A text the toml reader
/// cannot parse fails here, naming which side and why.
fn tree_of(text: &str, what: &str) -> Result<toml::Value, String> {
    toml::from_str(text).map_err(|e| format!("{what}: {e}"))
}

/// The leaf-path differences between the local definition and the
/// reference one (issue #215).
pub fn diff(local: &str, reference: &str) -> Result<DefinitionDiff, String> {
    let local_root = tree_of(local, "the local factory.toml")?;
    let reference_root = tree_of(reference, "the reference factory.toml")?;
    let local_tree = flatten(&local_root);
    let reference_tree = flatten(&reference_root);
    let mut diff = DefinitionDiff::default();
    for (path, value) in &local_tree {
        match reference_tree.get(path) {
            Some(reference_value) if reference_value != value => {
                diff.changed.insert(
                    path.clone(),
                    ValueChange {
                        local: Some(value.clone()),
                        reference: Some(reference_value.clone()),
                    },
                );
            }
            _ => {}
        }
    }
    for path in reference_tree.keys() {
        if !local_tree.contains_key(path) {
            let value = reference_tree[path].clone();
            diff.added.insert(path.clone(), value);
        }
    }
    for path in local_tree.keys() {
        if !reference_tree.contains_key(path) {
            let value = local_tree[path].clone();
            diff.removed.insert(path.clone(), value);
        }
    }
    Ok(diff)
}

/// The merge result: the merged definition, plus the per-path report of
/// where each fact came from — the applied defaults, the preserved
/// customizations and the flags for manual review.
#[derive(Debug, Clone, PartialEq)]
pub struct DefinitionMerge {
    /// The merged definition document (serialise it with
    /// [`merged_toml`]).
    pub merged: toml::Value,
    /// Paths the merge adopted from the reference: the new defaults the
    /// local tree named identically or did not know.
    pub applied: Vec<String>,
    /// Paths where the local value kept: the user customizations
    /// preserved over the reference's change — the conflicts the merge
    /// flags for manual review, each with both values named.
    pub preserved: Vec<(String, ValueChange)>,
    /// Paths only the local definition carries, written through
    /// unchanged and flagged (the reference dropped them or never knew
    /// them; read them before trusting the file).
    pub local_only: Vec<String>,
}

impl Default for DefinitionMerge {
    fn default() -> Self {
        DefinitionMerge {
            merged: toml::Value::Table(toml::value::Table::new()),
            applied: Vec::new(),
            preserved: Vec::new(),
            local_only: Vec::new(),
        }
    }
}

/// The merged definition of `local` over `reference` (issue #215): the
/// reference's new defaults everywhere the local definition did not
/// customize, the local values preserved everywhere it did, and the
/// local-only fields carried through and flagged. The merge never
/// loses a local field — that is the whole promise.
pub fn merge(local: &str, reference: &str) -> Result<DefinitionMerge, String> {
    let local_root = tree_of(local, "the local factory.toml")?;
    let reference_root = tree_of(reference, "the reference factory.toml")?;
    let mut result = DefinitionMerge::default();
    result.merged = merge_node(
        &reference_root,
        &local_root,
        String::new(),
        &mut result.applied,
        &mut result.preserved,
        &mut result.local_only,
    );
    result.applied.sort();
    result.preserved.sort_by(|a, b| a.0.cmp(&b.0));
    result.local_only.sort();
    Ok(result)
}

/// The recursive merge of one node pair. The reference's value stands
/// unless the local tree names the same path — then the local value
/// wins and the disagreement is the flagged conflict. A table recurses;
/// a scalar or an array is a leaf.
fn merge_node(
    reference: &toml::Value,
    local: &toml::Value,
    path: String,
    applied: &mut Vec<String>,
    preserved: &mut Vec<(String, ValueChange)>,
    local_only: &mut Vec<String>,
) -> toml::Value {
    // A table recurses; anything else (a scalar or an array) is a
    // leaf. A table against a leaf is a disagreement at this node.
    if let (toml::Value::Table(reference_table), toml::Value::Table(local_table)) =
        (reference, local)
    {
        let mut merged = toml::value::Table::new();
        for (key, reference_value) in reference_table {
            let child_path = join_path(&path, key);
            match local_table.get(key) {
                Some(local_value) => {
                    let child = merge_node(
                        reference_value,
                        local_value,
                        child_path,
                        applied,
                        preserved,
                        local_only,
                    );
                    merged.insert(key.clone(), child);
                }
                None => {
                    // The local tree does not know the key: the
                    // reference's subtree is adopted wholesale, and the
                    // report accounts its leaf paths — the same shape
                    // `diff` speaks, so the two reports read alike.
                    let subtree = flatten(reference_value);
                    if subtree.is_empty() {
                        applied.push(child_path);
                    } else {
                        for leaf in subtree.keys() {
                            applied.push(join_path(&child_path, leaf));
                        }
                    }
                    merged.insert(key.clone(), reference_value.clone());
                }
            }
        }
        for (key, local_value) in local_table {
            if !reference_table.contains_key(key) {
                let child_path = join_path(&path, key);
                // A local-only field is the operator's addition or a
                // leftover from an older version: carried through and
                // flagged, never dropped — the report accounts its leaf
                // paths, the same shape `diff` and the applied list
                // speak, so the three reports read alike.
                let subtree = flatten(local_value);
                if subtree.is_empty() {
                    local_only.push(child_path);
                } else {
                    for leaf in subtree.keys() {
                        local_only.push(join_path(&child_path, leaf));
                    }
                }
                merged.insert(key.clone(), local_value.clone());
            }
        }
        return toml::Value::Table(merged);
    }
    if reference == local {
        if !path.is_empty() {
            applied.push(path.clone());
        }
        return reference.clone();
    }
    if !path.is_empty() {
        preserved.push((
            path.clone(),
            ValueChange {
                local: Some(local.clone()),
                reference: Some(reference.clone()),
            },
        ));
    }
    local.clone()
}

/// The dotted child path of one table walk (`budgets` →
/// `budgets.run_minutes`).
fn join_path(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

/// The merged definition serialised back to `factory.toml` text. A
/// tree that cannot serialise is an error naming the fact — never a
/// partial document.
pub fn merged_toml(merged: &toml::Value) -> Result<String, String> {
    toml::to_string_pretty(merged).map_err(|e| format!("factory.toml merged document: {e}"))
}

/// A definition value as the JSON the reports carry it in (`serde_json`,
/// `preserve_order`): the scalars map directly, an array maps to an
/// array, a table to an object in its document order, and a TOML
/// datetime serialises as its RFC 3339 text (the only spelling a JSON
/// consumer can read it back from).
pub fn value_to_json(value: Option<&toml::Value>) -> serde_json::Value {
    match value {
        None => serde_json::Value::Null,
        Some(toml::Value::String(text)) => serde_json::Value::String(text.clone()),
        Some(toml::Value::Integer(n)) => serde_json::Value::Number((*n).into()),
        Some(toml::Value::Float(f)) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Some(toml::Value::Boolean(b)) => serde_json::Value::Bool(*b),
        Some(toml::Value::Datetime(dt)) => serde_json::Value::String(dt.to_string()),
        Some(toml::Value::Array(items)) => {
            serde_json::Value::Array(items.iter().map(|item| value_to_json(Some(item))).collect())
        }
        Some(toml::Value::Table(table)) => {
            let mut map = serde_json::Map::new();
            for (key, item) in table {
                map.insert(key.clone(), value_to_json(Some(item)));
            }
            serde_json::Value::Object(map)
        }
    }
}
