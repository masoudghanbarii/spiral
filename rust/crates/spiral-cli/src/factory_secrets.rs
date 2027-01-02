//! `factory_secrets` — the shared secret-scope audit report behind
//! `GET /api/factory/secrets` and `spiral factory secrets` (issue #470).
//!
//! Both surfaces call this one function so the CLI, the dashboard API
//! and the rendered factory view read the exact effective secret scopes
//! the daemon enforces. Identifiers only — no secret value is ever read
//! or serialized here.

use serde_json::{json, Map, Value};
use spiral_core::secret_scope::{self, SecretScopeReport};
use spiral_store::factory_files::load_factory;
use std::collections::BTreeSet;
use std::path::Path;

/// Build the JSON audit value for a checkout's factory definition and
/// its known secret store (`<data_root>/secrets`). `known_override`
/// supplies an explicit known-identifier set (offline audit / tests)
/// instead of listing the store directory.
pub fn secret_scope_report_value(
    factory_root: &Path,
    data_root: &Path,
    known_override: Option<BTreeSet<String>>,
) -> Result<Value, String> {
    let (factory, _, version) = load_factory(factory_root).map_err(|e| e.errors.join("\n"))?;
    let known =
        known_override.unwrap_or_else(|| spiral_store::secrets::list_secret_names(data_root));
    let report = secret_scope::report(&factory, &known);
    Ok(report_to_json(&report, &version))
}

fn report_to_json(report: &SecretScopeReport, version: &str) -> Value {
    let mut by_profile = Map::new();
    let mut by_target = Map::new();
    for profile in &report.profiles {
        if let Ok(value) = serde_json::to_value(profile) {
            by_profile.insert(profile.profile.clone(), value.clone());
            if let Some(target) = &profile.target {
                by_target.insert(target.clone(), value);
            }
        }
    }
    let mut root = match serde_json::to_value(report) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    root.insert("ok".to_string(), Value::Bool(true));
    root.insert(
        "factory_version".to_string(),
        Value::String(version.to_string()),
    );
    root.insert("by_profile".to_string(), Value::Object(by_profile));
    root.insert("by_target".to_string(), Value::Object(by_target));
    Value::Object(root)
}

/// HTTP body + status for `GET /api/factory/secrets` (and its alias).
pub fn payload(factory_root: &Path, data_root: &Path) -> (u16, Vec<u8>) {
    match secret_scope_report_value(factory_root, data_root, None) {
        Ok(value) => (
            200,
            serde_json::to_vec_pretty(&value).unwrap_or_else(|_| b"{\"ok\":true}".to_vec()),
        ),
        Err(message) => (
            500,
            serde_json::to_vec_pretty(&json!({
                "ok": false,
                "error": "invalid_factory",
                "message": message,
            }))
            .unwrap_or_else(|_| b"{\"ok\":false}".to_vec()),
        ),
    }
}
