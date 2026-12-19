use std::collections::BTreeMap;

/// The schema version of the map file. A map that declares another
/// version is refused rather than half-read: a partial read of a
/// registry is worse than no read, because the missing rows look like
/// passing ones.
pub const MAP_VERSION: u32 = 1;

/// The four states a verification run may record (issue #343).
///
/// The four are deliberately distinct. A run that could not execute is
/// *blocked*, not *skipped*: silence is how a coverage hole stays a
/// coverage hole. A deviation that is by design is *not-defect*, not a
/// *fail*: without the distinction, known-by-design behavior wastes
/// triage time on every run forever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every assertion was met.
    Pass,
    /// An assertion was not met; the behavior is a candidate regression.
    Fail,
    /// The assertions could not execute (missing binary, missing
    /// environment). Coverage is incomplete and the row must be
    /// surfaced, not quietly dropped.
    Blocked,
    /// The behavior differs from the expectation on purpose. The
    /// rationale is linked, and later runs treat it as expected.
    NotDefect {
        /// Why the deviation is by design (a link, an issue, a reason).
        rationale: String,
    },
}

impl Outcome {
    /// The stable wire name, used in trace events and reports.
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::Fail => "fail",
            Outcome::Blocked => "blocked",
            Outcome::NotDefect { .. } => "not-defect",
        }
    }

    /// The rationale of a [`Outcome::NotDefect`], if any.
    pub fn rationale(&self) -> Option<&str> {
        match self {
            Outcome::NotDefect { rationale } => Some(rationale),
            _ => None,
        }
    }

    /// Whether this outcome is a known-by-design deviation, so later
    /// runs treat it as expected and never re-file it.
    pub fn is_not_defect(&self) -> bool {
        matches!(self, Outcome::NotDefect { .. })
    }
}

/// One assertion a feature is expected to satisfy. A feature is more
/// than a name: the row carries the claims that make it checkable, and
/// a row with no assertion can never be verified, only guessed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assertion {
    /// What is claimed, in the words an operator reads.
    pub claim: String,
    /// The command that exercises the claim on a fresh stack. Its
    /// exit status is the verdict.
    pub check: String,
}

/// The expected-behavior assertions of a row, before the outcome is
/// known. Kept separate from [`FeatureRow`] so the map file stays
/// readable and the measured state is appended by the runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureRow {
    /// Stable identifier of the feature (`ui.chips.link-host`).
    pub id: String,
    /// What the feature is, in one line.
    pub description: String,
    /// The code paths the feature covers; a change under any of them
    /// makes the row changed (see [`changed_rows`]).
    pub paths: Vec<String>,
    /// The assertions that make the description checkable.
    pub assertions: Vec<Assertion>,
    /// The command that runs the assertions on a fresh stack, when the
    /// row needs more than its assertions. `None` means the runner
    /// executes the assertions directly.
    pub stack: Option<String>,
    /// The last recorded outcome, when the row has been verified.
    pub outcome: Option<Outcome>,
    /// The code hash the recorded outcome was measured against: the
    /// baseline pin (pitfall 4). `None` when the row was never verified.
    pub pinned: Option<String>,
    /// When the row was last verified, RFC 3339.
    pub verified_at: Option<String>,
    /// Whether the row is still expected to hold. A retired row is kept
    /// (the map is history) but never re-verified.
    pub active: bool,
}

impl FeatureRow {
    /// A row that has never been verified: no outcome, no pin, active.
    pub fn new(id: impl Into<String>, description: impl Into<String>, paths: Vec<String>) -> Self {
        Self {
            id: id.into(),
            description: description.into(),
            paths,
            assertions: Vec::new(),
            stack: None,
            outcome: None,
            pinned: None,
            verified_at: None,
            active: true,
        }
    }

    /// Whether the recorded evidence is stale: verified against a
    /// different code state than `current_hash` (pitfall 4). A row that
    /// was never verified is not stale, it is unverified — the runner
    /// treats both as needing work, but only a mismatch is *evidence
    /// drift*.
    pub fn is_stale(&self, current_hash: &str) -> bool {
        is_stale(self, current_hash)
    }
}

/// The baseline pin (issue #343, pitfall 4). Evidence belongs to the
/// code it was measured against: an outcome recorded against an older
/// hash says nothing about the current tree, so it is rejected rather
/// than trusted.
pub fn is_stale(row: &FeatureRow, current_hash: &str) -> bool {
    match &row.pinned {
        Some(pinned) => pinned != current_hash,
        None => false,
    }
}

/// The code hash a row's evidence is pinned to, when it has one.
pub fn pinned_to(row: &FeatureRow) -> Option<&str> {
    row.pinned.as_deref()
}

/// The feature map: the registry of every known feature, its expected
/// behavior and the state its evidence is pinned to. Stored as a
/// versioned file in the repository, so the map is reviewed like any
/// other change and a diff of it is a diff of what the factory believes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureMap {
    /// Schema version; see [`MAP_VERSION`].
    pub version: u32,
    /// The rows, keyed by feature id so the map is addressable and a
    /// duplicate id is a parse error rather than a silent overwrite.
    pub rows: BTreeMap<String, FeatureRow>,
}

impl FeatureMap {
    /// An empty map at the current schema version.
    pub fn new() -> Self {
        Self {
            version: MAP_VERSION,
            rows: BTreeMap::new(),
        }
    }

    /// The row with this id, when present.
    pub fn row(&self, id: &str) -> Option<&FeatureRow> {
        self.rows.get(id)
    }

    /// The ids of the active rows whose underlying code moved: any
    /// path of the row is a prefix of a changed path. This is the
    /// daily runner's work list — a row is re-verified when the code it
    /// covers changed, and only then, so the pass stays bounded.
    pub fn changed_rows(&self, changed_paths: &[String]) -> Vec<&FeatureRow> {
        self.rows
            .values()
            .filter(|row| row.active)
            .filter(|row| row_touches(row, changed_paths))
            .collect()
    }

    /// The active rows whose recorded evidence is stale against
    /// `current_hash`: never verified, or verified against a different
    /// code state. These are the rows whose evidence cannot be trusted.
    pub fn stale_rows(&self, current_hash: &str) -> Vec<&FeatureRow> {
        self.rows
            .values()
            .filter(|row| row.active)
            .filter(|row| row.pinned.is_none() || row.is_stale(current_hash))
            .collect()
    }

    /// The active rows whose last recorded outcome is [`Outcome::Blocked`]:
    /// verification coverage that is incomplete here. Surfaced, never
    /// skipped (issue #343, pitfall 2).
    pub fn blocked_rows(&self) -> Vec<&FeatureRow> {
        self.rows
            .values()
            .filter(|row| row.active)
            .filter(|row| matches!(row.outcome, Some(Outcome::Blocked)))
            .collect()
    }

    /// The active rows whose last recorded outcome is a [`Outcome::Fail`]
    /// that is *not* annotated as by design. These are the open
    /// regressions.
    pub fn failing_rows(&self) -> Vec<&FeatureRow> {
        self.rows
            .values()
            .filter(|row| row.active)
            .filter(|row| matches!(row.outcome, Some(Outcome::Fail)))
            .collect()
    }
}

impl Default for FeatureMap {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a row covers any of the changed paths: a row's path is a
/// prefix of the changed path, or the two are equal. Prefix matching is
/// what lets one row cover a directory (`ui/`) without listing every
/// file in it.
fn row_touches(row: &FeatureRow, changed_paths: &[String]) -> bool {
    changed_paths.iter().any(|changed| {
        row.paths
            .iter()
            .any(|covered| path_covers(covered, changed) || path_covers(changed, covered))
    })
}

/// Whether `covered` covers `changed`: either is a path prefix of the
/// other, compared on directory boundaries so `ui` covers `ui/chips.rs`
/// and `ui/chips.rs` covers nothing outside itself.
fn path_covers(covered: &str, changed: &str) -> bool {
    let covered = covered.trim_end_matches('/');
    let changed = changed.trim_end_matches('/');
    if covered.is_empty() || changed.is_empty() {
        return false;
    }
    changed == covered
        || changed
            .strip_prefix(covered)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// A regression filing: what a pass-to-fail transition produces
/// (issue #343). The filing carries the feature, the expected behavior
/// and the baseline it broke against, so the reader does not have to
/// reconstruct any of it from the run that found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Regression {
    /// The feature identifier that regressed.
    pub feature: String,
    /// The expected behavior, from the row's description and
    /// assertions.
    pub expected: String,
    /// The observed behavior, from the failing check's output.
    pub observed: String,
    /// The commit SHA / content hash the last passing evidence was
    /// pinned to: the baseline the regression broke.
    pub baseline: String,
    /// The code hash the failure was measured against.
    pub current: String,
}

/// The result of applying one outcome to one row: whether the row's
/// state changed and, when it went from passing to failing, the
/// regression that must be filed.
///
/// The rules encoded here are the ones the pitfalls are about:
///
///   - a pass-to-fail transition is a regression and is filed
///     (pitfall 1);
///   - a fail that is already on the books, or one annotated
///     not-defect, is *not* re-filed (pitfall 3);
///   - a blocked row is reported, never dropped (pitfall 2);
///   - evidence whose pin does not match the current code is rejected
///     and the row re-verified (pitfall 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The row the outcome was applied to.
    pub id: String,
    /// The outcome recorded.
    pub outcome: Outcome,
    /// Whether the row's state changed as a result.
    pub changed: bool,
    /// The regression to file, when this transition is one.
    pub regression: Option<Regression>,
    /// Why no regression was filed, when one could have been.
    pub suppressed: Option<String>,
}

/// Apply one outcome to one row, returning the state change and the
/// regression to file (issue #343).
///
/// `previous` is the outcome the row held before this run, `expected`
/// and `observed` describe the failure, `baseline` and `current` are the
/// pinned and measured code hashes. A [`Outcome::Fail`] is filed only
/// when the row was previously passing *or* never verified and is not
/// annotated as a known deviation; a fail already recorded, or one
/// marked [`Outcome::NotDefect`], is suppressed with the reason.
pub fn apply_outcome(
    row: &FeatureRow,
    previous: Option<&Outcome>,
    outcome: Outcome,
    expected: String,
    observed: String,
    baseline: String,
    current: String,
) -> Applied {
    let changed = previous != Some(&outcome);
    let regression = match &outcome {
        Outcome::Fail => {
            // Pitfall 3: a known-by-design deviation is expected. An
            // annotation on the *new* outcome suppresses it; the runner
            // also honours a previous not-defect, so an operator who
            // classified a row once does not classify it again.
            let annotated = outcome.is_not_defect() || previous.is_some_and(|p| p.is_not_defect());
            if annotated {
                None
            } else {
                // Pitfall 1: a pass that now fails is a regression. A
                // fail that was already a fail is not *newly* broken, so
                // it is not filed again (the row is already on the
                // books); the suppression says why.
                match previous {
                    Some(Outcome::Pass) | None => Some(Regression {
                        feature: row.id.clone(),
                        expected,
                        observed,
                        baseline,
                        current,
                    }),
                    Some(_) => None,
                }
            }
        }
        _ => None,
    };
    let suppressed = match (&outcome, &regression) {
        (Outcome::Fail, None) => Some(suppression_reason(previous, outcome.is_not_defect())),
        _ => None,
    };
    Applied {
        id: row.id.clone(),
        outcome,
        changed,
        regression,
        suppressed,
    }
}

/// Why a fail was not filed, for the report.
fn suppression_reason(previous: Option<&Outcome>, annotated: bool) -> String {
    if annotated {
        "known by design (not-defect)".to_string()
    } else {
        match previous {
            Some(Outcome::Fail) => "already recorded as a failure".to_string(),
            Some(Outcome::Blocked) => "row was blocked, not passing".to_string(),
            _ => "no prior passing evidence".to_string(),
        }
    }
}

/// One row's result in a daily pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowResult {
    /// The feature identifier.
    pub id: String,
    /// The outcome recorded.
    pub outcome: Outcome,
    /// Whether the row's underlying code changed since the last run.
    pub changed: bool,
    /// Whether the row's evidence was stale (pitfall 4) and had to be
    /// re-verified.
    pub was_stale: bool,
    /// The regression filed, when this row regressed.
    pub regression: Option<Regression>,
    /// Why no regression was filed.
    pub suppressed: Option<String>,
}

/// The report of one daily maintenance pass (issue #343): what ran,
/// what passed, what regressed, and — the part that is easy to lose —
/// what could *not* run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunReport {
    /// One entry per row that ran, in map order.
    pub results: Vec<RowResult>,
    /// The rows that were blocked: coverage is incomplete here and the
    /// operator must see it (pitfall 2).
    pub blocked: Vec<String>,
    /// The regressions filed this pass (pitfall 1).
    pub regressions: Vec<Regression>,
    /// The rows whose stale evidence was rejected and re-verified
    /// (pitfall 4).
    pub reverified: Vec<String>,
}

impl RunReport {
    /// Whether the pass found any regression that is not a known
    /// deviation.
    pub fn has_regressions(&self) -> bool {
        !self.regressions.is_empty()
    }

    /// Whether the pass has coverage holes: rows that could not run.
    pub fn has_blocked(&self) -> bool {
        !self.blocked.is_empty()
    }

    /// The ids of the rows that passed, for the summary line.
    pub fn passed(&self) -> Vec<&str> {
        self.results
            .iter()
            .filter(|r| r.outcome == Outcome::Pass)
            .map(|r| r.id.as_str())
            .collect()
    }
}

/// The probe a runner uses to decide whether a row's assertions hold.
///
/// A probe is a closure rather than a command string so the runner is
/// testable without a stack: the daily pass supplies one that brings up
/// a fresh environment and runs the row's `stack`, a test supplies one
/// that returns a canned result. The runner itself holds no I/O.
pub type Probe<'a> = &'a dyn Fn(&FeatureRow) -> Outcome;

/// The daily maintenance pass (issue #343): find the rows whose code
/// changed since the last run, re-verify each on a fresh stack, record
/// the outcome, file the regressions, and refuse stale evidence.
///
/// `map` is the registry, `changed_paths` the paths that moved since the
/// last run, `current_hash` the code state under test, `stamp` the
/// timestamp recorded on each row, and `probe` the function that
/// exercises a row's assertions.
///
/// A row is re-verified when its code changed *or* its evidence is
/// stale — a stale pin means the recorded outcome describes a different
/// tree, so trusting it would be the pitfall-4 failure (evidence
/// drifting from the code under test). Rows that are neither changed nor
/// stale are left alone: the pass stays bounded to what could have
/// moved.
pub fn verify_map(
    map: &FeatureMap,
    changed_paths: &[String],
    current_hash: &str,
    stamp: &str,
    probe: Probe,
) -> (FeatureMap, RunReport) {
    let mut next = map.clone();
    let mut report = RunReport::default();

    let ids: Vec<String> = next.rows.keys().cloned().collect();
    for id in ids {
        let Some(row) = next.rows.get(&id).cloned() else {
            continue;
        };
        if !row.active {
            continue;
        }
        let changed = row_touches(&row, changed_paths);
        // Pitfall 4: evidence drifts when a pin exists and does not match
        // the tree. A row with no pin was never verified — it runs, but
        // it is not a drift case, and the report says so honestly.
        let drifted = row.pinned.is_some() && row.is_stale(current_hash);
        let needs_run = changed || drifted || row.pinned.is_none();
        if !needs_run {
            continue;
        }
        if drifted {
            report.reverified.push(id.clone());
        }

        let outcome = probe(&row);
        let previous = row.outcome.clone();
        let expected = expected_text(&row);
        let observed = observed_text(&outcome, &row);
        let baseline = row
            .pinned
            .clone()
            .unwrap_or_else(|| current_hash.to_string());

        let applied = apply_outcome(
            &row,
            previous.as_ref(),
            outcome,
            expected,
            observed,
            baseline,
            current_hash.to_string(),
        );

        if let Some(row) = next.rows.get_mut(&id) {
            row.outcome = Some(applied.outcome.clone());
            // The pin only moves when the evidence is real: an outcome
            // recorded against `current_hash` is pinned to it. A blocked
            // row is *not* pinned — nothing was measured, so the old pin
            // (and the staleness it declares) stays, and the next run
            // still has to deal with the row.
            if !matches!(applied.outcome, Outcome::Blocked) {
                row.pinned = Some(current_hash.to_string());
                row.verified_at = Some(stamp.to_string());
            }
        }

        if matches!(applied.outcome, Outcome::Blocked) {
            report.blocked.push(id.clone());
        }
        if let Some(regression) = applied.regression.clone() {
            report.regressions.push(regression);
        }
        report.results.push(RowResult {
            id,
            outcome: applied.outcome,
            changed,
            was_stale: drifted,
            regression: applied.regression,
            suppressed: applied.suppressed,
        });
    }

    (next, report)
}

/// The expected-behavior text of a row: its description plus its
/// assertions, which is what a regression filing quotes.
pub fn expected_text(row: &FeatureRow) -> String {
    let mut text = row.description.clone();
    for assertion in &row.assertions {
        text.push_str(&format!("\n- {}: {}", assertion.claim, assertion.check));
    }
    text
}

/// The observed-behavior text of a row's outcome.
fn observed_text(outcome: &Outcome, row: &FeatureRow) -> String {
    match outcome {
        Outcome::Pass => "all assertions met".to_string(),
        Outcome::Fail => format!(
            "assertions not met for {} ({} assertion(s))",
            row.id,
            row.assertions.len()
        ),
        Outcome::Blocked => "assertions could not execute".to_string(),
        Outcome::NotDefect { rationale } => format!("by design: {rationale}"),
    }
}

/// The map file's parse error. A map that cannot be read is refused
/// outright: a registry read half-way is worse than no registry, because
/// the rows that did not parse look like rows that passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapError {
    /// The file could not be read.
    Io(String),
    /// The file is not a feature map.
    Parse(String),
    /// The file declares a schema version this build does not read.
    UnsupportedVersion(u32),
    /// Two rows declare the same identifier.
    DuplicateId(String),
}

impl std::fmt::Display for MapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MapError::Io(e) => write!(f, "feature map unreadable: {e}"),
            MapError::Parse(e) => write!(f, "feature map malformed: {e}"),
            MapError::UnsupportedVersion(v) => {
                write!(
                    f,
                    "feature map version {v} is not supported (expected {MAP_VERSION})"
                )
            }
            MapError::DuplicateId(id) => write!(f, "feature map declares {id} twice"),
        }
    }
}

impl std::error::Error for MapError {}

/// Parse a feature map from its versioned file's text.
///
/// The map is read with the repository's own YAML reader
/// (`crate::automation_yaml`), so the file is parsed exactly the way the
/// rest of Spiral parses its configuration — no second YAML dialect to
/// keep in step.
pub fn parse_map(text: &str) -> Result<FeatureMap, MapError> {
    let doc = crate::automation_yaml::parse(text)
        .map_err(|e| MapError::Parse(format!("line {}: {}", e.line.unwrap_or(0), e.message)))?;
    let version = doc
        .get("version")
        .and_then(|v| match v {
            crate::automation_yaml::Yaml::Int(i) => Some(*i as u32),
            _ => None,
        })
        .unwrap_or(0);
    if version != MAP_VERSION {
        return Err(MapError::UnsupportedVersion(version));
    }
    let rows_node = doc
        .get("rows")
        .ok_or_else(|| MapError::Parse("missing `rows` mapping".to_string()))?;
    let entries = rows_node
        .as_map()
        .ok_or_else(|| MapError::Parse("`rows` is not a mapping".to_string()))?;
    let mut rows = BTreeMap::new();
    for (id, node) in entries {
        if rows.contains_key(id) {
            return Err(MapError::DuplicateId(id.clone()));
        }
        rows.insert(id.clone(), row_from_yaml(id, node)?);
    }
    Ok(FeatureMap { version, rows })
}

/// One row as the map file spells it.
fn row_from_yaml(id: &str, node: &crate::automation_yaml::Yaml) -> Result<FeatureRow, MapError> {
    let mut row = FeatureRow::new(
        id.to_string(),
        node.scalar_text("description"),
        node.get("paths")
            .and_then(|p| p.as_seq())
            .map(|seq| {
                seq.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    );
    if let Some(seq) = node.get("assertions").and_then(|a| a.as_seq()) {
        for assertion in seq {
            row.assertions.push(Assertion {
                claim: assertion.scalar_text("claim"),
                check: assertion.scalar_text("check"),
            });
        }
    }
    match node.get("stack") {
        Some(crate::automation_yaml::Yaml::Str(s)) if !s.is_empty() => row.stack = Some(s.clone()),
        _ => row.stack = None,
    }
    row.active = node.scalar_bool("active", true);
    row.outcome = match node.get("outcome").and_then(|o| o.as_str()) {
        Some("pass") => Some(Outcome::Pass),
        Some("fail") => Some(Outcome::Fail),
        Some("blocked") => Some(Outcome::Blocked),
        Some("not-defect") => Some(Outcome::NotDefect {
            rationale: node.scalar_text("rationale"),
        }),
        _ => None,
    };
    match node.get("pinned") {
        Some(crate::automation_yaml::Yaml::Str(s)) if !s.is_empty() => row.pinned = Some(s.clone()),
        _ => row.pinned = None,
    }
    match node.get("verified_at") {
        Some(crate::automation_yaml::Yaml::Str(s)) if !s.is_empty() => {
            row.verified_at = Some(s.clone())
        }
        _ => row.verified_at = None,
    }
    Ok(row)
}

/// Render a map back to its versioned file's text, rows in id order so
/// the file diffs cleanly and a review of the map is a review of a diff.
pub fn render_map(map: &FeatureMap) -> String {
    let mut out = String::new();
    out.push_str("# Feature map — the registry of known features (spiral #343).\n");
    out.push_str("# One row per feature: what it is, what it must do, the code\n");
    out.push_str("# it covers, and the state its evidence is pinned to. The daily\n");
    out.push_str("# QA run re-verifies a row when its code changes.\n");
    out.push_str(&format!("version: {}\n", map.version));
    if map.rows.is_empty() {
        out.push_str("rows: {}\n");
        return out;
    }
    out.push_str("rows:\n");
    for (id, row) in &map.rows {
        out.push_str(&format!("  {id}:\n"));
        out.push_str(&format!(
            "    description: {}\n",
            yaml_scalar(&row.description)
        ));
        out.push_str("    paths:\n");
        if row.paths.is_empty() {
            out.push_str("      []\n");
        } else {
            for path in &row.paths {
                out.push_str(&format!("      - {}\n", yaml_scalar(path)));
            }
        }
        out.push_str("    assertions:\n");
        if row.assertions.is_empty() {
            out.push_str("      []\n");
        } else {
            for assertion in &row.assertions {
                out.push_str(&format!(
                    "      - claim: {}\n",
                    yaml_scalar(&assertion.claim)
                ));
                out.push_str(&format!(
                    "        check: {}\n",
                    yaml_scalar(&assertion.check)
                ));
            }
        }
        if let Some(stack) = &row.stack {
            out.push_str(&format!("    stack: {}\n", yaml_scalar(stack)));
        }
        out.push_str(&format!("    active: {}\n", row.active));
        if let Some(outcome) = &row.outcome {
            out.push_str(&format!("    outcome: {}\n", outcome.as_str()));
            if let Some(rationale) = outcome.rationale() {
                out.push_str(&format!("    rationale: {}\n", yaml_scalar(rationale)));
            }
        }
        if let Some(pinned) = &row.pinned {
            out.push_str(&format!("    pinned: {}\n", yaml_scalar(pinned)));
        }
        if let Some(at) = &row.verified_at {
            out.push_str(&format!("    verified_at: {}\n", yaml_scalar(at)));
        }
    }
    out
}

/// A YAML scalar, quoted when it would otherwise be read as something
/// other than a string.
fn yaml_scalar(value: &str) -> String {
    if value.is_empty() {
        return "\"\"".to_string();
    }
    let needs_quote = value.contains(':')
        || value.contains('#')
        || value.starts_with(' ')
        || value.ends_with(' ')
        || value.starts_with('-')
        || value.starts_with('\'')
        || value.starts_with('"')
        || value.starts_with('[')
        || value.starts_with('{');
    if needs_quote {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        value.to_string()
    }
}

/// The trace event name a blocked row is surfaced under (issue #343,
/// pitfall 2). The event is emitted so the dashboard can show that
/// verification coverage is incomplete; a blocked row that is not
/// surfaced is a skipped test wearing a green light.
pub const BLOCKED_EVENT: &str = "feature_map_blocked";

/// The trace event name a filed regression is surfaced under.
pub const REGRESSION_EVENT: &str = "feature_map_regression";

/// The blocked rows of a report, as structured trace payloads: one event
/// per blocked row, carrying the feature, what it could not do and the
/// state its evidence is pinned to. This is what the dashboard reads to
/// show that coverage is incomplete.
pub fn blocked_events(report: &RunReport, map: &FeatureMap) -> Vec<serde_json::Value> {
    report
        .blocked
        .iter()
        .filter_map(|id| map.row(id))
        .map(|row| {
            let mut payload = serde_json::Map::new();
            payload.insert("feature".into(), serde_json::Value::String(row.id.clone()));
            payload.insert(
                "description".into(),
                serde_json::Value::String(row.description.clone()),
            );
            payload.insert(
                "assertions".into(),
                serde_json::Value::Number(row.assertions.len().into()),
            );
            payload.insert(
                "outcome".into(),
                serde_json::Value::String(Outcome::Blocked.as_str().to_string()),
            );
            payload.insert(
                "pinned".into(),
                row.pinned
                    .clone()
                    .map_or(serde_json::Value::Null, serde_json::Value::String),
            );
            serde_json::Value::Object(payload)
        })
        .collect()
}

/// Render a pass report for an operator: what ran, what regressed, what
/// could not run. The blocked section is never omitted — a report that
/// hides its coverage holes is the pitfall-2 failure in document form.
pub fn render_report(report: &RunReport) -> String {
    let mut out = String::new();
    out.push_str("# Daily QA verification report\n\n");
    out.push_str(&format!(
        "- rows run: {}\n- passed: {}\n- regressed: {}\n- blocked: {}\n\
         - re-verified (stale evidence): {}\n",
        report.results.len(),
        report.passed().len(),
        report.regressions.len(),
        report.blocked.len(),
        report.reverified.len()
    ));

    if !report.regressions.is_empty() {
        out.push_str("\n## Regressions filed\n");
        for regression in &report.regressions {
            out.push_str(&format!(
                "\n### {}\n- expected: {}\n- observed: {}\n- baseline: {}\n\
                 - current: {}\n",
                regression.feature,
                regression.expected,
                regression.observed,
                regression.baseline,
                regression.current
            ));
        }
    }

    if !report.blocked.is_empty() {
        out.push_str("\n## Blocked (coverage incomplete)\n");
        for id in &report.blocked {
            out.push_str(&format!("- {id}\n"));
        }
    }

    if !report.reverified.is_empty() {
        out.push_str("\n## Re-verified against stale evidence\n");
        for id in &report.reverified {
            out.push_str(&format!("- {id}\n"));
        }
    }

    out
}

/// Render one regression as the body of the issue it is filed under, so
/// the filing carries the feature, the expected behavior, the observed
/// behavior and the baseline it broke against without the reader having
/// to open the map.
pub fn render_regression(regression: &Regression) -> String {
    format!(
        "## Regression in `{}`\n\n\
         Detected by the daily QA verification run.\n\n\
         ### Expected\n\n{}\n\n\
         ### Observed\n\n{}\n\n\
         ### Baseline\n\n\
         - last passing evidence pinned to: `{}`\n\
         - failure measured against: `{}`\n",
        regression.feature,
        regression.expected,
        regression.observed,
        regression.baseline,
        regression.current
    )
}
