//! spiral_core::scanner — the dependency-vulnerability scanner's pure half
//! (issue #287, ADR-0001 D2). Lockfile parsing (Go modules, PyPI pins),
//! advisory correlation, and fix-version verification: given the resolved
//! pins of a checkout and an advisory database, judge every pin for known
//! advisories, propose the minimum fix version, and re-verify that target
//! version until it holds zero advisories (a bump that leaves the package
//! vulnerable is escalated past, or marked unverified when none exists).
//!
//! The I/O half — the OSV client over an HTTP transport, the lockfile
//! discovery and rewriting, the store appends — is `spiral_exec::scanner`.
//! Nothing here touches the network, the clock or the filesystem: bytes
//! in, data out.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map};
use std::cmp::Ordering;
use std::collections::BTreeMap;

use crate::span::{span_id, ItemRef, Span, Stage};

/// The span kind of one reported advisory (issue #287): an open-vocabulary
/// record on the work item's trace, so findings are visible on the
/// dashboard and can trigger factory actions later.
pub const SECURITY_FINDING_KIND: &str = "security_finding";

/// A package's canonical spelling for advisory queries: Go module paths
/// are verbatim; PyPI names canonicalise per PEP 503 (lowercase, `-`/`_`
/// /`.` runs folded to one `-`).
pub fn canonical_name(name: &str, ecosystem: Ecosystem) -> String {
    match ecosystem {
        Ecosystem::Go => name.to_string(),
        Ecosystem::PyPI => name
            .to_lowercase()
            .split(['-', '_', '.'])
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-"),
    }
}

/// The ecosystems the scanner reads lockfiles for (issue #287): Go
/// modules (`go.mod` / `go.sum`) and PyPI pins (`requirements.txt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Ecosystem {
    Go,
    PyPI,
}

impl Ecosystem {
    /// The ecosystem name the OSV database spells this with.
    pub fn as_osv(self) -> &'static str {
        match self {
            Ecosystem::Go => "Go",
            Ecosystem::PyPI => "PyPI",
        }
    }

    /// The public registry the ecosystem's versions resolve from.
    pub fn registry(self) -> &'static str {
        match self {
            Ecosystem::Go => "proxy.golang.org",
            Ecosystem::PyPI => "pypi.org",
        }
    }
}

/// One resolved lockfile pin: the package name as the lockfile spells it,
/// its resolved version (Go's `v` prefix is read off), the ecosystem, and
/// whether the pin is an indirect (transitive) requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Pin {
    pub package: String,
    pub version: String,
    pub ecosystem: Ecosystem,
    pub indirect: bool,
}

impl Pin {
    /// The query the advisory database sees for this pin.
    pub fn query(&self) -> Query {
        Query {
            name: canonical_name(&self.package, self.ecosystem),
            version: self.version.clone(),
            ecosystem: self.ecosystem,
        }
    }
}

/// One advisory query into the database: the canonical package name, its
/// resolved version and the OSV ecosystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub name: String,
    pub version: String,
    pub ecosystem: Ecosystem,
}

impl Query {
    /// The OSV batch-query request body the query serialises to.
    pub fn to_body(&self) -> String {
        serde_json::to_string(&json!({
            "package": { "name": self.name, "ecosystem": self.ecosystem.as_osv() },
            "version": self.version,
        }))
        .unwrap_or_else(|_| "{}".to_string())
    }
}

/// A lockfile line that names a package without a resolvable version —
/// outside the scan's scope, and recorded so the report says why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Unpinned {
    pub requirement: String,
    pub reason: String,
}

/// One lockfile the scanner recognised: the file name it answered under
/// and its path relative to the scanned root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Lockfile {
    pub name: String,
    pub path: String,
}

/// One advisory the database returned for a resolved pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub package: String,
    pub version: String,
    pub ecosystem: Ecosystem,
    /// The advisory's primary id (a GHSA or CVE id, as the source spells it).
    pub id: String,
    pub aliases: Vec<String>,
    pub severity: String,
    /// The lockfile the pin came from.
    pub lockfile: String,
    /// The minimum fix version re-verified against the database (`None`
    /// when the advisory names no fix), with [`Finding::fix_verified`]
    /// telling verification from proposal: `false` means the target still
    /// matched advisories — the escalation must keep going.
    pub fix_version: Option<String>,
    pub fix_verified: bool,
}

/// One verified pin bump: `from` is the pin the lockfile holds, `to` the
/// fix version the escalated tree would pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PinChange {
    pub package: String,
    pub from: String,
    pub to: String,
    pub lockfile: String,
}

/// The scanner's report for one checkout (issue #287, step 3): every
/// advisory found with its severity and verified fix, plus the pins,
/// unpinned lines and lockfiles the tree resolved to. `ok` is the
/// merge-gate colour: `false` while any finding stands.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ScanReport {
    pub ok: bool,
    pub findings: Vec<Finding>,
    pub pins: Vec<Pin>,
    pub unpinned: Vec<Unpinned>,
    pub lockfiles: Vec<Lockfile>,
}

/// The escalation's outcome (issue #287, step 4): the re-verified report
/// of the rewritten lockfiles, plus the bumps that took it there.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Escalated {
    pub report: ScanReport,
    pub bumped: Vec<PinChange>,
}

/// Every advisory database the scanner can ask (issue #287, step 2).
/// The shipped implementation posts to OSV over a transport in
/// `spiral_exec`; fakes script it in the tests, so no test touches a
/// network.
pub trait AdvisorySource {
    /// The advisories the database holds for one resolved package
    /// version. A transport failure is an error, never read as "no
    /// advisories" — the scan must fail closed, not green.
    fn advisories(&self, query: &Query) -> Result<Vec<Advisory>, String>;
}

/// One advisory in the OSV record's shape the scanner works on: the id,
/// the aliases, the source's severity word, and the versions known to
/// fix it (sorted, deduplicated — empty when the record names no
/// `fixed` event, an advisory with no patch).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advisory {
    pub id: String,
    pub aliases: Vec<String>,
    pub severity: String,
    pub fixes: Vec<String>,
}

/// The OSV batch-query response body: `{"vulns": [ … ]}`. An empty body
/// or an empty object reads as no advisories; a malformed one is an
/// error, never a silent zero (the fail-closed rule the scan's verdicts
/// stand on).
pub fn parse_advisories(body: &str) -> Result<Vec<Advisory>, String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| format!("osv answer is not JSON: {e}"))?;
    let Some(vulns) = value.get("vulns") else {
        // OSV answers `{}` — no `vulns` key at all — for a clean query.
        return Ok(Vec::new());
    };
    let Some(vulns) = vulns.as_array() else {
        return Err("osv answer's 'vulns' is not a list".to_string());
    };
    Ok(vulns.iter().map(parse_advisory).collect())
}

fn parse_advisory(vuln: &serde_json::Value) -> Advisory {
    let id = vuln
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let aliases = vuln
        .get("aliases")
        .and_then(serde_json::Value::as_array)
        .map(|aliases| {
            aliases
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let severity = vuln
        .get("database_specific")
        .and_then(|specific| specific.get("severity"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            vuln.get("severity")
                .and_then(serde_json::Value::as_array)
                .and_then(|entries| entries.first())
                .and_then(|entry| entry.get("score"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "unknown".to_string());
    let mut fixes = Vec::new();
    for affected in vuln
        .get("affected")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
    {
        for range in affected
            .get("ranges")
            .and_then(serde_json::Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            for event in range
                .get("events")
                .and_then(serde_json::Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[])
            {
                if let Some(fixed) = event.get("fixed").and_then(serde_json::Value::as_str) {
                    if !fixed.is_empty() {
                        fixes.push(fixed.to_string());
                    }
                }
            }
        }
    }
    fixes.sort_by(|a, b| compare_versions(a, b));
    fixes.dedup();
    Advisory {
        id: id.to_string(),
        aliases,
        severity,
        fixes,
    }
}

// ------------------------------------------------------------- parsing

/// Parse a `go.mod`: every `require` — top-level and inside a
/// `require ( … )` block, direct or `// indirect` — is a pin.
pub fn parse_go_mod(text: &str) -> Vec<Pin> {
    let mut pins = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        // The `// indirect` marker rides the original line — the
        // comment is stripped below, before the pin is split out.
        let indirect = line.contains("// indirect");
        let trimmed = strip_go_comment(line).trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_block {
            if trimmed.starts_with(')') {
                in_block = false;
            } else if let Some((package, version)) = split_require_pair(trimmed) {
                pins.push(pin(package, version, indirect));
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("require") {
            if rest.trim() == "(" {
                in_block = true;
            } else if let Some((package, version)) = split_require_pair(rest.trim()) {
                pins.push(pin(package, version, indirect));
            }
        }
    }
    pins
}

/// Parse a `go.sum`: every `module version hash` line is a resolved
/// module version — the `vX/go.mod /go.sum` hash spellings and the
/// duplicate lines fold into one pin per resolved pair.
pub fn parse_go_sum(text: &str) -> Vec<Pin> {
    let mut pins: Vec<Pin> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((mut left, _hash)) = line.split_once(" h1:") else {
            continue;
        };
        left = left.trim();
        let Some((package, version)) = split_require_pair(left) else {
            continue;
        };
        let resolved = pin(package, version, true);
        if !pins.contains(&resolved) {
            pins.push(resolved);
        }
    }
    pins
}

/// A `go.sum` pair's two fields: the module path and the bare version
/// (the `…/go.mod` hash line's version suffix is stripped).
fn split_require_pair(text: &str) -> Option<(&str, &str)> {
    let mut fields = text.split_whitespace();
    let package = fields.next()?;
    let version = fields.next()?;
    let version = version.strip_suffix("/go.mod").unwrap_or(version);
    Some((package, version))
}

fn pin(package: &str, version: &str, indirect: bool) -> Pin {
    Pin {
        package: package.to_string(),
        // Go requires spell `v1.6.0`; the advisory database's ranges
        // carry the bare segments. The version is kept bare and the `v`
        // is re-attached on rewrite.
        version: version
            .trim_start_matches('v')
            .trim_end_matches("/go.mod")
            .to_string(),
        ecosystem: Ecosystem::Go,
        indirect,
    }
}

/// Parse a pip-compile / pip-freeze `requirements.txt`: `name==version`
/// exact pins are scanned; range specifiers (`>=`, `~==`), wildcards and
/// bare names are recorded as unpinned; comments, blank lines and the
/// file's own options (`-r`, `--index-url`) are ignored.
pub fn parse_requirements(text: &str) -> (Vec<Pin>, Vec<Unpinned>) {
    let mut pins = Vec::new();
    let mut unpinned = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
            continue;
        }
        // A trailing ` # comment` never belongs to a requirement.
        let line = match line.find(" #") {
            Some(at) => line[..at].trim(),
            None => line,
        };
        let token = line.split_whitespace().next().unwrap_or("");
        let Some((name, version)) = token.split_once("==") else {
            if token.is_empty() {
                continue;
            }
            let reason = if token.contains('*') {
                "wildcard pin"
            } else if token.contains(['>', '<', '~', '!']) {
                "range specifier"
            } else {
                "not pinned"
            };
            unpinned.push(Unpinned {
                requirement: token.to_string(),
                reason: reason.to_string(),
            });
            continue;
        };
        if version.is_empty() {
            unpinned.push(Unpinned {
                requirement: token.to_string(),
                reason: "empty pinned version".to_string(),
            });
            continue;
        }
        // The `--hash=…` continuations pip-compile appends stay where
        // they are; dropping them on a bump is the rewrite's business.
        pins.push(Pin {
            package: name.to_string(),
            version: version.to_string(),
            ecosystem: Ecosystem::PyPI,
            indirect: false,
        });
    }
    (pins, unpinned)
}

// ---------------------------------------------------------- correlation

/// Correlate the resolved pins against the advisory database (issue
/// #287, step 3): every pin is queried at its exact version, and every
/// matching advisory becomes a finding whose fix version is verified
/// against the same database. Each pin rides its lockfile's name, so the
/// findings say where the pin came from.
///
/// A database failure propagates — the scan fails closed, never green.
pub fn correlate(
    scoped: &[(&Pin, &str)],
    db: &impl AdvisorySource,
) -> Result<Vec<Finding>, String> {
    let mut findings = Vec::new();
    for (pin, lockfile) in scoped {
        let query = pin.query();
        for advisory in db.advisories(&query)? {
            let (fix_version, fix_verified) = verify_fix(&query, &advisory, db)?;
            findings.push(Finding {
                package: pin.package.clone(),
                version: pin.version.clone(),
                ecosystem: pin.ecosystem,
                id: advisory.id.clone(),
                aliases: advisory.aliases.clone(),
                severity: advisory.severity.clone(),
                lockfile: (*lockfile).to_string(),
                fix_version,
                fix_verified,
            });
        }
    }
    Ok(findings)
}

/// Verify one advisory's fix candidates (issue #287 pitfall three): the
/// smallest candidate whose exact version re-queries to zero advisories
/// is the verified fix. A candidate that still matches is escalated
/// past; when every candidate (or a record that names none) leaves the
/// package matchable, the last candidate — or nothing — is the proposal,
/// marked unverified.
fn verify_fix(
    query: &Query,
    advisory: &Advisory,
    db: &impl AdvisorySource,
) -> Result<(Option<String>, bool), String> {
    let mut proposal: Option<String> = None;
    for candidate in &advisory.fixes {
        proposal = Some(candidate.clone());
        if compare_versions(candidate, &query.version) != Ordering::Greater {
            continue;
        }
        let recheck = Query {
            name: query.name.clone(),
            version: candidate.clone(),
            ecosystem: query.ecosystem,
        };
        if db.advisories(&recheck)?.is_empty() {
            return Ok((proposal, true));
        }
    }
    Ok((proposal, false))
}

/// Compare two lockfile version spellings the way the ecosystems' ranges
/// mean them: `v` prefixes dropped, dot-separated numeric segments
/// compared numerically, non-numeric segments literally, a missing
/// segment ordered first. This orders candidates; the advisory
/// database's own ranges stay the authority.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    fn strip(text: &str) -> Vec<&str> {
        text.trim_start_matches('v')
            .split(['.', '-', '+'])
            .collect()
    }
    let (left, right) = (strip(a), strip(b));
    for index in 0..left.len().max(right.len()) {
        let (Some(l), Some(r)) = (left.get(index), right.get(index)) else {
            return left.len().cmp(&right.len());
        };
        let order = match (l.parse::<u64>(), r.parse::<u64>()) {
            (Ok(l), Ok(r)) => l.cmp(&r),
            _ => l.cmp(r),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

// ------------------------------------------------------------- escalation

/// The report's bump plan (issue #287, step 4): for each package and
/// lockfile, the highest fix version its findings propose — the bump
/// that removes the worst advisory first. Findings with no fix at all
/// contribute nothing; there is nothing to bump to.
pub fn bump_plan(report: &ScanReport) -> Vec<PinChange> {
    let mut best: BTreeMap<(String, String), PinChange> = BTreeMap::new();
    for finding in &report.findings {
        let Some(fix) = &finding.fix_version else {
            continue;
        };
        let key = (
            canonical_name(&finding.package, finding.ecosystem),
            finding.lockfile.clone(),
        );
        let change = PinChange {
            package: finding.package.clone(),
            from: finding.version.clone(),
            to: fix.clone(),
            lockfile: finding.lockfile.clone(),
        };
        let entry = best.entry(key).or_insert_with(|| change.clone());
        if compare_versions(fix, &entry.to) == Ordering::Greater {
            *entry = change;
        }
    }
    best.into_values().collect()
}

/// The bump plan of one lockfile, highest fix per package.
pub fn bump_plan_for(report: &ScanReport, lockfile: &str) -> Vec<PinChange> {
    bump_plan(report)
        .into_iter()
        .filter(|bump| bump.lockfile == lockfile)
        .collect()
}

/// Rewrite a `requirements.txt` with its lockfile's bumps applied: a
/// bumped pin line becomes `name==<fixed version>` (the stale
/// `--hash=…` continuations of the old version are dropped — they would
/// be wrong), and every other line, comment and blank stays
/// byte-identical.
pub fn rewrite_requirements(text: &str, bumps: &[PinChange]) -> String {
    let map = bump_index(bumps, Ecosystem::PyPI);
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_end_matches('\r').trim();
        let is_requirement =
            !trimmed.is_empty() && !trimmed.starts_with('#') && !trimmed.starts_with('-');
        if is_requirement {
            let token = trimmed.split_whitespace().next().unwrap_or("");
            if let Some((name, _)) = token.split_once("==") {
                let key = canonical_name(name, Ecosystem::PyPI);
                if let Some(bump) = map.get(&key) {
                    out.push(format!("{name}=={}", bump.to));
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    finish(text, out)
}

/// Rewrite a `go.mod` with its lockfile's bumps applied: a bumped
/// module's requirement version becomes `v<fixed>` — inside a block or
/// at top level, direct or `// indirect`, comment included — and every
/// other line (the module's own, the `go` directive, blank) stays
/// byte-identical.
pub fn rewrite_go_mod(text: &str, bumps: &[PinChange]) -> String {
    let map = bump_index(bumps, Ecosystem::Go);
    let mut out = Vec::new();
    let mut in_block = false;
    for line in text.lines() {
        let trimmed = strip_go_comment(line).trim();
        if in_block {
            if trimmed.starts_with(')') {
                in_block = false;
            } else if let Some((package, version)) = split_require_pair(trimmed) {
                if let Some(bump) = map.get(&canonical_name_package(package, Ecosystem::Go)) {
                    out.push(bump_line(line, version, &bump.to));
                    continue;
                }
            }
        } else if let Some(rest) = trimmed.strip_prefix("require") {
            if rest.trim() == "(" {
                in_block = true;
            } else if let Some((package, version)) = split_require_pair(rest.trim()) {
                if let Some(bump) = map.get(&canonical_name_package(package, Ecosystem::Go)) {
                    out.push(bump_line(line, version, &bump.to));
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    finish(text, out)
}

fn bump_line(line: &str, current: &str, to: &str) -> String {
    // The `v` prefix stays: the line's spelling is the lockfile's own.
    let spelled = format!("v{to}");
    let needle = if current.starts_with('v') {
        &spelled
    } else {
        to
    };
    line.replacen(current, needle, 1)
}

fn canonical_name_package(package: &str, ecosystem: Ecosystem) -> String {
    canonical_name(package, ecosystem)
}

fn bump_index(bumps: &[PinChange], ecosystem: Ecosystem) -> BTreeMap<String, &PinChange> {
    let mut map: BTreeMap<String, &PinChange> = BTreeMap::new();
    for bump in bumps {
        let key = canonical_name(&bump.package, ecosystem);
        let better = match map.get(&key) {
            Some(existing) => compare_versions(&bump.to, &existing.to) == Ordering::Greater,
            None => true,
        };
        if better {
            map.insert(key, bump);
        }
    }
    map
}

fn finish(text: &str, lines: Vec<String>) -> String {
    let mut rendered = lines.join("\n");
    if text.ends_with('\n') {
        rendered.push('\n');
    }
    rendered
}

fn strip_go_comment(line: &str) -> &str {
    match line.find("//") {
        Some(at) => &line[..at],
        None => line,
    }
}

// ---------------------------------------------------------------- spans

/// One `security_finding` span (issue #287, step 5): the advisory's
/// identity, the pin it matched and the verified fix version, on the
/// work item's trace. The id derives from the finding itself, so a
/// re-scan of the same tree appends the same span once — the store
/// dedupes — and the finding is never silently ignored.
pub fn security_finding_span(
    item: &ItemRef,
    run: Option<u64>,
    finding: &Finding,
    repo: &str,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("package".to_string(), json!(finding.package));
    attrs.insert("version".to_string(), json!(finding.version));
    attrs.insert("ecosystem".to_string(), json!(finding.ecosystem.as_osv()));
    attrs.insert("registry".to_string(), json!(finding.ecosystem.registry()));
    attrs.insert("advisory_id".to_string(), json!(finding.id));
    attrs.insert("aliases".to_string(), json!(finding.aliases));
    attrs.insert("severity".to_string(), json!(finding.severity));
    attrs.insert(
        "fix_version".to_string(),
        finding
            .fix_version
            .clone()
            .map_or(serde_json::Value::Null, |fix| json!(fix)),
    );
    attrs.insert("fix_verified".to_string(), json!(finding.fix_verified));
    attrs.insert("lockfile".to_string(), json!(finding.lockfile));
    attrs.insert("repo".to_string(), json!(repo));
    let raw = serde_json::to_string(&json!({
        "package": finding.package,
        "version": finding.version,
        "ecosystem": finding.ecosystem.as_osv(),
        "advisory_id": finding.id,
        "fix_version": finding.fix_version,
        "repo": repo,
        "lockfile": finding.lockfile,
    }))
    .unwrap_or_else(|_| finding.id.clone());
    Span::new(
        span_id("spiral", &raw),
        ts.to_string(),
        Some(item.clone()),
        run,
        Stage::Run,
        SECURITY_FINDING_KIND,
        "spiral",
        factory_version,
        attrs,
    )
}

// --------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn osv_advisory(id: &str, fixes: &[&str], severity: &str) -> serde_json::Value {
        let mut events = vec![json!({ "introduced": "0" })];
        for fix in fixes {
            events.push(json!({ "fixed": fix }));
        }
        json!({
            "id": id,
            "summary": "x",
            "aliases": ["CVE-1"],
            "database_specific": { "severity": severity },
            "affected": [{ "ranges": [{ "type": "SEMVER", "events": events }] }]
        })
    }

    fn answer(vulns: Vec<serde_json::Value>) -> String {
        json!({ "vulns": vulns }).to_string()
    }

    /// The requirements parser keeps pins and names the unpinned.
    #[test]
    fn requirements_parsing() {
        let (pins, unpinned) = parse_requirements(
            "# pinned\n\
             pyyaml==5.3.1\n\
             requests>=2.0\n\
             flask\n\
             jinja2==3.1.2 --hash=sha256:abc\n\
             -r other.txt\n\n",
        );
        assert_eq!(pins.len(), 2, "two pins");
        assert_eq!(pins[0].package, "pyyaml");
        assert_eq!(pins[0].version, "5.3.1");
        assert_eq!(pins[0].ecosystem, Ecosystem::PyPI);
        assert!(!pins[0].indirect);
        assert_eq!(pins[1].version, "3.1.2");
        let requirements: Vec<(String, String)> = unpinned
            .iter()
            .map(|u| (u.requirement.clone(), u.reason.clone()))
            .collect();
        assert!(
            requirements.contains(&("requests>=2.0".to_string(), "range specifier".to_string())),
            "unpinned: {requirements:?}"
        );
        assert!(requirements.contains(&("flask".to_string(), "not pinned".to_string())));
    }

    /// The go.mod parser walks top-level and blocked requires, keeps the
    /// indirect ones and strips the `v` prefix.
    #[test]
    fn go_mod_parsing() {
        let pins = parse_go_mod(
            "module example.com/app\n\ngo 1.21\n\nrequire github.com/gin-gonic/gin v1.6.0\n\n\
             require (\n\tgithub.com/x/y v0.1.0 // indirect\n\tgolang.org/x/text v0.3.2\n)\n",
        );
        assert_eq!(pins.len(), 3, "all three requires: {pins:?}");
        assert_eq!(pins[0].package, "github.com/gin-gonic/gin");
        assert_eq!(pins[0].version, "1.6.0");
        assert!(!pins[0].indirect);
        assert_eq!(pins[1].package, "github.com/x/y");
        assert!(pins[1].indirect);
        // A block entry without the marker is a direct require.
        assert!(!pins[2].indirect);
    }

    /// A single `require module vX` line (no block) is a pin.
    #[test]
    fn go_mod_top_level_require() {
        let pins = parse_go_mod("module m\nrequire github.com/gin-gonic/gin v1.6.0\ngo 1.21\n");
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].package, "github.com/gin-gonic/gin");
    }

    /// The go.sum parser folds the `/go.mod` hash spellings and dedups.
    #[test]
    fn go_sum_parsing() {
        let pins = parse_go_sum(
            "github.com/gin-gonic/gin v1.6.0 h1:abc\ngithub.com/gin-gonic/gin v1.6.0/go.mod h1:def\ngolang.org/x/text v0.3.2 h1:ghi\n",
        );
        assert_eq!(pins.len(), 2, "hash spellings fold: {pins:?}");
        assert_eq!(pins[0].version, "1.6.0");
    }

    /// The OSV answer parser: severity from `database_specific`, fix
    /// events collected and sorted, aliases kept, empty and malformed
    /// bodies shaped right.
    #[test]
    fn advisory_parsing() {
        let advisories = parse_advisories(&answer(vec![osv_advisory(
            "GHSA-1",
            &["1.7.2", "1.7.0"],
            "HIGH",
        )]))
        .unwrap_or_else(|error| panic!("parses: {error}"));
        assert_eq!(advisories.len(), 1);
        let advisory = &advisories[0];
        assert_eq!(advisory.id, "GHSA-1");
        assert_eq!(advisory.severity, "HIGH");
        assert_eq!(advisory.aliases, vec!["CVE-1".to_string()]);
        assert_eq!(
            advisory.fixes,
            vec!["1.7.0".to_string(), "1.7.2".to_string()]
        );
        let none = parse_advisories("").unwrap_or_else(|error| panic!("empty body: {error}"));
        assert!(none.is_empty(), "an empty body is no advisories");
        let empty = parse_advisories("{}").unwrap_or_else(|error| panic!("empty object: {error}"));
        assert!(empty.is_empty(), "an empty object is no advisories");
        assert!(parse_advisories("{").is_err(), "malformed body is an error");
        assert!(
            parse_advisories("{\"vulns\": 5}").is_err(),
            "a non-list `vulns` is an error"
        );
    }

    /// Version comparison: numeric segments, `v` prefixes, missing
    /// segments order first.
    #[test]
    fn version_ordering() {
        assert_eq!(compare_versions("1.9.0", "1.10.0"), Ordering::Less);
        assert_eq!(compare_versions("v1.6.0", "1.6.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.6", "1.6.0"), Ordering::Less);
        assert_eq!(compare_versions("5.4", "5.3.1"), Ordering::Greater);
    }

    /// PyPI name canonicalisation for the advisory queries.
    #[test]
    fn pypi_names_canonicalise() {
        assert_eq!(canonical_name("PyYAML", Ecosystem::PyPI), "pyyaml");
        assert_eq!(canonical_name("PyYAML", Ecosystem::Go), "PyYAML");
        assert_eq!(
            canonical_name("Django_GraphQL", Ecosystem::PyPI),
            "django-graphql"
        );
    }

    /// The fix verification: the minimum candidate whose re-query is
    /// zero-advisory wins, even when the record names them unordered.
    #[test]
    fn fix_verification_takes_the_minimum_clean() {
        struct Db;
        impl AdvisorySource for Db {
            fn advisories(&self, query: &Query) -> Result<Vec<Advisory>, String> {
                match query.version.as_str() {
                    "1.6.0" => Ok(parse_advisories(&answer(vec![osv_advisory(
                        "GHSA-1",
                        &["1.8.0", "1.7.0"],
                        "HIGH",
                    )]))?),
                    "1.7.0" => Ok(Vec::new()),
                    "1.8.0" => Ok(Vec::new()),
                    other => Err(format!("unexpected version {other}")),
                }
            }
        }
        let pin = Pin {
            package: "gin".into(),
            version: "1.6.0".into(),
            ecosystem: Ecosystem::Go,
            indirect: false,
        };
        let findings = correlate(&[(&pin, "go.mod")], &Db)
            .unwrap_or_else(|error| panic!("correlates: {error}"));
        assert_eq!(findings.len(), 1);
        assert_eq!(
            findings[0].fix_version.as_deref(),
            Some("1.7.0"),
            "the minimum candidate that re-queries clean"
        );
        assert!(findings[0].fix_verified);
        assert_eq!(findings[0].lockfile, "go.mod");
    }

    /// A candidate that still matches is escalated past, and when every
    /// candidate remains matchable the target stands unverified.
    #[test]
    fn unverified_fix_is_marked_and_escalated_past() {
        struct Everything;
        impl AdvisorySource for Everything {
            fn advisories(&self, _query: &Query) -> Result<Vec<Advisory>, String> {
                parse_advisories(&answer(vec![osv_advisory(
                    "GHSA-2",
                    &["2.0.0", "2.1.0"],
                    "CRITICAL",
                )]))
            }
        }
        let pin = Pin {
            package: "x".into(),
            version: "1.0.0".into(),
            ecosystem: Ecosystem::PyPI,
            indirect: false,
        };
        let findings = correlate(&[(&pin, "requirements.txt")], &Everything)
            .unwrap_or_else(|error| panic!("correlates: {error}"));
        assert_eq!(
            findings[0].fix_version.as_deref(),
            Some("2.1.0"),
            "every candidate still matches: the last candidate stands"
        );
        assert!(!findings[0].fix_verified);
    }

    /// A record with no `fixed` event proposes nothing at all.
    #[test]
    fn no_patch_no_fix_version() {
        struct NoFix;
        impl AdvisorySource for NoFix {
            fn advisories(&self, _query: &Query) -> Result<Vec<Advisory>, String> {
                parse_advisories(&answer(vec![json!({
                    "id": "GHSA-3",
                    "database_specific": { "severity": "MODERATE" },
                    "affected": [{ "ranges": [{ "type": "SEMVER", "events": [{ "introduced": "0" }] }] }],
                })]))
            }
        }
        let pin = Pin {
            package: "y".into(),
            version: "0.1.0".into(),
            ecosystem: Ecosystem::PyPI,
            indirect: false,
        };
        let findings = correlate(&[(&pin, "requirements.txt")], &NoFix)
            .unwrap_or_else(|error| panic!("correlates: {error}"));
        assert_eq!(findings[0].fix_version, None);
        assert!(!findings[0].fix_verified);
        assert_eq!(findings[0].severity, "MODERATE");
    }

    /// The bump plan takes the highest fix per package and lockfile, and
    /// a fix-less finding contributes nothing.
    #[test]
    fn bump_plan_takes_the_height() {
        let report = ScanReport {
            ok: false,
            findings: vec![
                finding("b", "0.3.0", Some("0.9.0"), "go.mod"),
                finding("a", "1.0.0", None, "requirements.txt"),
                finding("a", "1.0.0", Some("1.1.0"), "requirements.txt"),
                finding("a", "1.0.0", Some("1.2.0"), "requirements.txt"),
            ],
            ..Default::default()
        };
        let bumps = bump_plan(&report);
        assert_eq!(bumps.len(), 2, "one per package+lockfile: {bumps:?}");
        assert_eq!(
            bumps[0].to, "1.2.0",
            "the highest fix per package: {bumps:?}"
        );
        assert_eq!(bumps[1].package, "b");
        assert_eq!(bump_plan_for(&report, "go.mod").len(), 1);
        assert_eq!(bump_plan_for(&report, "requirements.txt").len(), 1);
    }

    fn finding(package: &str, version: &str, fix: Option<&str>, lockfile: &str) -> Finding {
        Finding {
            package: package.to_string(),
            version: version.to_string(),
            ecosystem: Ecosystem::PyPI,
            id: format!("GHSA-{package}"),
            aliases: Vec::new(),
            severity: "HIGH".to_string(),
            lockfile: lockfile.to_string(),
            fix_version: fix.map(str::to_string),
            fix_verified: true,
        }
    }

    /// The requirements rewrite: bumped pin lines change, the old
    /// version's hashes drop, everything else stays byte-identical.
    #[test]
    fn requirements_rewrite() {
        let text = "# pinned\npyyaml==5.3.1\njinja2==3.1.2 --hash=sha256:abc\nrequests>=2.0\n";
        let bumps = vec![PinChange {
            package: "pyyaml".into(),
            from: "5.3.1".into(),
            to: "5.4".into(),
            lockfile: "requirements.txt".into(),
        }];
        assert_eq!(
            rewrite_requirements(text, &bumps),
            "# pinned\npyyaml==5.4\njinja2==3.1.2 --hash=sha256:abc\nrequests>=2.0\n"
        );
    }

    /// The go.mod rewrite keeps the `// indirect` comment, the `v`
    /// prefix and every non-bumped line intact.
    #[test]
    fn go_mod_rewrite() {
        let text = "module example.com/app\n\ngo 1.21\n\nrequire (\n\tgithub.com/gin-gonic/gin v1.6.0\n\tgolang.org/x/text v0.3.2 // indirect\n)\n";
        let bumps = vec![PinChange {
            package: "github.com/gin-gonic/gin".into(),
            from: "1.6.0".into(),
            to: "1.7.2".into(),
            lockfile: "go.mod".into(),
        }];
        assert_eq!(
            rewrite_go_mod(text, &bumps),
            "module example.com/app\n\ngo 1.21\n\nrequire (\n\tgithub.com/gin-gonic/gin v1.7.2\n\tgolang.org/x/text v0.3.2 // indirect\n)\n"
        );
        // A top-level require bumps too.
        let single = "module m\nrequire github.com/gin-gonic/gin v1.6.0\ngo 1.21\n";
        let bumps = vec![PinChange {
            package: "github.com/gin-gonic/gin".into(),
            from: "1.6.0".into(),
            to: "1.7.2".into(),
            lockfile: "go.mod".into(),
        }];
        assert!(rewrite_go_mod(single, &bumps).contains("github.com/gin-gonic/gin v1.7.2"));
    }

    /// The finding span carries the advisory's fields and a stable id.
    #[test]
    fn finding_span_shape() {
        let item = ItemRef::parse("owner/repo#7").unwrap_or_else(|error| panic!("item: {error}"));
        let finding = Finding {
            package: "pyyaml".to_string(),
            version: "5.3.1".to_string(),
            ecosystem: Ecosystem::PyPI,
            id: "GHSA-8ccc-j2x4-h3xx".to_string(),
            aliases: vec!["CVE-2020-14343".to_string()],
            severity: "HIGH".to_string(),
            lockfile: "requirements.txt".to_string(),
            fix_version: Some("5.4".to_string()),
            fix_verified: true,
        };
        let span = security_finding_span(
            &item,
            Some(3),
            &finding,
            "owner/repo",
            "2026-12-17T00:00:00Z",
            "fac1",
        );
        assert_eq!(span.kind, SECURITY_FINDING_KIND);
        assert_eq!(span.stage, Stage::Run);
        assert_eq!(span.source, "spiral");
        assert_eq!(span.item.as_ref().map(|i| i.issue), Some(7));
        assert_eq!(span.run, Some(3));
        assert_eq!(
            span.attrs
                .get("advisory_id")
                .and_then(serde_json::Value::as_str),
            Some("GHSA-8ccc-j2x4-h3xx")
        );
        assert_eq!(
            span.attrs
                .get("fix_version")
                .and_then(serde_json::Value::as_str),
            Some("5.4")
        );
        assert_eq!(
            span.attrs
                .get("severity")
                .and_then(serde_json::Value::as_str),
            Some("HIGH")
        );
        assert_eq!(
            span.attrs.get("repo").and_then(serde_json::Value::as_str),
            Some("owner/repo")
        );
        assert_eq!(
            span.attrs
                .get("registry")
                .and_then(serde_json::Value::as_str),
            Some("pypi.org")
        );
        let again = security_finding_span(
            &item,
            Some(9),
            &finding,
            "owner/repo",
            "2026-12-17T01:00:00Z",
            "fac1",
        );
        assert_eq!(span.id, again.id, "same finding, same id — re-scan dedupes");
    }

    /// The query body the OSV API expects, with the canonical PyPI name
    /// and the verbatim Go path.
    #[test]
    fn query_body_shape() {
        let pypi = Pin {
            package: "PyYAML".into(),
            version: "5.3.1".into(),
            ecosystem: Ecosystem::PyPI,
            indirect: false,
        };
        let body: serde_json::Value = serde_json::from_str(&pypi.query().to_body())
            .unwrap_or_else(|error| panic!("json: {error}"));
        assert_eq!(body["package"]["ecosystem"], "PyPI");
        assert_eq!(body["package"]["name"], "pyyaml");
        assert_eq!(body["version"], "5.3.1");
        let go = Pin {
            package: "github.com/gin-gonic/gin".into(),
            version: "1.6.0".into(),
            ecosystem: Ecosystem::Go,
            indirect: false,
        };
        let body: serde_json::Value = serde_json::from_str(&go.query().to_body())
            .unwrap_or_else(|error| panic!("json: {error}"));
        assert_eq!(body["package"]["ecosystem"], "Go");
        assert_eq!(body["package"]["name"], "github.com/gin-gonic/gin");
    }
}
