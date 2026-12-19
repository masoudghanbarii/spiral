//! spiral_cli::scanner — the `spiral scanner` verb (issue #287): the
//! operator edge of the dependency-vulnerability scanner. One checkout
//! in, one JSON report out: every lockfile the tree holds (Go modules,
//! PyPI pins), every advisory the OSV database answers for the resolved
//! pins — severity, aliases, affected ranges folded into the advisory
//! id — and every fix version verified by re-querying the database at
//! the proposed version.
//!
//! `--escalate <dir>` additionally writes the verified bumps into a
//! copy of the tree at <dir> and re-scans the copy (the re-verification
//! loop: a fix version that still answers advisories moves the target
//! to the next fix, an unpatched advisory marks itself unverified).
//!
//! Exit codes: 0 when the scan ran to an answer (the report's `ok`
//! carries the merge-gate colour), 2 when it could not (missing path,
//! unreadable lockfile, a database that did not answer) — the error
//! report is one JSON line with `ok: false`.

use spiral_core::scanner::{AdvisorySource, ScanReport};
use spiral_exec::scanner::{escalate_pins, scan_checkout, OsvSource};

/// The usage text other `spiral` verbs carry; `--help` prints it.
pub const USAGE: &str = "usage: spiral scanner <path> [--json] [--escalate <dir>]\n\n\
the dependency-vulnerability scanner of issue #287: walk <path> for the\n\
lockfiles it recognises (go.mod, go.sum, requirements.txt), resolve the\n\
pins and query the OSV advisory database for every resolved version —\n\
one `security_finding` fact per advisory. Every fix version is verified\n\
by re-querying the database at the proposed version; a fix that still\n\
answers advisories is escalated past, and an advisory with no `fixed`\n\
event reports no fix at all. `--escalate <dir>` also writes the verified\n\
bumps into a copy of the tree at <dir> and re-scans the copy. One JSON\n\
report on stdout: exit 0 when the scan ran to an answer (its `ok` field\n\
carries the gate colour), 2 on error\n";

/// The verb's entry: parse the flags, run the scan over the shipped
/// OSV bridge (one bounded `curl` per query), print the report.
pub fn run(args: &[String]) -> i32 {
    // The real edge: OSV over the shared curl transport (issue #287 —
    // no new HTTP client, ADR-0001 D13).
    let transport = spiral_exec::sandbox_http::CurlTransport::new();
    run_with_source(args, &OsvSource::new(&transport))
}

/// The injectable entry the tests drive (ADR-0001 D2): identical
/// behavior, the advisory database behind a fake.
pub fn run_with_source(args: &[String], source: &impl AdvisorySource) -> i32 {
    let mut json = false;
    let mut escalate: Option<String> = None;
    let mut path: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => json = true,
            "--help" | "-h" => {
                print!("{USAGE}");
                return 0;
            }
            "--escalate" => {
                index += 1;
                match args.get(index) {
                    Some(dir) => escalate = Some(dir.clone()),
                    None => {
                        println!("{}", error_line("--escalate needs a directory argument"));
                        return 2;
                    }
                }
            }
            other => {
                if other.starts_with("--") {
                    println!("{}", error_line(&format!("unrecognized flag: {other}")));
                    return 2;
                }
                if path.is_some() {
                    println!("{}", error_line("one path at a time"));
                    return 2;
                }
                path = Some(other.to_string());
            }
        }
        index += 1;
    }
    let Some(path) = path else {
        println!(
            "{}",
            error_line("usage: spiral scanner <path> [--json] [--escalate <dir>]")
        );
        return 2;
    };
    let root = std::path::Path::new(&path);
    if !root.is_dir() {
        println!("{}", error_line(&format!("no such directory: {path}")));
        return 2;
    }
    let report = match scan_checkout(root, source) {
        Ok(report) => report,
        Err(e) => {
            println!("{}", error_line(&e));
            return 2;
        }
    };
    let escalated = match &escalate {
        Some(dir) => match escalate_pins(&report, root, std::path::Path::new(dir), source) {
            Ok(escalated) => Some(escalated),
            Err(e) => {
                println!("{}", error_line(&e));
                return 2;
            }
        },
        None => None,
    };
    if json {
        println!("{}", report_line(&path, &report, escalated.as_ref()));
    } else {
        print_report(&path, &report, escalated.as_ref());
    }
    0
}

/// One JSON report line: the scan's gate colour, its findings and —
/// with `--escalate` — the escalated tree's re-verification.
fn report_line(
    path: &str,
    report: &ScanReport,
    escalated: Option<&spiral_core::scanner::Escalated>,
) -> String {
    let mut value = serde_json::json!({
        "ok": report.ok,
        "path": path,
        "lockfiles": report.lockfiles,
        "pins": report.pins,
        "unpinned": report.unpinned,
        "findings": report.findings,
    });
    if let Some(escalated) = escalated {
        value["escalated"] = serde_json::json!({
            "ok": escalated.report.ok,
            "findings": escalated.report.findings,
            "bumped": escalated.bumped,
        });
    }
    value.to_string()
}

/// The error edge: one JSON line, `ok: false`, the error spelled.
fn error_line(error: &str) -> String {
    serde_json::json!({ "ok": false, "error": error }).to_string()
}

/// The human report: the verb's summary, one finding per line.
fn print_report(
    path: &str,
    report: &ScanReport,
    escalated: Option<&spiral_core::scanner::Escalated>,
) {
    println!(
        "scan {}: {} lockfile(s), {} pin(s), {} finding(s) — {}",
        path,
        report.lockfiles.len(),
        report.pins.len(),
        report.findings.len(),
        if report.ok { "ok" } else { "action needed" },
    );
    for finding in &report.findings {
        println!(
            "  {} {}@{} — {} ({}), fix: {}",
            finding.lockfile,
            finding.package,
            finding.version,
            finding.id,
            finding.severity,
            finding.fix_version.as_deref().unwrap_or("none named"),
        );
    }
    if let Some(escalated) = escalated {
        println!(
            "escalated: {} bump(s), {} finding(s) after the bump",
            escalated.bumped.len(),
            escalated.report.findings.len(),
        );
    }
}
