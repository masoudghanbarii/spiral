//! The `/api/forecast` (issue #5008) and `/api/alerts` (issue #5240)
//! payloads. Both read the traces and the definition afresh each time, so
//! a changed `factory.toml` is judged at once and nothing is cached.

use std::path::Path;

use serde_json::{json, Value};
use spiral_core::factory::Factory;
use spiral_store::trace::TraceStore;

fn definition(root: &Path) -> Result<(Factory, String), String> {
    let (factory, _, version) = spiral_store::factory_files::load_factory(root)
        .map_err(|e| format!("factory definition: {e}"))?;
    Ok((factory, version))
}

/// The hourly run cap projected at `now`, the burn rate taken over
/// `window` minutes (5 to 1440, default 60).
pub fn forecast_payload(
    home: &Path,
    root: &Path,
    window: Option<&str>,
    now: i64,
) -> Result<Value, String> {
    let minutes = match window.filter(|text| !text.is_empty()) {
        None => 60,
        Some(text) => text
            .parse::<u64>()
            .ok()
            .filter(|minutes| (5..=1440).contains(minutes))
            .ok_or("window_minutes must be 5 to 1440")?,
    };
    let (factory, version) = definition(root)?;
    let store = TraceStore::open(home).map_err(|e| format!("trace store: {e}"))?;
    let (items, unreadable) = store
        .read_all_items()
        .map_err(|e| format!("trace store listing: {e}"))?
        .into_spans();
    // A gap would read as room under the cap: say nothing instead.
    if unreadable > 0 {
        return Err(format!("{unreadable} item traces cannot be read"));
    }
    let spans: Vec<_> = items.into_values().flatten().collect();
    let forecast =
        spiral_core::forecast::forecast(&spans, factory.budgets.runs_per_hour, now, minutes * 60);
    let mut payload = serde_json::to_value(forecast).map_err(|e| e.to_string())?;
    payload["allowance_source"] = json!("factory.toml [budgets] runs_per_hour");
    payload["factory"] = json!(version);
    payload["built_at"] = json!(now);
    Ok(payload)
}

/// Every `[[alert]]` rule judged at `now`.
pub fn alerts_payload(home: &Path, root: &Path, now: i64) -> Result<Value, String> {
    let (factory, _) = definition(root)?;
    let store = TraceStore::open(home).map_err(|e| format!("trace store: {e}"))?;
    // A day that cannot be read would read as a healthy stream.
    let spans = store
        .fleet_spans_strict()
        .map_err(|e| format!("trace store fleet read: {e}"))?;
    let alerts = spiral_core::stream_alerts::judge(&factory.alert, &spans, now);
    Ok(json!({"alerts": alerts, "built_at": now}))
}
