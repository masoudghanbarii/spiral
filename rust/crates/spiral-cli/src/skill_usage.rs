//! The `/api/skills` payload (issue #5233): per-skill invocations read off
//! the traces against the repository's `factory/skills`. It writes nothing
//! and needs no running daemon.

use serde_json::Value;
use spiral_core::skill_usage::{report, SkillFilter};
use spiral_store::trace::TraceStore;
use std::path::Path;

/// The start of a `YYYY-MM-DD` day in Unix seconds; an empty one is no
/// bound.
fn day(text: Option<&str>) -> Result<Option<f64>, String> {
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    spiral_core::dora::parse_date(text)
        .and_then(|_| spiral_core::scorecard::rfc3339_utc_to_epoch(&format!("{text}T00:00:00Z")))
        .map(Some)
        .ok_or_else(|| format!("not a YYYY-MM-DD date: {text}"))
}

/// The report under the (already decoded) `(key, value)` filters
/// `project`, `provider`, `model`, `from` and `to` (both days included).
pub fn skills_payload(
    home: &Path,
    factory_root: &Path,
    query: &[(String, String)],
) -> Result<Value, String> {
    let get = |key: &str| {
        query
            .iter()
            .find(|(name, value)| name == key && !value.is_empty())
            .map(|(_, value)| value.clone())
    };
    let filter = SkillFilter {
        project: get("project"),
        provider: get("provider"),
        model: get("model"),
        from: day(get("from").as_deref())?,
        until: day(get("to").as_deref())?.map(|start| start + 86_400.0),
    };
    // A registry that does not load still leaves the recorded skills.
    let (registry, registry_error) = match spiral_store::factory_files::load_skillset(factory_root)
    {
        Ok(set) => (
            set.skills.into_iter().map(|skill| skill.name).collect(),
            None,
        ),
        Err(e) => (Vec::new(), Some(e.to_string())),
    };
    let store = TraceStore::open(home).map_err(|e| format!("trace store: {e}"))?;
    let batch = store
        .read_all_items()
        .map_err(|e| format!("trace store listing: {e}"))?;
    let traces = batch.into_spans().0;
    let mut payload = serde_json::to_value(report(
        traces.values().map(Vec::as_slice),
        &registry,
        &filter,
    ))
    .map_err(|e| e.to_string())?;
    if let Some(error) = registry_error {
        payload["registry_error"] = error.into();
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::skills::{skill_decision_span, SkillDecision};
    use spiral_core::span::ItemRef;

    /// Replay: a stored decision reaches the payload with its origin.
    #[test]
    fn a_stored_decision_is_reported_and_a_bad_date_refused() -> Result<(), String> {
        let home = tempfile::tempdir().map_err(|e| e.to_string())?;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let store = TraceStore::open(home.path()).map_err(|e| e.to_string())?;
        let item = ItemRef::parse("o/r#7").map_err(|e| e.to_string())?;
        let decision = SkillDecision::Selected {
            name: "plan-feature".into(),
            version: 1,
            description: String::new(),
            condition: 0,
            stop_rules: Vec::new(),
        };
        store
            .append(&skill_decision_span(
                &item,
                3,
                1,
                &decision,
                "2026-12-30T10:00:00Z",
                "v1",
            ))
            .map_err(|e| e.to_string())?;
        let pair = |key: &str, value: &str| (key.to_string(), value.to_string());
        let payload = skills_payload(
            home.path(),
            &root,
            &[pair("project", "o/r"), pair("to", "2026-12-30")],
        )?;
        assert_eq!(payload["skills"][0]["skill"], "plan-feature");
        assert_eq!(payload["skills"][0]["invocations"], 1);
        assert_eq!(payload["skills"][0]["records"][0]["item"], "o/r#7");
        assert_eq!(payload["skills"][0]["records"][0]["run"], 3);
        let unused = payload["unused"].as_array().ok_or("no unused list")?;
        assert!(unused.contains(&"code-review".into()));
        assert!(skills_payload(home.path(), &root, &[pair("from", "2026-13-01")]).is_err());
        Ok(())
    }
}
