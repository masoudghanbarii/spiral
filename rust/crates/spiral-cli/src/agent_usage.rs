//! The `/api/usage` payload (issue #5127): token usage and estimated cost
//! per agent over UTC days, read off the traces. It writes nothing and
//! needs no running daemon. Prices come from `<home>/prices.toml`.

use serde_json::Value;
use spiral_core::agent_usage::{parse_prices, report, Prices};
use spiral_store::trace::TraceStore;
use std::path::Path;

const PRICES: &str = "prices.toml";

/// The start of a `YYYY-MM-DD` day in Unix seconds; an empty or absent
/// one is no bound.
fn day(text: Option<&str>) -> Result<Option<f64>, String> {
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    spiral_core::dora::parse_date(text)
        .and_then(|_| spiral_core::scorecard::rfc3339_utc_to_epoch(&format!("{text}T00:00:00Z")))
        .map(Some)
        .ok_or_else(|| format!("not a YYYY-MM-DD date: {text}"))
}

fn prices(home: &Path) -> Result<Prices, String> {
    match std::fs::read_to_string(home.join(PRICES)) {
        Ok(text) => parse_prices(&text).map_err(|e| format!("{PRICES}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Prices::new()),
        Err(e) => Err(format!("{PRICES}: {e}")),
    }
}

/// The report of the days `from` to `to`, both included.
pub fn usage_payload(home: &Path, from: Option<&str>, to: Option<&str>) -> Result<Value, String> {
    let from = day(from)?.unwrap_or(f64::MIN);
    let until = day(to)?.map_or(f64::MAX, |start| start + 86_400.0);
    let prices = prices(home)?;
    let store = TraceStore::open(home).map_err(|e| format!("trace store: {e}"))?;
    let batch = store
        .read_all_items()
        .map_err(|e| format!("trace store listing: {e}"))?;
    let spans: Vec<_> = batch.into_spans().0.into_values().flatten().collect();
    serde_json::to_value(report(&spans, from, until, &prices)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_date_or_price_table_is_refused_and_an_empty_home_reads_empty() -> Result<(), String> {
        let home = tempfile::tempdir().map_err(|e| e.to_string())?;
        assert!(usage_payload(home.path(), Some("2026-13-01"), None).is_err());
        let empty = usage_payload(home.path(), Some(""), Some("2026-12-30"))?;
        assert_eq!(empty["agents"], serde_json::json!([]));
        std::fs::write(home.path().join(PRICES), "nonsense").map_err(|e| e.to_string())?;
        assert!(usage_payload(home.path(), None, None).is_err());
        Ok(())
    }
}
