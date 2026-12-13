//! `spiral verify` — the delivery-quality sweep (ADR-0001 D8/H1 lineage,
//! spiral #91/#92/#93) and the code-quality budget (spiral #116).
//! `spiral verify deliveries` scores every closed issue of each factory
//! target on the Delivery Quality Score and appends one span per issue
//! (`delivery_verified` / `delivery_gap`); `spiral verify quality` is the
//! ratcheting quality-budget edge (capture / check / propose).
//!
//! Mode-gated per D10 via `[modes].delivery`: `off` → exit 2; `shadow` →
//! compute, report, spans, print the gap issues it would open; `on` →
//! additionally open one idempotent `factory-improvement` gap issue per
//! (issue, gate) — the H1 loop's wiring (#92).

use serde_json::json;
use spiral_core::delivery::{classify, delivery_gap_span, delivery_verified_span};
use spiral_core::delivery_gaps::openings_due;
use spiral_core::factory::Mode;
use spiral_core::intake::iso;
use spiral_exec::deliveries::{DeliverySource, GhDeliverySource};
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
    if let Some(index) = flags.iter().position(|f| f == key) {
        if let Some(next) = flags.get(index + 1) {
            return next.parse().unwrap_or(default);
        }
    }
    default
}

/// `spiral verify deliveries|quality …` — the subcommand dispatcher.
pub fn run(args: &[String]) -> i32 {
    let usage = |message: &str| -> i32 {
        eprint!(
            "spiral: {message}\n\nusage: spiral verify deliveries [--repo <owner/repo>] [--limit N]\n\n{}",
            crate::quality::USAGE
        );
        2
    };
    match args.first().map(String::as_str) {
        Some("deliveries") => deliveries(&args[1..]),
        Some("quality") => crate::quality::run(&args[1..]),
        Some(other) => usage(&format!("unrecognized subcommand: verify {other}\n")),
        None => usage("expected `verify deliveries` or `verify quality`\n"),
    }
}

/// `spiral verify deliveries [--repo <owner/repo>] [--limit N]`.
fn deliveries(flags: &[String]) -> i32 {
    let mut gh = GhDeliverySource::default();
    sweep(flags, &mut gh, None)
}

/// The sweep body: `injected` swaps the gh-backed collector for the
/// fake (tests never spawn a process or touch the network).
fn sweep(flags: &[String], source: &mut dyn DeliverySource, _injected: Option<()>) -> i32 {
    match verify_deliveries_inner(flags, source) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("verify deliveries failed: {e}");
            1
        }
    }
}

fn verify_deliveries_inner(
    flags: &[String],
    source: &mut dyn DeliverySource,
) -> Result<i32, String> {
    let (factory, factory_version) = match load_factory(std::path::Path::new(".")) {
        Ok((factory, _, version)) => (factory, version),
        Err(e) => return Err(format!("cannot load the factory definition: {e:?}")),
    };
    if verify_mode_gate(factory.modes.delivery) != 0 {
        eprintln!("delivery verification is off — refusing to start (ADR-0001 D10)");
        return Ok(2);
    }
    let opening_enabled = matches!(factory.modes.delivery, Mode::On);
    let limit = parse_u64(flags, "--limit", 20);
    let repo_filter = flags
        .iter()
        .position(|f| f == "--repo")
        .and_then(|i| flags.get(i + 1).cloned());
    let store =
        TraceStore::open(spiral_home()).map_err(|e| format!("cannot open the trace store: {e}"))?;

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
        let swept = source.collect(&target.repo, limit)?;
        for item in &swept {
            let verdict = classify(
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
                // Part 2 (#92): in `on` mode every failed gate becomes at
                // most one open improvement issue, idempotent by its
                // marker. `shadow` prints the candidates instead.
                let open_keys = source.open_gap_keys(&target.repo).unwrap_or_default();
                let openings = openings_due(&verdict, &open_keys);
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
                for opening in openings {
                    if opening_enabled {
                        if let Err(e) = source.open_gap_issue(
                            &opening.repo,
                            &opening.title,
                            &opening.body,
                            &opening.label,
                        ) {
                            eprintln!("gap issue for {} failed to open: {e}", opening.key);
                        }
                    } else {
                        eprintln!(
                            "shadow: would open delivery-gap issue for {} ({})",
                            opening.key, opening.title
                        );
                    }
                }
            }
            println!(
                "{}",
                json!({
                    "repo": verdict.repo,
                    "issue": verdict.issue,
                    "title": item.title.clone(),
                    "closed_at": item.closed_at.clone(),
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

fn append_span(store: &TraceStore, span: &spiral_core::span::Span) {
    if let Err(e) = store.append(span) {
        eprintln!("span append failed: {e}");
    }
}
