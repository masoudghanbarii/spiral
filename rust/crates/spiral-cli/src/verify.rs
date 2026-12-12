//! `spiral verify` — the delivery-quality sweep (ADR-0001 D8/H1 lineage,
//! spiral #91/#92/#93). `spiral verify deliveries` scores every closed
//! issue of each factory target on the Delivery Quality Score and appends
//! one span per issue (`delivery_verified` / `delivery_gap`).
//!
//! Mode-gated per D10 via `[modes].delivery`: `off` → exit 2; `shadow` →
//! compute, report, spans; `on` → the same plus (later, #92) the
//! improvement-issue loop.

use serde_json::json;
use spiral_core::delivery::{classify, delivery_gap_span, delivery_verified_span, DeliveryVerdict};
use spiral_core::factory::Mode;
use spiral_core::intake::iso;
use spiral_core::span::Span;
use spiral_exec::deliveries::{DeliverySource, GhDeliverySource, Swept};
use spiral_store::factory_files::load_factory;
use spiral_store::trace::{spiral_home, TraceStore};

/// The pure mode gate (tested): `0` = run the sweep, `2` = it is off.
pub fn verify_mode_gate(mode: Mode) -> i32 {
    if matches!(mode, Mode::Off) {
        2
    } else {
        0
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn parse_u64(flags: &[String], key: &str, default: u64) -> u64 {
    let mut value = default;
    let mut index = 0;
    while index < flags.len() {
        if flags[index] == key {
            if let Some(next) = flags.get(index + 1) {
                value = next.parse().unwrap_or(default);
            }
        }
        index += 1;
    }
    value
}

/// `spiral verify deliveries [--repo <owner/repo>] [--limit N]`.
pub fn run(flags: &[String]) -> i32 {
    match verify_deliveries_with(flags, None) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("verify deliveries failed: {e}");
            1
        }
    }
}

/// The sweep body, split for tests: the collector is injectable, the
/// mode gate pure.
pub fn verify_deliveries_with(
    flags: &[String],
    injected: Option<&mut dyn DeliverySource>,
) -> Result<i32, String> {
    let (factory, factory_version) = match load_factory(std::path::Path::new(".")) {
        Ok((factory, _, version)) => (factory, version),
        Err(e) => return Err(format!("cannot load the factory definition: {e:?}")),
    };
    if verify_mode_gate(factory.modes.delivery) != 0 {
        eprintln!("delivery verification is off — refusing to start (ADR-0001 D10)");
        return Ok(2);
    }
    let limit = parse_u64(flags, "--limit", 20);
    let repo_filter = flags
        .iter()
        .position(|f| f == "--repo")
        .and_then(|i| flags.get(i + 1).cloned());
    let store =
        TraceStore::open(spiral_home()).map_err(|e| format!("cannot open the trace store: {e}"))?;

    let mut gh = GhDeliverySource::default();
    let source: &mut dyn DeliverySource = match injected {
        Some(source) => source,
        None => &mut gh,
    };

    let targets: Vec<&spiral_core::factory::Target> = match &repo_filter {
        Some(repo) => factory.target.iter().filter(|t| t.repo == *repo).collect(),
        None => factory.target.iter().collect(),
    };
    if targets.is_empty() {
        eprintln!("no factory target matches {repo_filter:?}");
        return Ok(2);
    }

    let mut reported = 0usize;
    for target in &targets {
        let swept: Vec<Swept> = source.collect(&target.repo, limit)?;
        for item in swept {
            let verdict: DeliveryVerdict = classify(
                &item.fact.repo,
                item.fact.issue,
                &item.fact,
                &item.releases,
                target.cd,
                item.fact.ci_green_on_released_tree,
                item.fact.probe_ok,
            );
            let ts = iso(unix_now());
            if verdict.gaps.is_empty() {
                append_span(
                    &store,
                    &delivery_verified_span(
                        &ts,
                        &factory_version,
                        &verdict.repo,
                        verdict.issue,
                        verdict.score,
                        verdict.max,
                    ),
                );
            } else {
                append_span(
                    &store,
                    &delivery_gap_span(
                        &ts,
                        &factory_version,
                        &verdict.repo,
                        verdict.issue,
                        verdict.score,
                        verdict.max,
                        &verdict.gaps,
                    ),
                );
            }
            println!(
                "{}",
                json!({
                    "repo": verdict.repo,
                    "issue": verdict.issue,
                    "title": item.title,
                    "closed_at": item.closed_at,
                    "dqs": verdict.score,
                    "max": verdict.max,
                    "gaps": verdict.gaps.iter()
                        .map(|g| json!({"gate": g.gate.as_str(), "detail": g.detail}))
                        .collect::<Vec<_>>(),
                })
            );
            reported += 1;
        }
    }
    eprintln!("verified {reported} closed issue(s)");
    Ok(0)
}

fn append_span(store: &TraceStore, span: &Span) {
    if let Err(e) = store.append(span) {
        eprintln!("span append failed: {e}");
    }
}
