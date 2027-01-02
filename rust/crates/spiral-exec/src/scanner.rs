//! spiral_exec::scanner - the dependency-vulnerability scanner's edge
//! (issue #287, ADR-0001 D2). The pure half lives in
//! `spiral_core::scanner` (parsing, correlation, escalation planning);
//! everything that touches the world sits here: the OSV advisory
//! queries over the shared [`HttpTransport`] edge (the same
//! one-bounded-`curl` shape the fleet sandbox ships - no new HTTP
//! client, ADR-0001 D13), the lockfile discovery over the checked-out
//! tree, the escalated-tree writing, and the `security_finding` spans
//! the run's trail records.
//!
//! The scan fails closed: an unreadable lockfile or a database answer
//! that cannot be parsed is an error the caller sees, never a silent
//! "no advisories".

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use spiral_core::scanner::{
    bump_plan, canonical_name, correlate, parse_advisories, parse_go_mod, parse_go_sum,
    parse_requirements, rewrite_go_mod, rewrite_requirements, security_finding_span, Advisory,
    AdvisorySource, Ecosystem, Escalated, Lockfile, Pin, PinChange, Query, ScanReport,
    SECURITY_FINDING_KIND,
};
use spiral_core::span::ItemRef;
use spiral_store::trace::{AppendStatus, TraceStore};

use crate::sandbox_http::{CurlTransport, HttpRequest, HttpTransport, TransportError};

/// The OSV batch-query endpoint (issue #287): `POST` a package query,
/// read `{"vulns": [...]}` back.
pub const OSV_QUERY_URL: &str = "https://api.osv.dev/v1/query";

/// The advisory database behind the scan: every query posts to OSV over
/// the injected transport (the shipped [`CurlTransport`], the tests'
/// `FakeHttpTransport` - no test touches a network, ADR-0001 D2).
/// Anything but a 200 is an error - the scan never reads a 5xx as
/// "clean".
pub struct OsvSource<'a> {
    transport: &'a dyn HttpTransport,
}

impl<'a> OsvSource<'a> {
    /// The OSV-backed advisory source over `transport`.
    pub fn new(transport: &'a dyn HttpTransport) -> Self {
        OsvSource { transport }
    }
}

impl AdvisorySource for OsvSource<'_> {
    fn advisories(&self, query: &Query) -> Result<Vec<Advisory>, String> {
        let request = HttpRequest::new("POST", OSV_QUERY_URL)
            .with_header("Content-Type", "application/json")
            .with_body(query.to_body());
        let response = self
            .transport
            .send(&request)
            .map_err(|TransportError { detail }| format!("osv query failed: {detail}"))?;
        if response.status != 200 {
            return Err(format!("osv query answered status {}", response.status));
        }
        parse_advisories(&response.body)
    }
}

// ------------------------------------------------------------- discovery

/// The lockfile names the scanner recognises: Go modules (`go.mod`,
/// `go.sum`) and PyPI pins (`requirements.txt` and its `requirements-…`
/// variants).
fn lockfile_name(file_name: &str) -> Option<&'static str> {
    match file_name {
        "go.mod" => Some("go.mod"),
        "go.sum" => Some("go.sum"),
        _ => {
            if file_name == "requirements.txt"
                || (file_name.starts_with("requirements-") && file_name.ends_with(".txt"))
            {
                Some("requirements.txt")
            } else {
                None
            }
        }
    }
}

/// Directories the walk never enters: VCS internals and dependency
/// trees of dependency trees.
fn skippable(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | "vendor" | ".venv" | "venv" | "__pycache__"
    )
}

/// Every recognised lockfile under `root`, as `(name, relative path,
/// absolute path)`, walked breadth-deep to [`SCAN_MAX_DEPTH`] levels,
/// entries in sorted order - the same tree always lists the same.
fn discover_lockfiles(root: &Path) -> Result<Vec<(String, PathBuf, PathBuf)>, String> {
    let mut found = Vec::new();
    walk(root, root, 0, &mut found)?;
    Ok(found)
}

fn walk(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<(String, PathBuf, PathBuf)>,
) -> Result<(), String> {
    if depth > SCAN_MAX_DEPTH {
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("{} unreadable: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();
    for path in entries {
        let name = match path.file_name().and_then(|name| name.to_str()) {
            Some(name) => name.to_string(),
            None => continue,
        };
        let file_type = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            if skippable(&name) {
                continue;
            }
            walk(root, &path, depth + 1, out)?;
        } else if let Some(kind) = lockfile_name(&name) {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .display()
                .to_string();
            out.push((kind.to_string(), PathBuf::from(relative), path));
        }
    }
    Ok(())
}

/// How deep the tree walk reaches (issue #287: a checkout's own
/// lockfiles - not vendored forests).
const SCAN_MAX_DEPTH: usize = 4;

// ----------------------------------------------------------------- scan

/// Scan one checked-out tree (issue #287, step 1): discover the
/// lockfiles, resolve the pins, query the advisory database for every
/// resolved version and verify each advisory's fix. `ok` is true only
/// when nothing matched - and only after every query the scan needed
/// actually returned; a database failure is the scan's failure, never a
/// green tree.
pub fn scan_checkout(root: &Path, source: &impl AdvisorySource) -> Result<ScanReport, String> {
    let mut lockfiles = Vec::new();
    let mut pins = Vec::new();
    let mut scoped: Vec<(Pin, String)> = Vec::new();
    let mut unpinned = Vec::new();
    let mut seen: BTreeSet<(String, String, Ecosystem)> = BTreeSet::new();
    for (name, relative, absolute) in discover_lockfiles(root)? {
        let text =
            fs::read_to_string(&absolute).map_err(|e| format!("{relative:?} unreadable: {e}"))?;
        lockfiles.push(Lockfile {
            name: name.clone(),
            path: relative.display().to_string(),
        });
        let parsed: Vec<Pin> = match name.as_str() {
            "go.mod" => parse_go_mod(&text),
            "go.sum" => parse_go_sum(&text),
            _ => {
                let (pins, unpinned_here) = parse_requirements(&text);
                unpinned.extend(unpinned_here);
                pins
            }
        };
        for pin in parsed {
            let key = (
                canonical_name(&pin.package, pin.ecosystem),
                pin.version.clone(),
                pin.ecosystem,
            );
            if seen.insert(key) {
                scoped.push((pin.clone(), name.clone()));
                pins.push(pin);
            }
        }
    }
    let refs: Vec<(&Pin, &str)> = scoped
        .iter()
        .map(|(pin, name)| (pin, name.as_str()))
        .collect();
    let findings = correlate(&refs, source)?;
    Ok(ScanReport {
        ok: findings.is_empty(),
        findings,
        pins,
        unpinned,
        lockfiles,
    })
}

/// Write the bump plan into a copy of the tree at `escalated_dir`
/// (issue #287, step 4): every file is copied, the lockfiles the plan
/// names are rewritten (stale hashes of bumped pins dropped), and the
/// copy is re-scanned - `escalated.ok` is true only when the escalated
/// tree asks the advisory database and hears nothing back.
pub fn escalate_pins(
    report: &ScanReport,
    source_dir: &Path,
    escalated_dir: &Path,
    source: &impl AdvisorySource,
) -> Result<Escalated, String> {
    let mut bumps_by_file: BTreeMap<String, Vec<PinChange>> = BTreeMap::new();
    for bump in bump_plan(report) {
        bumps_by_file
            .entry(bump.lockfile.clone())
            .or_default()
            .push(bump);
    }
    copy_tree_rewriting(source_dir, escalated_dir, &bumps_by_file)?;
    let rewritten = scan_checkout(escalated_dir, source)?;
    Ok(Escalated {
        report: rewritten,
        bumped: bump_plan(report),
    })
}

/// The copy behind [`escalate_pins`]: every file under `source_dir`
/// lands at the same relative path under `escalated_dir`, the lockfiles
/// named in `bumps_by_file` rewritten on the way. An `escalated_dir`
/// inside the source tree is skipped - a copy never grows a copy.
fn copy_tree_rewriting(
    source_dir: &Path,
    escalated_dir: &Path,
    bumps_by_file: &BTreeMap<String, Vec<PinChange>>,
) -> Result<(), String> {
    fs::create_dir_all(escalated_dir)
        .map_err(|e| format!("{:?} not writable: {e}", escalated_dir.display()))?;
    copy_walk(
        source_dir,
        source_dir,
        escalated_dir,
        escalated_dir,
        bumps_by_file,
    )
}

fn copy_walk(
    root: &Path,
    dir: &Path,
    escalated_dir: &Path,
    escalated_root: &Path,
    bumps_by_file: &BTreeMap<String, Vec<PinChange>>,
) -> Result<(), String> {
    if dir.starts_with(escalated_root) {
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| format!("{} unreadable: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();
    for path in entries {
        if path.starts_with(escalated_root) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            if skippable(name) {
                continue;
            }
            let target = escalated_dir.join(name);
            fs::create_dir_all(&target)
                .map_err(|e| format!("{:?} not writable: {e}", target.display()))?;
            copy_walk(root, &path, &target, escalated_root, bumps_by_file)?;
        } else {
            let target = escalated_dir.join(path.strip_prefix(root).unwrap_or(&path));
            // The bumps are keyed by the lockfile's kind (`go.mod`,
            // `go.sum`, `requirements.txt` - every `requirements-…`
            // variant rides under the same kind), the file name alone
            // can differ.
            match bumps_by_file
                .iter()
                .find(|(kind, _)| Some(kind.as_str()) == lockfile_name(name))
            {
                Some((kind, bumps)) => {
                    rewrite_lockfile(&path, &target, kind, bumps)?;
                }
                None => {
                    fs::copy(&path, &target)
                        .map_err(|e| format!("{:?} not copied: {e}", path.display()))?;
                }
            }
        }
    }
    Ok(())
}

/// One lockfile rewritten into its copy (issue #287, step 4): the same
/// parser's inverse - the pin lines the bumps name change, everything
/// else byte-identical.
fn rewrite_lockfile(
    source: &Path,
    target: &Path,
    name: &str,
    bumps: &[PinChange],
) -> Result<(), String> {
    let text = fs::read_to_string(source).map_err(|e| format!("{name} unreadable: {e}"))?;
    let rewritten = match name {
        "go.mod" | "go.sum" => rewrite_go_mod(&text, bumps),
        _ => rewrite_requirements(&text, bumps),
    };
    fs::write(target, rewritten).map_err(|e| format!("{name} not written: {e}"))
}

// ----------------------------------------------------------------- trail

/// Why a scan's run-hook step ended (issue #287): nothing to report,
/// `n` findings recorded on the item's trail, or the scan itself
/// failed (fail closed, never a green tree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanOutcome {
    /// Zero advisories across every resolved pin.
    Clean,
    /// `n` advisories recorded as `security_finding` spans.
    Findings(usize),
    /// The scan could not run to an answer.
    Failed,
}

/// The runner's scan hook (issue #287): once per successful run whose
/// factory arms the scanner, the run's worktree is scanned and one
/// `security_finding` span per advisory lands on the work item's
/// trail - no human review in the loop, the run's own record. A
/// re-scan of the same tree appends nothing new: the spans' ids derive
/// from the findings, the store dedupes.
///
/// Fail-soft like every trail step: a scan that cannot answer records
/// the failure on stderr and returns [`ScanOutcome::Failed`] - the run
/// proceeds, the gap is visible in the attempt's comment channel.
pub fn scan_checkout_for_run(
    store: &TraceStore,
    factory_version: &str,
    item: &ItemRef,
    run: Option<u64>,
    checkout_dir: &Path,
    ts: &str,
) -> ScanOutcome {
    // The real edge: OSV over the shared curl transport (issue #287 -
    // no new HTTP client, ADR-0001 D13).
    let transport = CurlTransport::new();
    scan_checkout_for_run_with_source(
        store,
        factory_version,
        item,
        run,
        checkout_dir,
        ts,
        &OsvSource::new(&transport),
    )
}

/// The injectable twin of [`scan_checkout_for_run`] (ADR-0001 D2): the
/// runner's scan behavior exactly, the advisory database behind an
/// injected source so the regression tests script it instead of
/// dialling a network.
pub fn scan_checkout_for_run_with_source(
    store: &TraceStore,
    factory_version: &str,
    item: &ItemRef,
    run: Option<u64>,
    checkout_dir: &Path,
    ts: &str,
    source: &impl AdvisorySource,
) -> ScanOutcome {
    let repo = format!("{}/{}", item.owner, item.repo);
    let report = match scan_checkout(checkout_dir, source) {
        Ok(report) => report,
        Err(e) => {
            eprintln!("spiral runner: dependency scan failed for {item}: {e}");
            return ScanOutcome::Failed;
        }
    };
    record_findings(store, item, run, &repo, &report, ts, factory_version);
    if report.ok {
        ScanOutcome::Clean
    } else {
        ScanOutcome::Findings(report.findings.len())
    }
}

/// Append one `security_finding` span per finding (issue #287, step 5),
/// idempotent by the span id. Append failures are logged, never
/// swallowed silently - a trail the store refused is one the operator
/// can see.
pub fn record_findings(
    store: &TraceStore,
    item: &ItemRef,
    run: Option<u64>,
    repo: &str,
    report: &ScanReport,
    ts: &str,
    factory_version: &str,
) -> usize {
    let mut recorded = 0_usize;
    for finding in &report.findings {
        let span = security_finding_span(item, run, finding, repo, ts, factory_version);
        match store.append(&span) {
            Ok(AppendStatus::Appended) => {
                recorded += 1;
            }
            Ok(AppendStatus::Duplicate) => {}
            Ok(AppendStatus::Superseded) => {}
            Err(e) => eprintln!("spiral runner: security_finding span: {e}"),
        }
    }
    recorded
}

/// The span `security_finding` kinds the trail gains (issue #287), for
/// the tests and the tooling that assert on the vocabulary.
pub fn finding_span_kind() -> &'static str {
    SECURITY_FINDING_KIND
}

// ----------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox_http::{FakeHttpTransport, HttpResponse};
    use serde_json::json;
    use spiral_core::scanner::bump_plan_for;
    use spiral_core::span::{span_id, Span};

    fn vulns(ids: &[(&str, &str)]) -> String {
        let mut out = Vec::new();
        for (id, fixed) in ids {
            if fixed.is_empty() {
                out.push(json!({"id": id, "database_specific": {"severity": "HIGH"},
                    "affected": [{"ranges": [{"type": "SEMVER", "events": [{"introduced": "0"}]}]}]}));
            } else {
                out.push(json!({"id": id, "database_specific": {"severity": "HIGH"},
                    "affected": [{"ranges": [{"type": "SEMVER", "events": [
                        {"introduced": "0"}, {"fixed": fixed}]}]}]}));
            }
        }
        json!({"vulns": out}).to_string()
    }

    /// A temp dir with one file written: the fixtures' shape.
    fn checkout(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap_or_else(|e| panic!("{e}"));
        }
        dir
    }

    /// A checkout with both ecosystems' lockfiles; the fake answers
    /// clean for everything (the body's shape is recorded for the
    /// request-side assertions elsewhere).
    #[test]
    fn clean_checkout_is_ok_and_names_its_lockfiles() {
        let dir = checkout(&[
            ("requirements.txt", "pyyaml==5.3.1\n"),
            (
                "go.mod",
                "module m\nrequire github.com/x/y v0.1.0\ngo 1.21\n",
            ),
        ]);
        let fake = FakeHttpTransport::new().with_fallback(HttpResponse {
            status: 200,
            body: String::new(),
            content_type: "application/json".to_string(),
        });
        let source = OsvSource::new(&fake);
        let report = scan_checkout(dir.path(), &source).unwrap_or_else(|e| panic!("{e}"));
        assert!(report.ok);
        assert_eq!(report.pins.len(), 2);
        assert_eq!(report.lockfiles.len(), 2);
        // Every pin was queried: one request per resolved version.
        assert_eq!(fake.requests().len(), 2);
        let body = fake.requests()[0].body.clone().unwrap_or_default();
        assert!(body.contains("\"ecosystem\""), "OSV query body: {body}");
    }

    /// A vulnerable pin answers findings; `ok` is false.
    #[test]
    fn vulnerable_pin_is_found_and_recorded() {
        let dir = checkout(&[("requirements.txt", "pyyaml==5.3.1\n")]);
        let fake = FakeHttpTransport::new()
            .with_fallback(HttpResponse::new(200, vulns(&[("GHSA-y", "5.4")])));
        let source = OsvSource::new(&fake);
        let report = scan_checkout(dir.path(), &source).unwrap_or_else(|e| panic!("{e}"));
        assert!(!report.ok);
        assert_eq!(report.findings.len(), 1);
        assert_eq!(report.findings[0].id, "GHSA-y");
        assert_eq!(report.findings[0].fix_version.as_deref(), Some("5.4"));
    }

    /// A transport failure is an error, never a silent clean scan.
    #[test]
    fn transport_failure_fails_closed() {
        let dir = checkout(&[("requirements.txt", "pyyaml==5.3.1\n")]);
        let fake = FakeHttpTransport::new().with_fallback(HttpResponse::new(503, "busy"));
        let source = OsvSource::new(&fake);
        assert!(scan_checkout(dir.path(), &source).is_err());
    }

    /// The escalation writes a rewritten copy and re-verifies it green.
    #[test]
    fn escalation_rewrites_and_reverifies() {
        let dir = checkout(&[("requirements.txt", "# c\npyyaml==5.3.1\n")]);
        let escalated_dir = dir.path().join("escalated");
        // The base scan: vulnerable with a verified fix at 5.4 - the
        // re-query at 5.4 (the second request) answers clean.
        let fake = FakeHttpTransport::new().with_script(vec![
            Ok(HttpResponse::new(200, vulns(&[("GHSA-y", "5.4")]))),
            Ok(HttpResponse::new(200, String::new())),
        ]);
        let source = OsvSource::new(&fake);
        let report = scan_checkout(dir.path(), &source).unwrap_or_else(|e| panic!("{e}"));
        assert!(!report.ok);
        let escalated = escalate_pins(&report, dir.path(), &escalated_dir, &source)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(escalated.bumped.len(), 1);
        assert_eq!(escalated.bumped[0].to, "5.4");
        assert!(escalated.report.ok, "the escalated tree re-verifies clean");
        let rewritten = std::fs::read_to_string(escalated_dir.join("requirements.txt"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            rewritten, "# c\npyyaml==5.4\n",
            "rewritten copy: {rewritten}"
        );
    }

    /// Where the bump leaves the tree still vulnerable, the escalated
    /// report says so: the next fix target is the advisory's later fix.
    #[test]
    fn stubborn_advisory_escalates_the_target() {
        let dir = checkout(&[("requirements.txt", "x==0.1.0\n")]);
        let escalated_dir = dir.path().join("escalated");
        // The advisory's fix: 0.2.0, but 0.2.0 still matches later - the
        // record's answer at every version is the same vulnerability.
        let fake = FakeHttpTransport::new()
            .with_fallback(HttpResponse::new(200, vulns(&[("GHSA-s", "0.2.0")])));
        let source = OsvSource::new(&fake);
        let report = scan_checkout(dir.path(), &source).unwrap_or_else(|e| panic!("{e}"));
        assert!(!report.ok);
        let escalated = escalate_pins(&report, dir.path(), &escalated_dir, &source)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            !escalated.report.ok,
            "the escalated tree is still vulnerable"
        );
        let rewritten = std::fs::read_to_string(escalated_dir.join("requirements.txt"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(rewritten, "x==0.2.0\n");
        assert!(!escalated.report.findings.is_empty());
        assert_eq!(
            bump_plan_for(&report, "requirements.txt")
                .first()
                .map(|b| b.to.as_str()),
            Some("0.2.0")
        );
        // The span the trail would carry, in open vocabulary.
        assert_eq!(finding_span_kind(), "security_finding");
    }

    /// The run hook records one span per finding on the item's trail -
    /// idempotent across a re-scan of the same tree.
    #[test]
    fn run_hook_records_idempotent_spans() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let dir = checkout(&[("requirements.txt", "pyyaml==5.3.1\n")]);
        let fake = FakeHttpTransport::new()
            .with_fallback(HttpResponse::new(200, vulns(&[("GHSA-y", "5.4")])));
        let source = OsvSource::new(&fake);
        let report = scan_checkout(dir.path(), &source).unwrap_or_else(|e| panic!("{e}"));
        let store = TraceStore::open(home.path()).unwrap_or_else(|e| panic!("{e}"));
        let item = ItemRef::parse("owner/repo#7").unwrap_or_else(|e| panic!("{e}"));
        let recorded = record_findings(
            &store,
            &item,
            Some(3),
            "owner/repo",
            &report,
            "2026-12-17T00:00:00Z",
            "fac",
        );
        assert_eq!(recorded, 1);
        let again = record_findings(
            &store,
            &item,
            Some(3),
            "owner/repo",
            &report,
            "2026-12-17T01:00:00Z",
            "fac",
        );
        assert_eq!(again, 0, "the same tree dedupes");
        let trail = store.read_item(&item);
        let findings: Vec<&Span> = trail
            .spans
            .iter()
            .filter(|s| s.kind == SECURITY_FINDING_KIND)
            .collect();
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0]
                .attrs
                .get("advisory_id")
                .and_then(serde_json::Value::as_str),
            Some("GHSA-y")
        );
        assert_eq!(findings[0].run, Some(3));
        let raw = json!({
            "package": "pyyaml",
            "version": "5.3.1",
            "ecosystem": "PyPI",
            "advisory_id": "GHSA-y",
            "fix_version": "5.4",
            "repo": "owner/repo",
            "lockfile": "requirements.txt",
        })
        .to_string();
        assert_eq!(findings[0].id, span_id("spiral", &raw));
    }
}
