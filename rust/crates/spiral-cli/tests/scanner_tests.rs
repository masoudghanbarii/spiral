//! spiral-cli scanner contract tests (issue #287).
//!
//! Three regressions the issue names, ported to the shipped layering
//! (core parses, exec transports, the CLI prints — ADR-0001 D2):
//!
//! 1. a known-vulnerable lockfile fixture is reported — the real
//!    `requirements.txt` and `go.mod` shapes surface their published
//!    advisories (id, aliases, severity) through the scripted OSV
//!    transport, no network;
//! 2. the scanner is callable from the factory runner without human
//!    intervention — `spiral scanner <path> --json` is a pure CLI verb
//!    (no prompt, no TTY, exit 0/2) the runner's command layer can
//!    spawn, and the runner's scan hook records one `security_finding`
//!    span per advisory on the work item's trail, idempotent across
//!    re-scans;
//! 3. an unverified fix version escalates — the first pass reports the
//!    vulnerable pins, the escalated pass (the fix versions the
//!    scanner proposes) comes back zero-advisory, and a pin whose
//!    answer still carries an advisory keeps the escalated report not
//!    ok instead of shipping.

use std::process::{Command, Stdio};

use spiral_core::scanner::Ecosystem;
use spiral_core::span::{ItemRef, Stage};
use spiral_exec::sandbox_http::{FakeHttpTransport, HttpResponse};
use spiral_exec::scanner::{
    escalate_pins, scan_checkout, scan_checkout_for_run_with_source, OsvSource, ScanOutcome,
    OSV_QUERY_URL,
};
use spiral_store::trace::TraceStore;

fn fake_binary() -> &'static str {
    env!("CARGO_BIN_EXE_spiral")
}

fn run_scanner(args: &[&str]) -> std::process::Output {
    Command::new(fake_binary())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|error| panic!("spawn spiral scanner: {error}"))
}

/// A 200 OSV answer carrying `vulns`.
fn osv_response(vulns: serde_json::Value) -> HttpResponse {
    HttpResponse {
        status: 200,
        body: serde_json::json!({ "vulns": vulns }).to_string(),
        content_type: "application/json".to_string(),
    }
}

/// A clean OSV answer: the database holds nothing for the queried pin.
fn osv_clean() -> HttpResponse {
    osv_response(serde_json::json!([]))
}

/// One advisory in the OSV shape the scanner queries: introduced at
/// `0`, fixed in `fix`.
fn advisory(id: &str, aliases: &[&str], summary: &str, fix: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "summary": summary,
        "aliases": aliases,
        "database_specific": { "severity": "HIGH" },
        "affected": [{
            "ranges": [{ "type": "SEMVER",
                "events": [{ "introduced": "0" }, { "fixed": fix }] }],
        }],
    })
}

/// The pyyaml advisory the requirements fixtures answer with.
fn pyyaml_advisory() -> serde_json::Value {
    advisory(
        "GHSA-8q57-wqg4-mr73",
        &["CVE-2020-1747"],
        "pyyaml loader arbitrary code execution",
        "5.4",
    )
}

/// A fixture checkout: named files at the root of a temp dir.
fn checkout(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("tempdir: {error}"));
    for (name, text) in files {
        std::fs::write(dir.path().join(name), text)
            .unwrap_or_else(|error| panic!("write fixture: {error}"));
    }
    dir
}

// ---------------------------------------------------------------------------
// 1. A known-vulnerable fixture is reported.
// ---------------------------------------------------------------------------

#[test]
fn requirements_txt_known_vulnerable_fixture_is_reported() {
    let dir = checkout(&[(
        "requirements.txt",
        "# pinned\npyyaml==5.3.1\nrequests>=2.0\n",
    )]);

    // One scripted answer (the vulnerable pin) and a clean fallback:
    // the fix verification's re-query at 5.4 comes back empty.
    let transport = FakeHttpTransport::new()
        .with_script(vec![Ok(osv_response(serde_json::json!([
            pyyaml_advisory()
        ])))])
        .with_fallback(osv_clean());
    let report = scan_checkout(dir.path(), &OsvSource::new(&transport))
        .unwrap_or_else(|error| panic!("scan runs to an answer: {error}"));

    let findings = &report.findings;
    assert_eq!(
        findings.len(),
        1,
        "one advisory on the pinned pyyaml: {findings:?}"
    );
    let finding = &findings[0];
    assert_eq!(finding.package, "pyyaml");
    assert_eq!(finding.version, "5.3.1");
    assert_eq!(finding.ecosystem, Ecosystem::PyPI);
    assert_eq!(finding.id, "GHSA-8q57-wqg4-mr73");
    assert_eq!(finding.aliases, vec!["CVE-2020-1747".to_string()]);
    assert_eq!(finding.severity, "HIGH");
    assert_eq!(finding.fix_version.as_deref(), Some("5.4"));
    assert!(finding.fix_verified, "the re-query at the fix is clean");
    assert!(!report.ok, "the report is not ok while findings stand");

    // The unpinned requirement is out of scope: no version to query.
    let unpinned: Vec<&str> = report
        .unpinned
        .iter()
        .map(|u| u.requirement.as_str())
        .collect();
    assert!(
        unpinned.contains(&"requests>=2.0"),
        "unpinned list: {unpinned:?}"
    );

    // The queries the transport saw: the OSV query shape, once for the
    // pin and once for the fix verification.
    let queries = transport.requests();
    assert_eq!(queries.len(), 2, "one query per pin, one for the fix");
    assert_eq!(queries[0].method, "POST");
    assert_eq!(queries[0].url, OSV_QUERY_URL);
    let body: serde_json::Value =
        serde_json::from_str(queries[0].body.as_deref().unwrap_or_default())
            .unwrap_or_else(|error| panic!("query body: {error}"));
    assert_eq!(body["package"]["name"], "pyyaml");
    assert_eq!(body["package"]["ecosystem"], "PyPI");
    assert_eq!(body["version"], "5.3.1");
    let verify: serde_json::Value =
        serde_json::from_str(queries[1].body.as_deref().unwrap_or_default())
            .unwrap_or_else(|error| panic!("query body: {error}"));
    assert_eq!(verify["version"], "5.4", "the fix is re-queried");
}

#[test]
fn go_mod_known_vulnerable_fixture_is_reported() {
    let dir = checkout(&[(
        "go.mod",
        "module example.com/app\n\ngo 1.21\n\nrequire (\n\tgithub.com/gin-gonic/gin v1.6.0\n\tgolang.org/x/text v0.3.2 // indirect\n)\n",
    )]);

    let transport = FakeHttpTransport::new()
        .with_script(vec![Ok(osv_response(serde_json::json!([advisory(
            "GHSA-pp8g-72fq-9rv2",
            &["CVE-2022-27664"],
            "gin path traversal",
            "1.7.2"
        )])))])
        .with_fallback(osv_clean());
    let report = scan_checkout(dir.path(), &OsvSource::new(&transport))
        .unwrap_or_else(|error| panic!("scan runs to an answer: {error}"));

    assert_eq!(
        report.findings.len(),
        1,
        "one advisory: {:?}",
        report.findings
    );
    let finding = &report.findings[0];
    assert_eq!(finding.package, "github.com/gin-gonic/gin");
    assert_eq!(finding.version, "1.6.0");
    assert_eq!(finding.ecosystem, Ecosystem::Go);
    assert_eq!(finding.fix_version.as_deref(), Some("1.7.2"));
    // The indirect requirement is scanned too (it ships in the build).
    assert_eq!(
        report.pins.len(),
        2,
        "both requires are pins: {:?}",
        report.pins
    );
}

#[test]
fn no_lockfile_is_not_an_error() {
    let dir = checkout(&[("README.md", "# nothing here\n")]);
    let transport = FakeHttpTransport::new();
    let report = scan_checkout(dir.path(), &OsvSource::new(&transport))
        .unwrap_or_else(|error| panic!("empty scan succeeds: {error}"));
    assert!(report.ok);
    assert!(report.findings.is_empty());
    assert!(report.lockfiles.is_empty());
    assert!(
        transport.requests().is_empty(),
        "nothing to ask answered nothing"
    );
}

// ---------------------------------------------------------------------------
// 2. Callable from the factory runner without human intervention.
// ---------------------------------------------------------------------------

#[test]
fn scanner_verb_is_a_pure_cli_call() {
    let dir = checkout(&[("main.rs", "fn main() {}\n")]);
    // No lockfile: exit 0, one JSON line on stdout, no prompt, no TTY —
    // and no advisory query shipped at all (nothing to ask).
    let out = run_scanner(&[
        "scanner",
        dir.path()
            .to_str()
            .unwrap_or_else(|| panic!("fixture path is valid utf8")),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "exit 0 with no lockfile: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap_or_else(|error| panic!("utf8: {error}"));
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("one JSON line: {error}"));
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["findings"], serde_json::json!([]));
    assert_eq!(parsed["path"], dir.path().display().to_string());

    // A missing path: exit 2, one JSON error line on stdout (the
    // verb's contract — errors are reports too).
    let missing = run_scanner(&["scanner", "/nonexistent/no-such-place", "--json"]);
    assert_eq!(missing.status.code(), Some(2));
    let parsed: serde_json::Value = serde_json::from_str(
        String::from_utf8(missing.stdout)
            .unwrap_or_else(|error| panic!("utf8: {error}"))
            .trim(),
    )
    .unwrap_or_else(|error| panic!("error line is JSON: {error}"));
    assert_eq!(parsed["ok"], false);
    assert!(parsed["error"]
        .as_str()
        .unwrap_or_else(|| panic!("the error line spells the path"))
        .contains("no-such-place"));
}

/// The factory runner's scan hook, driven exactly the way `run_one`
/// drives it under `[modes] scan = "on"`: scan the run's worktree,
/// record every advisory as a `security_finding` span on the work
/// item's trail, zero humans in the loop.
#[test]
fn factory_runner_scans_worktrees_without_intervention() {
    let home = tempfile::tempdir().unwrap_or_else(|error| panic!("store home: {error}"));
    let dir = checkout(&[("requirements.txt", "pyyaml==5.3.1\n")]);

    // Script: the pass-1 pair (correlate answers the advisory, the fix
    // verification is clean) and the re-scan's identical pair; every
    // query after is clean — the clean tree's correlate hears the
    // silence and asks nothing further.
    let transport = FakeHttpTransport::new()
        .with_script(vec![
            Ok(osv_response(serde_json::json!([pyyaml_advisory()]))),
            Ok(osv_clean()),
            Ok(osv_response(serde_json::json!([pyyaml_advisory()]))),
            Ok(osv_clean()),
        ])
        .with_fallback(osv_clean());
    let source = OsvSource::new(&transport);

    let store = TraceStore::open(home.path()).unwrap_or_else(|error| panic!("open store: {error}"));
    let item = ItemRef::parse("owner/repo#7").unwrap_or_else(|error| panic!("item ref: {error}"));

    let outcome = scan_checkout_for_run_with_source(
        &store,
        "test-factory",
        &item,
        Some(3),
        dir.path(),
        "2026-12-17T00:00:00Z",
        &source,
    );
    assert_eq!(outcome, ScanOutcome::Findings(1), "one advisory recorded");

    // Every advisory is a security_finding span on the item's trail.
    let trail = store.read_item(&item);
    let findings: Vec<_> = trail
        .spans
        .iter()
        .filter(|s| s.kind == "security_finding")
        .collect();
    assert_eq!(findings.len(), 1, "one span, one advisory");
    let span = findings[0];
    assert_eq!(span.stage, Stage::Run);
    assert_eq!(span.run, Some(3));
    assert_eq!(
        span.attrs
            .get("advisory_id")
            .and_then(serde_json::Value::as_str),
        Some("GHSA-8q57-wqg4-mr73")
    );
    assert!(span.attrs.get("package").is_some());
    assert!(span.attrs.get("fix_version").is_some());
    // The span is an escalation trigger: it carries the run's repo.
    assert_eq!(
        span.attrs.get("repo").and_then(serde_json::Value::as_str),
        Some("owner/repo")
    );

    // Idempotent: the same tree re-scanned appends nothing new (the
    // span ids are derived, the store dedupes).
    let again = scan_checkout_for_run_with_source(
        &store,
        "test-factory",
        &item,
        Some(3),
        dir.path(),
        "2026-12-17T01:00:00Z",
        &source,
    );
    assert_eq!(again, ScanOutcome::Findings(1));
    let trail = store.read_item(&item);
    assert_eq!(
        trail
            .spans
            .iter()
            .filter(|s| s.kind == "security_finding")
            .count(),
        1,
        "no duplicate spans"
    );

    // A clean tree is a clean outcome: no spans, nothing recorded.
    let clean = checkout(&[("requirements.txt", "pyyaml==5.4\n")]);
    let clean_outcome = scan_checkout_for_run_with_source(
        &store,
        "test-factory",
        &item,
        Some(4),
        clean.path(),
        "2026-12-17T02:00:00Z",
        &source,
    );
    assert_eq!(clean_outcome, ScanOutcome::Clean);
    let trail = store.read_item(&item);
    assert_eq!(
        trail
            .spans
            .iter()
            .filter(|s| s.kind == "security_finding")
            .count(),
        1,
        "the clean re-scan adds nothing"
    );
}

// ---------------------------------------------------------------------------
// 3. An unverified fix version escalates to a zero-advisory version.
// ---------------------------------------------------------------------------

#[test]
fn unverified_fix_version_escalates_until_zero_advisories() {
    let dir = checkout(&[("requirements.txt", "pyyaml==5.3.1\n")]);
    let escalated_dir =
        tempfile::tempdir().unwrap_or_else(|error| panic!("escalated home: {error}"));

    // Pass 1: pyyaml 5.3.1 is vulnerable, fixed in 5.4. Pass 2 (the
    // escalated pin 5.4): zero advisories — the fallback answers clean
    // for every query the escalation's re-scan makes.
    let transport = FakeHttpTransport::new()
        .with_script(vec![
            Ok(osv_response(serde_json::json!([pyyaml_advisory()]))),
            Ok(osv_clean()),
        ])
        .with_fallback(osv_clean());
    let source = OsvSource::new(&transport);

    let report =
        scan_checkout(dir.path(), &source).unwrap_or_else(|error| panic!("pass 1: {error}"));
    assert!(!report.ok, "pass 1 is not ok while findings stand");
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.findings[0].fix_version.as_deref(), Some("5.4"));

    let escalated = escalate_pins(&report, dir.path(), escalated_dir.path(), &source)
        .unwrap_or_else(|error| panic!("escalation writes and re-verifies: {error}"));
    assert!(escalated.report.ok, "the escalated pass is ok");
    assert!(escalated.report.findings.is_empty());
    let rewritten = std::fs::read_to_string(escalated_dir.path().join("requirements.txt"))
        .unwrap_or_else(|error| panic!("rewritten fixture: {error}"));
    assert_eq!(rewritten.trim(), "pyyaml==5.4");
    assert_eq!(escalated.bumped.len(), 1);
    assert_eq!(escalated.bumped[0].from, "5.3.1");
    assert_eq!(escalated.bumped[0].to, "5.4");

    // When the escalated answer still carries an advisory, the report
    // stays NOT ok — the next escalation round re-targets, the run
    // never ships a still-vulnerable tree.
    let stubborn =
        FakeHttpTransport::new().with_fallback(osv_response(serde_json::json!([advisory(
            "GHSA-stubborn",
            &[],
            "still vulnerable",
            "5.0.0"
        )])));
    let stubborn_source = OsvSource::new(&stubborn);
    let stubborn_report = scan_checkout(dir.path(), &stubborn_source)
        .unwrap_or_else(|error| panic!("stubborn pass: {error}"));
    assert!(
        !stubborn_report.ok,
        "a still-vulnerable answer keeps the report not ok"
    );
    // The fix the report proposes is the stubborn one, so the next
    // escalation round targets 5.0.0.
    assert_eq!(
        stubborn_report.findings[0].fix_version.as_deref(),
        Some("5.0.0")
    );
    let escalated_dir =
        tempfile::tempdir().unwrap_or_else(|error| panic!("escalated home 2: {error}"));
    let escalated = escalate_pins(
        &stubborn_report,
        dir.path(),
        escalated_dir.path(),
        &stubborn_source,
    )
    .unwrap_or_else(|error| panic!("stubborn escalation: {error}"));
    assert!(!escalated.report.ok, "the escalated tree stays not ok");
    assert!(!escalated.report.findings.is_empty());
}

#[test]
fn trace_reads_are_stable_for_the_regression() {
    // The regression above leans on the trace store deduping an
    // appended span whose id a re-scan reproduces; this guard keeps
    // the trailing shape pinned — an empty trail reads stable.
    let home = tempfile::tempdir().unwrap_or_else(|error| panic!("store home: {error}"));
    let store = TraceStore::open(home.path()).unwrap_or_else(|error| panic!("open store: {error}"));
    let item = ItemRef::parse("owner/repo#9").unwrap_or_else(|error| panic!("item ref: {error}"));
    let first = store.read_item(&item).spans.len();
    let second = store.read_item(&item).spans.len();
    assert_eq!(first, second, "an empty trail reads stable");
}
