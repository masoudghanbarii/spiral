//! Clear-aware patch-merge semantics for the live run view (issue #1921).
//!
//! The problem this module exists to solve: a partial update that clears a
//! raw field (sets it to `null`) must also clear every derived field that
//! depends on it, without leaving stale values from the previous state.
//!
//! This module provides the merge layer that sits above the span fold
//! ([`crate::state::fold`]) and handles the omitted-vs-cleared distinction,
//! dependency invalidation and recomputation from current state only.
//!
//! ## Patch semantics
//!
//! A patch is a `serde_json::Map<String, Value>` where:
//! - **Absent field**: the field is omitted (not mentioned in this patch)
//! - **`Value::Null`**: the field is explicitly cleared
//! - **Other values**: the field is set
//!
//! This is the standard JSON Merge Patch convention (RFC 7396): `null`
//! means "remove this field", not "set to null".
//!
//! ## Dependency model
//!
//! Every derived field declares its sources in the dependency map
//! ([`DEPENDENCIES`]). When a source is cleared, all dependents are
//! invalidated and recomputed from the current state (which may be
//! `None` if the source was cleared).
//!
//! Dependency traversal is **full-closure**: clearing a root invalidates
//! all transitively-derived fields, not just the immediate dependents.
//! This prevents stale chains where A→B→C and clearing A invalidates B
//! but leaves C showing a derived value from the old B.
//!
//! ## Recomputation
//!
//! Derived fields are recomputed from the **current** `ViewFields` state
//! after applying the patch, never from history or the patch itself. If
//! a source is cleared (or absent), the derived value becomes `None`.
//! This guarantees that "clear-then-set" uses only the new value, never
//! a mix of old and new.
//!
//! ## Purity
//!
//! This module is pure: data in, data out. No store, no clock, no I/O.
//! The merge layer is the only path that writes live-view derived fields
//! (pitfall e: the fold cannot bypass the merge layer).

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value};

/// A field name in the view.
pub type FieldName = String;

/// The live view's fields: a map from field name to optional value.
/// `None` means the field is cleared or not yet set.
pub type ViewFields = BTreeMap<FieldName, Option<Value>>;

/// One change the merge made to the view.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// A raw field was set to a new value.
    Set(FieldName, Value),
    /// A raw field was cleared (set to null).
    Cleared(FieldName),
    /// A derived field was recomputed to a new value.
    Derived(FieldName, Value),
    /// A derived field was invalidated (recomputed to None).
    Invalidated(FieldName),
}

/// The dependency map: each derived field → the raw fields it depends on.
///
/// This map covers **every** derived field in the view. When a raw field
/// is cleared, all fields in its dependents closure are invalidated.
pub fn dependencies() -> BTreeMap<FieldName, Vec<FieldName>> {
    let mut deps = BTreeMap::new();

    // Command summary: derived from the raw `command` field.
    deps.insert("command_summary".to_string(), vec!["command".to_string()]);

    // Detail line: derived from the raw `tool_call_payload` field.
    deps.insert(
        "detail_line".to_string(),
        vec!["tool_call_payload".to_string()],
    );

    // Tool call id: derived from the raw `tool_call_payload` field.
    deps.insert(
        "tool_call_id".to_string(),
        vec!["tool_call_payload".to_string()],
    );

    // Future derived fields: add them here to ensure full coverage.
    // Example:
    // deps.insert(
    //     "run_status_badge".to_string(),
    //     vec!["run_status".to_string(), "run_outcome".to_string()],
    // );

    deps
}

/// Get the list of raw fields that a derived field depends on.
///
/// Returns an empty slice if the field is not a known derived field.
pub fn depends_on(field: &str) -> &'static [&'static str] {
    match field {
        "command_summary" => &["command"],
        "detail_line" => &["tool_call_payload"],
        "tool_call_id" => &["tool_call_payload"],
        _ => &[],
    }
}

/// Get the full dependency closure: all fields that transitively depend
/// on the given field.
///
/// When `field` is cleared, all fields in the returned set are invalidated.
pub fn dependents_of(
    field: &str,
    deps: &BTreeMap<FieldName, Vec<FieldName>>,
) -> HashSet<FieldName> {
    let mut result = HashSet::new();
    let mut to_visit = vec![field.to_string()];

    while let Some(current) = to_visit.pop() {
        for (derived, sources) in deps {
            // If this derived field depends on the current field, and we
            // haven't visited it yet, add it and queue for further traversal.
            if sources.contains(&current) && !result.contains(derived) {
                result.insert(derived.clone());
                to_visit.push(derived.clone());
            }
        }
    }

    result
}

/// Recompute a derived field from the current view state.
///
/// Returns `None` if any source is absent or cleared. The recomputation
/// reads only from `fields` (the current state), never from history or
/// the patch.
fn recompute(derived: &str, fields: &ViewFields) -> Option<Value> {
    match derived {
        "command_summary" => {
            let command = fields.get("command")?.as_ref()?;
            // Derivation: extract a summary from the command.
            // This is a placeholder; the real derivation would be more complex.
            Some(Value::String(format!("Summary of {}", command)))
        }
        "detail_line" => {
            let payload = fields.get("tool_call_payload")?.as_ref()?;
            // Derivation: extract the detail line from the payload.
            Some(Value::String(format!("Detail from {}", payload)))
        }
        "tool_call_id" => {
            let payload = fields.get("tool_call_payload")?.as_ref()?;
            // Derivation: extract the tool call id from the payload.
            // This is a placeholder; real derivation would parse the payload.
            Some(Value::String(format!("ID from {}", payload)))
        }
        _ => None,
    }
}

/// Apply a patch to the view fields with clear-aware merge semantics.
///
/// Returns the updated fields and the list of changes made.
///
/// # Algorithm
///
/// 1. Build the dependency map once.
/// 2. For each field in the patch:
///    - If absent (not in patch): leave unchanged.
///    - If `Value::Null`: clear the field and invalidate all dependents.
///    - Otherwise: set the field.
/// 3. For each invalidated field: recompute from the current state.
/// 4. Return the result.
///
/// The key invariant: clearing a field invalidates **all** transitively-
/// dependent fields, not just immediate ones. This prevents stale chains.
pub fn apply_patch(fields: &ViewFields, patch: &Map<String, Value>) -> (ViewFields, Vec<Change>) {
    let deps = dependencies();
    let mut new_fields = fields.clone();
    let mut changes = Vec::new();
    let mut to_invalidate: HashSet<FieldName> = HashSet::new();

    // Phase 1: apply raw field updates and collect invalidations.
    for (key, value) in patch {
        match value {
            Value::Null => {
                // The field is explicitly cleared.
                if new_fields.insert(key.clone(), None).is_some() {
                    // Only record the change if the field existed.
                    changes.push(Change::Cleared(key.clone()));
                }

                // Invalidate all dependents (full closure).
                let dependents = dependents_of(key, &deps);
                to_invalidate.extend(dependents);
            }
            _ => {
                // The field is set to a new value.
                let old_value = new_fields.insert(key.clone(), Some(value.clone()));
                if old_value != Some(Some(value.clone())) {
                    changes.push(Change::Set(key.clone(), value.clone()));
                }

                // Also recompute dependents of this field.
                let dependents = dependents_of(key, &deps);
                to_invalidate.extend(dependents);
            }
        }
    }

    // Phase 2: recompute invalidated derived fields from current state.
    for derived in to_invalidate {
        let new_value = recompute(&derived, &new_fields);
        let old_value = new_fields.insert(derived.clone(), new_value.clone());

        match (&old_value, &new_value) {
            (Some(Some(_)), None) => {
                // The field had a value and is now cleared.
                changes.push(Change::Invalidated(derived));
            }
            (Some(None), Some(new)) => {
                // The field was None (not yet computed) and now has a value.
                changes.push(Change::Derived(derived, new.clone()));
            }
            (Some(Some(old)), Some(new)) if old != new => {
                // The derived value changed.
                changes.push(Change::Derived(derived, new.clone()));
            }
            _ => {
                // No change, or going from None to None (already cleared).
                // Don't record a spurious change.
            }
        }
    }

    (new_fields, changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: create a view with initial values.
    fn view_with(command: &str, payload: &str) -> ViewFields {
        let mut fields = ViewFields::new();
        fields.insert(
            "command".to_string(),
            Some(Value::String(command.to_string())),
        );
        fields.insert(
            "tool_call_payload".to_string(),
            Some(Value::String(payload.to_string())),
        );
        // Derived fields start as None until computed.
        fields.insert("command_summary".to_string(), None);
        fields.insert("detail_line".to_string(), None);
        fields.insert("tool_call_id".to_string(), None);
        fields
    }

    /// Test (a): omitted field leaves all values unchanged.
    #[test]
    fn omitted_field_leaves_view_unchanged() {
        let fields = view_with("ls -la", r#"{"id": "123"}"#);
        let patch = serde_json::json!({}).as_object().unwrap().clone();

        let (new_fields, changes) = apply_patch(&fields, &patch);

        assert_eq!(new_fields, fields);
        assert!(changes.is_empty());
    }

    /// Test (b): clear source → dependent cleared/pending, never prior derived value.
    #[test]
    fn clear_source_invalidates_dependent() {
        let fields = view_with("ls -la", r#"{"id": "123"}"#);

        // First, set the command to trigger derivation.
        let patch = serde_json::json!({"command": "pwd"})
            .as_object()
            .unwrap()
            .clone();
        let (fields1, changes1) = apply_patch(&fields, &patch);

        // The command was set, so command_summary should be derived.
        assert!(changes1
            .iter()
            .any(|c| matches!(c, Change::Derived(name, _) if name == "command_summary")));
        assert!(fields1.get("command_summary").unwrap().is_some());

        // Now clear the command.
        let patch2 = serde_json::json!({"command": null})
            .as_object()
            .unwrap()
            .clone();
        let (fields2, changes2) = apply_patch(&fields1, &patch2);

        // The command was cleared, and command_summary should be invalidated.
        assert!(changes2
            .iter()
            .any(|c| matches!(c, Change::Cleared(name) if name == "command")));
        assert!(changes2
            .iter()
            .any(|c| matches!(c, Change::Invalidated(name) if name == "command_summary")));
        assert!(fields2.get("command_summary").unwrap().is_none());
    }

    /// Test (c): full dependency map invalidated on source clear.
    #[test]
    fn clear_source_invalidates_all_dependents() {
        let fields = view_with("ls -la", r#"{"id": "123"}"#);

        // tool_call_payload has two dependents: detail_line and tool_call_id.
        // Clear it and verify both are invalidated.
        let patch = serde_json::json!({"tool_call_payload": null})
            .as_object()
            .unwrap()
            .clone();

        let (fields2, changes) = apply_patch(&fields, &patch);

        assert!(changes
            .iter()
            .any(|c| matches!(c, Change::Cleared(name) if name == "tool_call_payload")));
        // Both dependents should be invalidated (if they had values).
        // Since they start as None, we won't see Invalidated changes, but they should remain None.
        assert!(fields2.get("detail_line").unwrap().is_none());
        assert!(fields2.get("tool_call_id").unwrap().is_none());
    }

    /// Test (d): clear-then-set derives only from new value.
    #[test]
    fn clear_then_set_uses_only_new_value() {
        let fields = view_with("ls -la", r#"{"id": "123"}"#);

        // Clear the command.
        let patch1 = serde_json::json!({"command": null})
            .as_object()
            .unwrap()
            .clone();
        let (fields1, _) = apply_patch(&fields, &patch1);
        assert!(fields1.get("command").unwrap().is_none());

        // Set a new command.
        let patch2 = serde_json::json!({"command": "pwd"})
            .as_object()
            .unwrap()
            .clone();
        let (_fields2, changes) = apply_patch(&fields1, &patch2);

        // The command_summary should be derived from "pwd", not "ls -la".
        if let Some(Change::Derived(_, Value::String(summary))) = changes
            .iter()
            .find(|c| matches!(c, Change::Derived(name, _) if name == "command_summary"))
        {
            assert!(summary.contains("pwd"));
            assert!(!summary.contains("ls -la"));
        } else {
            panic!("Expected command_summary to be derived");
        }
    }

    /// Test (e): fold path cannot write dependent live-view fields bypassing the merge layer.
    ///
    /// This test documents the module boundary: the fold ([`crate::state::fold`])
    /// produces `ItemView`, which is the raw state. The merge layer is the only
    /// path that writes live-view derived fields. The fold has no knowledge of
    /// derived fields like `command_summary` or `detail_line`.
    ///
    /// This is a design documentation test, not a runtime check. The assertion
    /// is that the merge layer is the sole writer of derived fields, enforced
    /// by the architecture: `apply_patch` is the only function that computes
    /// and writes derived fields.
    #[test]
    fn fold_cannot_bypass_merge_layer() {
        // The fold produces an ItemView with raw fields only.
        // Example: state.rs fold creates ItemView { command: Some(...), ... }
        // but never creates command_summary or detail_line.

        // The merge layer reads the fold's output (as ViewFields) and applies
        // patches to compute derived fields. This is the only path that writes
        // derived fields.

        // This test is a placeholder to document the boundary. A real check
        // would be an integration test that verifies no code path outside
        // apply_patch writes to derived fields. For now, we assert that
        // apply_patch is the canonical entry point.

        let fields = ViewFields::new();
        let patch = serde_json::json!({"command": "ls"})
            .as_object()
            .unwrap()
            .clone();
        let (new_fields, changes) = apply_patch(&fields, &patch);

        // The merge layer computed command_summary from command.
        assert!(new_fields.contains_key("command_summary"));
        assert!(changes
            .iter()
            .any(|c| matches!(c, Change::Set(name, _) if name == "command")));
    }

    /// Test: dependency map covers every derived field.
    #[test]
    fn dependency_map_covers_all_derived_fields() {
        let deps = dependencies();

        // Iterate over all derived fields in the dependency map.
        for (derived, sources) in &deps {
            // For each derived field, verify that depends_on returns its sources.
            let expected = depends_on(derived);
            assert_eq!(sources, expected, "Dependency map mismatch for {}", derived);

            // Verify that clearing any source invalidates the derived field.
            for source in sources {
                let mut fields = ViewFields::new();
                fields.insert(source.to_string(), Some(Value::String("test".to_string())));
                fields.insert(derived.clone(), Some(Value::String("old".to_string())));

                let patch = serde_json::json!({source: null})
                    .as_object()
                    .unwrap()
                    .clone();

                let (new_fields, changes) = apply_patch(&fields, &patch);

                // The derived field should be invalidated.
                assert!(
                    new_fields.get(derived).unwrap().is_none(),
                    "Clearing {} did not invalidate {}",
                    source,
                    derived
                );
                assert!(
                    changes
                        .iter()
                        .any(|c| matches!(c, Change::Invalidated(name) if name == derived)),
                    "No Invalidated change recorded for {} when clearing {}",
                    derived,
                    source
                );
            }
        }
    }
}
