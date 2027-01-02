//! `spiral verify quality` - the code-quality budget edge (spiral #116).
//! The measurement, the capture and the enforcement check live at the
//! workspace edge (ADR-0001 D2); the budget model, the comparison, the
//! ratchet policy and the drift proposals are the pure
//! `spiral-core::quality`.
//!
//! One measurement method serves capture and check ([`count_metric`]
//! over every `.rs` file of the budget's scope): the baseline and the
//! enforcement see the same numbers, so the comparison is reliable.
//!
//!   - `spiral verify quality capture [--root <dir>] [--allow-raise]` -
//!     measure the codebase and write the `[quality_budget]` section into
//!     `factory/factory.toml` (the baseline). The ratchet policy holds
//!     here too: a metric the new baseline would raise is declined
//!     unless `--allow-raise` is given, and every override is appended
//!     to the trace store as a `quality_budget_raised` span.
//!   - `spiral verify quality check [--root <dir>]` - measure and
//!     compare: one JSON report, pass/fail per metric with value, budget
//!     and delta; exit 0 at or below every limit, 1 on any regression,
//!     2 on usage. No budget configured is a skipped pass.
//!   - `spiral verify quality propose [--root <dir>]` - the same
//!     measurement as advisory JSON: which limits the ratchet should
//!     lower (drift guard), and the exact section text.

use serde_json::{json, Value};
use spiral_core::factory::Factory;
use spiral_core::intake::iso;
use spiral_core::quality::{
    check, quality_budget_errors, quality_budget_raised_span, ratchet, refresh_proposals,
    Measurement, QualityMetric,
};
use spiral_store::factory_files::{load_factory, save_factory_file, FactoryStoreFile};
use spiral_store::trace::{spiral_home, TraceStore};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The factory definition relative to the checkout root (ADR-0001 D9).
const FACTORY_TOML: &str = "factory/factory.toml";

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn root_of(flags: &[String]) -> Result<PathBuf, String> {
    let mut root = PathBuf::from(".");
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--root" => {
                i += 1;
                match flags.get(i) {
                    Some(value) => root = PathBuf::from(value),
                    None => return Err("--root requires a value".to_string()),
                }
            }
            // `--allow-raise` is a capture-only switch the capture reads
            // separately; every other flag is a usage error.
            "--allow-raise" => {}
            other => match other.strip_prefix("--root=") {
                Some(value) => root = PathBuf::from(value),
                None => return Err(format!("unrecognized flag: {other}")),
            },
        }
        i += 1;
    }
    Ok(root)
}

fn has_flag(flags: &[String], name: &str) -> bool {
    flags.iter().any(|f| f == name)
}

/// `spiral verify quality capture|check|propose …`.
pub fn run(args: &[String]) -> i32 {
    let (verb, flags) = match args
        .first()
        .map(String::as_str)
        .map(|verb| (verb, &args[1..]))
    {
        Some(("capture", flags)) => ("capture", flags),
        Some(("check", flags)) => ("check", flags),
        Some(("propose", flags)) => ("propose", flags),
        Some((other, _)) => {
            eprintln!(
                "spiral: unrecognized subcommand: verify quality {other}\n\n{}",
                USAGE
            );
            return 2;
        }
        None => {
            eprintln!("spiral: expected `verify quality capture|check|propose`\n\n{USAGE}");
            return 2;
        }
    };
    if let Err(message) = flags_of(flags) {
        eprintln!("spiral: {message}\n\n{USAGE}");
        return 2;
    }
    match verb {
        "capture" => match capture_with(flags, None) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("verify quality capture failed: {e}");
                1
            }
        },
        "check" => match check_with(flags) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("verify quality check failed: {e}");
                1
            }
        },
        "propose" => match propose_with(flags) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("verify quality propose failed: {e}");
                1
            }
        },
        _ => 2,
    }
}

/// The flags are pre-validated (`--root` complete, nothing unknown), so
/// a bad flag is the usage error (exit 2) every subcommand answers with.
fn flags_of(flags: &[String]) -> Result<(), String> {
    root_of(flags).map(|_| ())
}

/// The one-line usage of the subcommands (stderr on usage errors).
pub const USAGE: &str =
    "usage: spiral verify quality capture|check|propose [--root <dir>] [--allow-raise]";

/// One count of one metric over one file's text (spiral #116): the
/// whole vocabulary is a set of fixed text patterns, so the same file
/// always measures the same whatever the toolchain - the consistency the
/// ratchet's comparison stands on.
///
///   - `lint_suppressions` - `#[allow(` and `#[expect(` attributes;
///   - `panicking_calls` - `.unwrap()` and `.expect(` calls;
///   - `unsafe_blocks` - `unsafe {` blocks, `unsafe fn` and
///     `unsafe impl` items;
///   - `todo_marks` - `todo!(` and `unimplemented!(`.
pub fn count_metric(metric: &str, text: &str) -> Option<u64> {
    let count = |pattern: &str| text.matches(pattern).count() as u64;
    match metric {
        "lint_suppressions" => Some(count("#[allow(") + count("#[expect(")),
        "panicking_calls" => Some(count(".unwrap()") + count(".expect(")),
        "unsafe_blocks" => Some(count("unsafe {") + count("unsafe fn ") + count("unsafe impl ")),
        "todo_marks" => Some(count("todo!(") + count("unimplemented!(")),
        _ => None,
    }
}

/// Every `.rs` file under `dir`, recursively, sorted; `target`
/// directories (build cache, never source) are skipped.
fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let metadata = entry
            .metadata()
            .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
        if name == "target" && metadata.is_dir() {
            continue;
        }
        if metadata.is_dir() {
            rs_files(&path, out)?;
        } else if metadata.is_file() && path.extension().map(|ext| ext == "rs").unwrap_or(false) {
            out.push(path);
        }
    }
    Ok(())
}

/// The measurement (spiral #116): every known metric counted once over
/// every `.rs` file under the budget's scope (a directory relative to
/// `root`; the default is `rust/crates`). Deterministic - the same tree
/// always measures the same numbers, whatever the platform or the
/// toolchain, so capture and check compare like against like.
pub fn measure(root: &Path, scope: Option<&str>) -> Result<Vec<Measurement>, String> {
    let scope = scope.unwrap_or("rust/crates");
    let dir = root.join(scope);
    let mut files = Vec::new();
    rs_files(&dir, &mut files)?;
    if files.is_empty() {
        return Err(format!("quality budget: no .rs files under {scope}"));
    }
    let mut totals: BTreeMap<&str, u64> = BTreeMap::new();
    for file in &files {
        let text =
            fs::read_to_string(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        for metric in spiral_core::quality::KNOWN_METRICS {
            let count = count_metric(metric, &text).unwrap_or_default();
            *totals.entry(metric).or_default() += count;
        }
    }
    Ok(totals
        .into_iter()
        .map(|(name, value)| Measurement {
            name: name.to_string(),
            value,
        })
        .collect())
}

/// The capture (spiral #116): measure the codebase, ratchet the budget to
/// the measured values, write the section into `factory/factory.toml` and
/// log every overridden raise as a `quality_budget_raised` span.
/// `injected_now` pins the clock (tests; `None` is the system time).
pub fn capture_with(flags: &[String], injected_now: Option<&str>) -> Result<i32, String> {
    let root = root_of(flags)?;
    let allow_raise = has_flag(flags, "--allow-raise");
    let (factory, _, version) = load_factory(root.as_path())
        .map_err(|e| format!("cannot load the factory definition: {e}"))?;
    let measures = measure(
        root.as_path(),
        factory
            .quality_budget
            .as_ref()
            .and_then(|b| b.scope.as_deref()),
    )?;
    let new_metrics: Vec<QualityMetric> = measures
        .iter()
        .map(|m| QualityMetric {
            name: m.name.clone(),
            limit: m.value,
            since: Some(
                injected_now
                    .map(String::from)
                    .unwrap_or_else(|| iso(unix_now())),
            ),
        })
        .collect();
    let decision = ratchet(
        factory
            .quality_budget
            .as_ref()
            .map(|b| b.metrics.as_slice())
            .unwrap_or(&[]),
        &new_metrics,
        allow_raise,
    );
    if !decision.accepted {
        for decline in &decision.declines {
            eprintln!("{decline}");
        }
        return Ok(2);
    }
    let raises: Vec<Value> = decision
        .changes
        .iter()
        .filter(|c| c.action == spiral_core::quality::RatchetAction::Raised)
        .map(|c| json!({"name": c.name, "old": c.old_limit, "new": c.new_limit}))
        .collect();
    if !raises.is_empty() {
        if let Ok(store) = TraceStore::open(spiral_home()) {
            let ts = injected_now
                .map(String::from)
                .unwrap_or_else(|| iso(unix_now()));
            for change in &decision.changes {
                if change.action == spiral_core::quality::RatchetAction::Raised {
                    let span = quality_budget_raised_span(
                        &ts,
                        &version,
                        &change.name,
                        change.old_limit.unwrap_or_default(),
                        change.new_limit.unwrap_or_default(),
                    );
                    if let Err(e) = store.append(&span) {
                        eprintln!("span append failed: {e}");
                    }
                }
            }
            eprintln!(
                "quality budget raise logged: {} span(s) with the old value, the new value and the override",
                raises.len()
            );
        }
    }
    let path = root.join(FACTORY_TOML);
    let text =
        fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let budget = spiral_core::quality::QualityBudget {
        scope: factory
            .quality_budget
            .as_ref()
            .and_then(|b| b.scope.clone()),
        metrics: new_metrics,
    };
    let text = splice_section(&text, &budget.to_section());
    save_factory_file(root.as_path(), FactoryStoreFile::FactoryToml, &text)
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    println!(
        "{}",
        json!({
            "ok": true,
            "version": version,
            "action": "captured",
            "changes": decision.changes,
            "logged_raises": raises.len(),
        })
    );
    Ok(0)
}

/// The enforcement check (spiral #116): measure, compare, report. Exit 0
/// at or below every limit, 1 on any regression (the JSON says which
/// metric, by how much). A factory without a quality budget passes with
/// `skipped`.
pub fn check_with(flags: &[String]) -> Result<i32, String> {
    let root = root_of(flags)?;
    let (factory, version) = factory_of(&root)?;
    let Some(budget) = &factory.quality_budget else {
        println!(
            "{}",
            json!({"ok": true, "skipped": "no quality budget configured"})
        );
        return Ok(0);
    };
    let measures = measure(root.as_path(), budget.scope.as_deref())?;
    let report = check(budget, &measures)?;
    let proposals = refresh_proposals(&measures, budget);
    println!(
        "{}",
        json!({
            "ok": report.ok,
            "version": version,
            "metrics": report.entries,
            "refresh_proposals": proposals,
        })
    );
    Ok(if report.ok { 0 } else { 1 })
}

/// The drift guard (spiral #116): the proposed lowering, advisory, exit 0
/// the section text the capture would write when the ratchet is
/// accepted, exactly as a proposed configuration change.
pub fn propose_with(flags: &[String]) -> Result<i32, String> {
    let root = root_of(flags)?;
    let (factory, _) = factory_of(&root)?;
    let Some(budget) = &factory.quality_budget else {
        println!(
            "{}",
            json!({"ok": true, "skipped": "no quality budget configured"})
        );
        return Ok(0);
    };
    let measures = measure(root.as_path(), budget.scope.as_deref())?;
    let proposals = refresh_proposals(&measures, budget);
    let proposed: Vec<QualityMetric> = measures
        .iter()
        .map(|m| QualityMetric {
            name: m.name.clone(),
            limit: m.value,
            since: Some(iso(unix_now())),
        })
        .collect();
    println!(
        "{}",
        json!({
            "ok": true,
            "proposals": proposals,
            "section": to_section_of(&proposed),
        })
    );
    Ok(0)
}

fn to_section_of(metrics: &[QualityMetric]) -> String {
    spiral_core::quality::QualityBudget {
        scope: None,
        metrics: metrics.to_vec(),
    }
    .to_section()
}

fn factory_of(root: &Path) -> Result<(Factory, String), String> {
    let (factory, _, version) =
        load_factory(root).map_err(|e| format!("cannot load the factory definition: {e}"))?;
    Ok((factory, version))
}

/// The enforcement hook of the verification pipeline (spiral #116):
/// `spiral factory check` runs this - measuring the codebase against the
/// configured budget - so a PR that regresses a metric fails the factory
/// step of CI and cannot merge. `Ok(None)` is no budget (nothing to
/// enforce); `Ok(Some(errors))` are the failure messages.
pub fn enforce_quality_budget(
    root: &Path,
    factory: &Factory,
) -> Result<Option<Vec<String>>, String> {
    let Some(budget) = &factory.quality_budget else {
        return Ok(None);
    };
    let problems = quality_budget_errors(budget);
    if !problems.is_empty() {
        return Ok(Some(problems));
    }
    let measures = measure(root, budget.scope.as_deref())?;
    match check(budget, &measures) {
        Ok(report) if report.ok => Ok(Some(Vec::new())),
        Ok(report) => Ok(Some(
            report
                .to_string()
                .lines()
                .map(String::from)
                .collect::<Vec<_>>(),
        )),
        Err(e) => Err(e),
    }
}

/// The `[quality_budget]` section replaced in place: an existing section
/// (with its `[[quality_budget.metrics]]` tables) is cut from the first
/// `[quality_budget]` header to the next table header, and the new
/// section is spliced in at the same place; without an existing section
/// the new one is appended.
pub fn splice_section(text: &str, section: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let Some(start) = lines.iter().position(|l| l.trim() == "[quality_budget]") else {
        let mut all = lines;
        if all.last().map(|l| !l.trim().is_empty()).unwrap_or(false) {
            all.push("");
        }
        let mut out = all.join("\n");
        out.push('\n');
        out.push_str(section);
        return out;
    };
    let mut i = start + 1;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        // The section ends at its next table header; its own
        // `[[quality_budget.metrics]]` sub-tables are part of it.
        if trimmed.starts_with('[')
            && !trimmed.starts_with("[[quality_budget.")
            && !trimmed.starts_with("[quality_budget.")
        {
            break;
        }
        i += 1;
    }
    let mut out: Vec<String> = lines[..start].iter().map(|l| l.to_string()).collect();
    out.push(String::new());
    out.extend(section.lines().map(String::from));
    out.extend(lines[i..].iter().map(|l| l.to_string()));
    let mut text = out.join("\n");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counters_count_their_patterns() {
        let text = "#[allow(dead_code)]\nlet x = o.unwrap();\nlet y = e.expect(\"m\");\nunsafe { 1 };\nunsafe fn f() {}\ntodo!(\"t\");\n";
        assert_eq!(count_metric("lint_suppressions", text), Some(1));
        assert_eq!(count_metric("panicking_calls", text), Some(2));
        assert_eq!(count_metric("unsafe_blocks", text), Some(2));
        assert_eq!(count_metric("todo_marks", text), Some(1));
        assert_eq!(count_metric("not_a_metric", text), None);
        assert_eq!(count_metric("lint_suppressions", "clean"), Some(0));
    }

    #[test]
    fn the_splice_replaces_the_whole_section_in_place() {
        let text = "a = 1\n[quality_budget]\n[[quality_budget.metrics]]\nname = \"todo_marks\"\nlimit = 1\n[watch]\nminutes = 10\n";
        let glued = splice_section(
            text,
            "[quality_budget]\n[[quality_budget.metrics]]\nname = \"todo_marks\"\nlimit = 2\n",
        );
        assert!(glued.contains("limit = 2"), "{glued}");
        assert!(!glued.contains("limit = 1"), "{glued}");
        assert!(glued.contains("[watch]"), "{glued}");
        let appended = splice_section("a = 1\n", "[quality_budget]\n");
        assert!(appended.ends_with("[quality_budget]\n"), "{appended}");
    }
}
