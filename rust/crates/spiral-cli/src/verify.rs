//! `spiral verify` - the delivery-quality sweep (ADR-0001 D8/H1 lineage,
//! spiral #91/#92/#93) and the code-quality budget (spiral #116).
//! `spiral verify deliveries` scores every closed issue of each factory
//! target on the Delivery Quality Score and appends one span per issue
//! (`delivery_verified` / `delivery_gap`); `spiral verify quality` is the
//! ratcheting quality-budget edge (capture / check / propose).
//!
//! Mode-gated per D10 via `[modes].delivery`: `off` → exit 2; `shadow` →
//! compute, report, spans, print the gap issues it would open; `on` →
//! additionally open one idempotent `factory-improvement` gap issue per
//! (issue, gate) - the H1 loop's wiring (#92).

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

/// The value of `key`, from its first use. Every use must bring one: a
/// bare or misread flag must never widen or resize the sweep unsaid.
fn value_of<'a>(flags: &'a [String], key: &str) -> Result<Option<&'a str>, String> {
    let mut first = None;
    for (index, _) in flags.iter().enumerate().filter(|(_, f)| *f == key) {
        match flags.get(index + 1) {
            Some(value) if !value.starts_with("--") => {
                first.get_or_insert(value.as_str());
            }
            _ => return Err(format!("{key} needs a value (argument {})", index + 1)),
        }
    }
    Ok(first)
}

/// The sweep's `--repo` and `--limit`.
fn sweep_flags(flags: &[String]) -> Result<(Option<&str>, u64), String> {
    let limit = match value_of(flags, "--limit")? {
        Some(text) => text
            .parse()
            .map_err(|_| format!("--limit needs a number, not `{text}`"))?,
        None => 20,
    };
    Ok((value_of(flags, "--repo")?, limit))
}

/// `spiral verify deliveries|quality …` - the subcommand dispatcher.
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
        Some("qa") => qa(&args[1..]),
        Some(other) => usage(&format!("unrecognized subcommand: verify {other}\n")),
        None => usage("expected `verify deliveries`, `verify quality` or `verify qa`\n"),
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
    let (repo_filter, limit) = match sweep_flags(flags) {
        Ok(read) => read,
        Err(why) => {
            eprintln!("spiral: {why}");
            return Ok(2);
        }
    };
    let (factory, factory_version) = match load_factory(std::path::Path::new(".")) {
        Ok((factory, _, version)) => (factory, version),
        Err(e) => return Err(format!("cannot load the factory definition: {e:?}")),
    };
    if verify_mode_gate(factory.modes.delivery) != 0 {
        eprintln!("delivery verification is off - refusing to start (ADR-0001 D10)");
        return Ok(2);
    }
    let opening_enabled = matches!(factory.modes.delivery, Mode::On);
    let store =
        TraceStore::open(spiral_home()).map_err(|e| format!("cannot open the trace store: {e}"))?;

    let targets: Vec<&spiral_core::factory::Target> = match &repo_filter {
        Some(repo) => factory.target.iter().filter(|t| t.repo == **repo).collect(),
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

/// `spiral verify qa` - the daily structured QA verification run
/// (spiral #343).
///
/// Reads the feature map, works out which rows its code covers has
/// moved, re-verifies each on a fresh stack, records the outcome, files
/// the regressions a pass-to-fail transition produced, and surfaces the
/// blocked rows so incomplete coverage is visible instead of silent.
///
///   --map <path>       the feature-map file (default `docs/feature-map.yml`)
///   --hash <sha>       the code state under test; defaults to the
///                      working tree's HEAD SHA
///   --changed <path>   a path that changed since the last run; repeatable
///   --stamp <rfc3339>  the timestamp recorded on re-verified rows
///   --json             emit the report as JSON instead of Markdown
///
/// Exit status: `0` when nothing regressed, `1` when a regression was
/// filed, `2` when the map could not be read.
pub const QA_USAGE: &str = "\
usage: spiral verify qa [--map <path>] [--hash <sha>] [--changed <path>]... \
[--stamp <rfc3339>] [--json]

Daily structured QA verification (spiral #343): re-verify the feature-map
rows whose code changed, file the regressions, surface the blocked rows.
";

fn qa(flags: &[String]) -> i32 {
    let mut map_path = std::path::PathBuf::from("docs/feature-map.yml");
    let mut hash: Option<String> = None;
    let mut changed: Vec<String> = Vec::new();
    let mut stamp: Option<String> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--map" => match flags.get(i + 1) {
                Some(v) => {
                    map_path = std::path::PathBuf::from(v);
                    i += 2;
                }
                None => {
                    eprintln!("spiral: --map needs a path\n{QA_USAGE}");
                    return 2;
                }
            },
            "--hash" => match flags.get(i + 1) {
                Some(v) => {
                    hash = Some(v.clone());
                    i += 2;
                }
                None => {
                    eprintln!("spiral: --hash needs a value\n{QA_USAGE}");
                    return 2;
                }
            },
            "--changed" => match flags.get(i + 1) {
                Some(v) => {
                    changed.push(v.clone());
                    i += 2;
                }
                None => {
                    eprintln!("spiral: --changed needs a path\n{QA_USAGE}");
                    return 2;
                }
            },
            "--stamp" => match flags.get(i + 1) {
                Some(v) => {
                    stamp = Some(v.clone());
                    i += 2;
                }
                None => {
                    eprintln!("spiral: --stamp needs a value\n{QA_USAGE}");
                    return 2;
                }
            },
            "--json" => {
                as_json = true;
                i += 1;
            }
            other => {
                eprintln!("spiral: unrecognized flag: {other}\n{QA_USAGE}");
                return 2;
            }
        }
    }

    let text = match std::fs::read_to_string(&map_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!(
                "spiral: cannot read feature map {}: {e}",
                map_path.display()
            );
            return 2;
        }
    };
    let map = match spiral_core::feature_map::parse_map(&text) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("spiral: {e}");
            return 2;
        }
    };

    let current = hash.unwrap_or_else(head_sha);
    let stamp = stamp.unwrap_or_else(|| spiral_core::intake::iso(unix_now()));

    // The probe the daily pass uses: a row whose assertions cannot
    // execute is blocked, never skipped. Without a stack runner wired
    // in, every assertion is unexecutable - which the run reports as
    // blocked coverage rather than as a silent pass.
    let (next, report) =
        spiral_core::feature_map::verify_map(&map, &changed, &current, &stamp, &probe_unavailable);

    if let Err(e) = std::fs::write(&map_path, spiral_core::feature_map::render_map(&next)) {
        eprintln!(
            "spiral: cannot write feature map {}: {e}",
            map_path.display()
        );
    }

    emit_blocked_spans(&report, &next);

    if as_json {
        println!("{}", qa_json(&report, &current));
    } else {
        print!("{}", spiral_core::feature_map::render_report(&report));
    }

    if report.has_regressions() {
        1
    } else {
        0
    }
}

/// The probe used when no stack runner is wired in: the assertions
/// cannot execute, so the row is blocked. This is the pitfall-2 rule at
/// the CLI edge - an unexecutable row is surfaced, never passed.
fn probe_unavailable(
    row: &spiral_core::feature_map::FeatureRow,
) -> spiral_core::feature_map::Outcome {
    let _ = row;
    spiral_core::feature_map::Outcome::Blocked
}

/// Append one trace span per blocked row, so the dashboard shows that
/// verification coverage is incomplete (spiral #343, pitfall 2). The
/// spans are fleet-level (`item: None`): a blocked row belongs to the
/// map, not to a work item.
fn emit_blocked_spans(
    report: &spiral_core::feature_map::RunReport,
    map: &spiral_core::feature_map::FeatureMap,
) {
    if report.blocked.is_empty() {
        return;
    }
    let home = spiral_home();
    let Ok(store) = TraceStore::open(&home) else {
        return;
    };
    let ts = spiral_core::intake::iso(unix_now());
    for payload in spiral_core::feature_map::blocked_events(report, map) {
        let feature = payload
            .get("feature")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let span = spiral_core::span::Span::new(
            spiral_core::span::span_id("spiral", &format!("{ts}|feature_map_blocked|{feature}")),
            ts.clone(),
            None,
            None,
            spiral_core::span::Stage::Intake,
            spiral_core::feature_map::BLOCKED_EVENT,
            "spiral",
            "",
            {
                let mut attrs = serde_json::Map::new();
                attrs.insert("feature".to_string(), payload.clone());
                attrs.insert(
                    "coverage".to_string(),
                    serde_json::Value::String("incomplete".to_string()),
                );
                attrs
            },
        );
        append_span(&store, &span);
    }
}

/// The JSON form of a pass report.
fn qa_json(report: &spiral_core::feature_map::RunReport, current: &str) -> String {
    json!({
        "code_hash": current,
        "rows_run": report.results.len(),
        "passed": report.passed(),
        "blocked": report.blocked,
        "reverified": report.reverified,
        "regressions": report.regressions.iter().map(|r| json!({
            "feature": r.feature,
            "expected": r.expected,
            "observed": r.observed,
            "baseline": r.baseline,
            "current": r.current,
        })).collect::<Vec<_>>(),
    })
    .to_string()
}

/// The working tree's HEAD SHA, used as the default code state under
/// test. `None` when the tree is not a git checkout.
fn head_sha() -> String {
    std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::sweep_flags;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn a_flag_without_its_value_is_refused_by_name() {
        for (line, why) in [
            ("--limit", "--limit needs a value (argument 1)"),
            ("--repo", "--repo needs a value (argument 1)"),
            ("--repo --limit 5", "--repo needs a value (argument 1)"),
            ("--repo o/r --repo", "--repo needs a value (argument 3)"),
            ("--limit 5 --limit", "--limit needs a value (argument 3)"),
            ("--limit ten", "--limit needs a number, not `ten`"),
        ] {
            assert_eq!(sweep_flags(&args(line)), Err(why.to_string()), "{line}");
        }
    }

    #[test]
    fn whole_flags_read_as_before() {
        assert_eq!(sweep_flags(&[]), Ok((None, 20)));
        let line = args("--repo o/r --limit 5 --limit 9");
        assert_eq!(sweep_flags(&line), Ok((Some("o/r"), 5)));
    }
}
