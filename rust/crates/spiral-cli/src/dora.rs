//! spiral_cli::dora — the DORA delivery metrics read (issue #239): the
//! whole store in two bounded passes, one fold, one JSON shape for the
//! `GET /api/dora` route and the desktop panel alike.
//!
//! The store read gathers every span the fold attributes on: the
//! per-item traces (`read_all_items`, one batch query — the batch
//! layer of issue #179) and the fleet file's item-less spans
//! (`fleet_spans`), which can still carry deployment and revert
//! records (`attrs.repo`-attributed executor records). The fold itself
//! is [`spiral_core::dora::dora_report`], pure and order-independent;
//! this module only narrows the answer: `?repo=owner/repo` and
//! `?from=&to=` at week granularity.

use serde_json::Value;
use spiral_core::dora::{parse_date, DoraReport};
use spiral_store::trace::{spiral_home, TraceStore};
use std::path::PathBuf;

/// Run one `spiral dora` pass; returns the process exit code. A
/// read-only command: the whole store, narrowed by `--repo <owner/repo>`
/// and `--from <YYYY-MM-DD>` / `--to <YYYY-MM-DD>` (both inclusive,
/// week-granular), one JSON object on stdout — the same numbers
/// `GET /api/dora` serves.
pub fn run(flags: &[String]) -> i32 {
    let mut repo = None;
    let mut from = None;
    let mut to = None;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--repo" => match flags.get(i + 1) {
                Some(value) => {
                    repo = Some(value.clone());
                    i += 1;
                }
                None => {
                    eprintln!("spiral dora: --repo needs a value (owner/repo)");
                    return 2;
                }
            },
            "--from" => match flags.get(i + 1) {
                Some(value) => {
                    from = Some(value.clone());
                    i += 1;
                }
                None => {
                    eprintln!("spiral dora: --from needs a value (YYYY-MM-DD)");
                    return 2;
                }
            },
            "--to" => match flags.get(i + 1) {
                Some(value) => {
                    to = Some(value.clone());
                    i += 1;
                }
                None => {
                    eprintln!("spiral dora: --to needs a value (YYYY-MM-DD)");
                    return 2;
                }
            },
            other => {
                eprintln!("spiral dora: unknown flag {other} (want --repo, --from, --to)");
                return 2;
            }
        }
        i += 1;
    }
    match dora_payload("", repo.as_deref(), from.as_deref(), to.as_deref()) {
        Ok(payload) => {
            println!("{payload}");
            0
        }
        Err(error) => {
            // The fail-soft shape, for the one surface that cannot
            // answer HTTP: rows and warnings empty, the reason bounded.
            println!(
                "{}",
                serde_json::json!({"rows": [], "warnings": [],
                    "error": error.chars().take(200).collect::<String>()})
            );
            1
        }
    }
}

/// The DORA payload of a store, narrowed by an exact repository and/or
/// an inclusive `from`..=`to` date range (week-granular, the bounds'
/// boundary weeks included whole). An unreadable bound is no bound —
/// the fail-soft house rule `?last=` and `?fresh_s=` follow: a typo
/// never hides the report behind an error.
pub fn dora_payload(
    home: &str,
    repo: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Value, String> {
    let report = dora_report_all(home)?;
    Ok(serde_json::to_value(&report.filtered(
        repo,
        from.and_then(parse_date),
        to.and_then(parse_date),
    ))
    .unwrap_or_else(|error| fall_back(&error.to_string())))
}

/// The whole-store read and fold: every span the store holds — item
/// traces first, then the fleet file's — through the pure DORA fold.
fn dora_report_all(home: &str) -> Result<DoraReport, String> {
    let home = if home.is_empty() {
        spiral_home()
    } else {
        PathBuf::from(home)
    };
    let store = TraceStore::open(&home).map_err(|e| format!("trace store: {e}"))?;
    let (item_spans, _) = store
        .read_all_items()
        .map_err(|e| format!("trace store listing: {e}"))?
        .into_spans();
    let mut spans = item_spans.into_values().flatten().collect::<Vec<_>>();
    spans.extend(store.fleet_spans());
    Ok(spiral_core::dora::dora_report(&spans))
}

/// The shape a failed read answers with: rows and warnings empty, the
/// reason bounded — never a panic past the HTTP surface.
fn fall_back(message: &str) -> Value {
    serde_json::json!({
        "rows": [],
        "warnings": [],
        "error": message.chars().take(200).collect::<String>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spiral_core::span::{span_id, ItemRef, Span, Stage};

    /// A deployment of `owner/repo#issue` at the timestamp.
    fn dep(item: &str, ts: &str) -> Span {
        Span::new(
            span_id("test", &format!("dep{item}{ts}")),
            ts.into(),
            Some(ItemRef::parse(item).unwrap()),
            None,
            Stage::Release,
            "release_published",
            "test",
            "test",
            serde_json::Map::new(),
        )
    }

    #[test]
    fn payload_narrows_by_repo_and_range_fail_soft() {
        let dir = std::env::temp_dir().join(format!(
            "spiral-cli-dora-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        {
            let store = TraceStore::open(&dir).unwrap();
            store
                .append(&dep("octo/app#1", "2026-11-24T10:00:00Z"))
                .unwrap();
            store
                .append(&dep("octo/lib#1", "2026-11-24T11:00:00Z"))
                .unwrap();
        }
        let home = dir.to_str().unwrap();
        // The whole store: both repositories.
        let whole = dora_payload(home, None, None, None).unwrap();
        assert_eq!(whole["rows"].as_array().unwrap().len(), 2);
        // One repository, one week.
        let narrowed = dora_payload(
            home,
            Some("octo/app"),
            Some("2026-11-23"),
            Some("2026-11-29"),
        )
        .unwrap();
        assert_eq!(narrowed["rows"].as_array().unwrap().len(), 1);
        assert_eq!(narrowed["rows"][0]["repo"], serde_json::json!("octo/app"));
        // An unreadable bound is no bound, not an error.
        let soft = dora_payload(home, None, Some("December"), None).unwrap();
        assert_eq!(soft["rows"].as_array().unwrap().len(), 2);
        // An unreadable home is the typed Err the API wraps in the
        // fail-soft shape, not a panic.
        assert!(dora_payload("/no/such/store/at/all", None, None, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
