//! Workflow time-travel validation and guarded run-snapshot rewrites
//! (issue #4936).
//!
//! A run snapshot records the nested step tree a workflow run produced.
//! Rewriting a step after the fact is only safe when:
//!
//! - the path is non-empty and well formed ([`StepPath`]); it never
//!   resolves to the run root by accident;
//! - every segment of the path resolves against the recorded step tree
//!   ([`resolve_path`]), not just the first segment;
//! - terminal runs (`completed`, `failed`, `cancelled`) are rejected
//!   unless an explicit [`TerminalOverride`] is supplied, and that
//!   override is recorded inside the snapshot;
//! - the change is applied as a copy-on-write replacement of the resolved
//!   node's own fields, keeping its children and every sibling (later
//!   step records included) untouched;
//! - rejection happens before any storage write, so a rejected request
//!   leaves the stored snapshot byte-identical and says so truthfully.
//!
//! This module is pure (ADR-0001 D2): it computes a new snapshot value
//! and a structured report, never touching disk itself. Persistence
//! lives in `spiral_store::snapshot_rewrite`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Separator between segments of a serialized [`StepPath`].
const SEPARATOR: char = '/';

/// Why a step path could not be constructed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    /// No segments at all, or an empty string. Never treated as root.
    Empty,
    /// A segment between separators was empty (`a//b`, `/a`, `a/`).
    EmptySegment { index: usize },
    /// A segment is malformed (whitespace padding, `.` or `..`, control
    /// characters, or an embedded separator).
    MalformedSegment {
        index: usize,
        segment: String,
        reason: String,
    },
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(
                f,
                "step path is empty; an empty path never resolves to the run root"
            ),
            Self::EmptySegment { index } => write!(
                f,
                "step path segment {index} is empty (consecutive, leading or trailing '{SEPARATOR}')"
            ),
            Self::MalformedSegment {
                index,
                segment,
                reason,
            } => write!(
                f,
                "step path segment {index} ({segment:?}) is malformed: {reason}"
            ),
        }
    }
}

impl std::error::Error for PathError {}

/// A validated, non-empty nested step path such as `build/test/unit`.
///
/// Construction always goes through [`StepPath::new`] or
/// [`StepPath::parse`] (including serde deserialization), so a
/// `StepPath` value can never be empty or malformed.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StepPath {
    segments: Vec<String>,
}

impl StepPath {
    /// Build a path from its segments, rejecting empty and malformed ones.
    pub fn new<I, S>(segments: I) -> Result<Self, PathError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let segments: Vec<String> = segments.into_iter().map(Into::into).collect();
        if segments.is_empty() {
            return Err(PathError::Empty);
        }
        for (index, segment) in segments.iter().enumerate() {
            validate_segment(index, segment)?;
        }
        Ok(Self { segments })
    }

    /// Parse a slash-separated path (`"build/test/unit"`). Leading or
    /// trailing whitespace on the whole path is malformed, as are empty
    /// segments from leading, trailing or doubled slashes.
    pub fn parse(raw: &str) -> Result<Self, PathError> {
        if raw.is_empty() {
            return Err(PathError::Empty);
        }
        if raw.trim() != raw {
            return Err(PathError::MalformedSegment {
                index: 0,
                segment: raw.to_string(),
                reason: "path has leading or trailing whitespace".to_string(),
            });
        }
        Self::new(raw.split(SEPARATOR).map(str::to_string).collect::<Vec<_>>())
    }

    /// The full ordered list of segments; guaranteed non-empty.
    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    /// Number of segments in the path.
    pub fn len(&self) -> usize {
        self.segments.len()
    }

    /// Always false for a constructed `StepPath`; kept for API clarity.
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }
}

fn validate_segment(index: usize, segment: &str) -> Result<(), PathError> {
    if segment.is_empty() {
        return Err(PathError::EmptySegment { index });
    }
    let malformed = |reason: &str| PathError::MalformedSegment {
        index,
        segment: segment.to_string(),
        reason: reason.to_string(),
    };
    if segment.trim() != segment || segment.chars().any(char::is_whitespace) {
        return Err(malformed("segment contains whitespace"));
    }
    if segment == "." || segment == ".." {
        return Err(malformed("'.' and '..' are not step ids"));
    }
    if segment.contains(SEPARATOR) || segment.contains('\\') {
        return Err(malformed("segment contains a path separator"));
    }
    if segment.chars().any(char::is_control) {
        return Err(malformed("segment contains a control character"));
    }
    Ok(())
}

impl fmt::Display for StepPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.segments.join(&SEPARATOR.to_string()))
    }
}

impl std::str::FromStr for StepPath {
    type Err = PathError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<&str> for StepPath {
    type Error = PathError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl Serialize for StepPath {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for StepPath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Lifecycle status of a run snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl RunStatus {
    /// Terminal statuses forbid snapshot rewrites without an explicit,
    /// recorded override.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One step in a run's recorded nested step tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepNode {
    /// Step identifier, unique among its siblings.
    pub id: String,
    /// Step status label (for example `completed`, `failed`, `running`).
    pub status: String,
    /// Step payload / outcome details.
    #[serde(default)]
    pub detail: Value,
    /// Nested child steps, in recorded order.
    #[serde(default)]
    pub children: Vec<StepNode>,
}

impl StepNode {
    pub fn new(id: impl Into<String>, status: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            status: status.into(),
            detail: Value::Null,
            children: Vec::new(),
        }
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = detail;
        self
    }

    pub fn with_children(mut self, children: Vec<StepNode>) -> Self {
        self.children = children;
        self
    }
}

/// Explicit permission to rewrite a terminal run, with its audit trail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalOverride {
    pub actor: String,
    pub reason: String,
}

impl TerminalOverride {
    pub fn new(actor: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            actor: actor.into(),
            reason: reason.into(),
        }
    }
}

/// An override that was actually applied and recorded in the snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedOverride {
    pub path: String,
    pub actor: String,
    pub reason: String,
    /// Snapshot version the override rewrote.
    pub from_version: u64,
}

fn default_version() -> u64 {
    1
}

/// A run's stored snapshot: its status, factory version stamp, snapshot
/// revision and nested step tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub run_id: u64,
    pub status: RunStatus,
    /// Factory version stamp (ADR-0001 D9) the run executed with.
    #[serde(default)]
    pub factory: String,
    /// Monotonic snapshot revision; bumped on every accepted rewrite.
    #[serde(default = "default_version")]
    pub version: u64,
    /// Top-level steps in recorded order.
    #[serde(default)]
    pub steps: Vec<StepNode>,
    /// Terminal-run overrides that were applied, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<RecordedOverride>,
}

impl RunSnapshot {
    pub fn new(run_id: u64, status: RunStatus, steps: Vec<StepNode>) -> Self {
        Self {
            run_id,
            status,
            factory: String::new(),
            version: 1,
            steps,
            overrides: Vec::new(),
        }
    }

    pub fn with_factory(mut self, factory: impl Into<String>) -> Self {
        self.factory = factory.into();
        self
    }

    /// Number of step nodes in the whole tree (all nesting levels).
    pub fn step_count(&self) -> usize {
        fn count(nodes: &[StepNode]) -> usize {
            nodes.iter().map(|n| 1 + count(&n.children)).sum()
        }
        count(&self.steps)
    }
}

/// Why resolving a valid [`StepPath`] against a snapshot failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// The first unknown segment, its zero-based position and the prefix
    /// that did resolve.
    UnknownSegment {
        index: usize,
        segment: String,
        resolved: Vec<String>,
    },
    /// More than one sibling carried this segment id.
    AmbiguousSegment {
        index: usize,
        segment: String,
        matches: usize,
    },
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSegment {
                index,
                segment,
                resolved,
            } => {
                let prefix = if resolved.is_empty() {
                    "<top level>".to_string()
                } else {
                    resolved.join(&SEPARATOR.to_string())
                };
                write!(
                    f,
                    "unknown step segment '{segment}' at position {index} (resolved prefix: {prefix}); first unknown segment is '{segment}'"
                )
            }
            Self::AmbiguousSegment {
                index,
                segment,
                matches,
            } => write!(
                f,
                "ambiguous step segment '{segment}' at position {index}: {matches} sibling steps share this id"
            ),
        }
    }
}

impl std::error::Error for ResolveError {}

/// Walk every segment of `path` against the recorded step tree.
///
/// Returns the resolved node, or a structured [`ResolveError`] naming
/// the first unknown segment. Empty paths cannot reach here because
/// [`StepPath`] rejects them at construction.
pub fn resolve_path<'a>(
    snapshot: &'a RunSnapshot,
    path: &StepPath,
) -> Result<&'a StepNode, ResolveError> {
    let mut nodes = snapshot.steps.as_slice();
    let mut resolved: Vec<String> = Vec::with_capacity(path.len());
    for (index, segment) in path.segments().iter().enumerate() {
        let mut matches = nodes.iter().filter(|node| &node.id == segment);
        let Some(found) = matches.next() else {
            return Err(ResolveError::UnknownSegment {
                index,
                segment: segment.clone(),
                resolved,
            });
        };
        if matches.next().is_some() {
            let count = nodes.iter().filter(|node| &node.id == segment).count();
            return Err(ResolveError::AmbiguousSegment {
                index,
                segment: segment.clone(),
                matches: count,
            });
        }
        resolved.push(segment.clone());
        if index + 1 == path.len() {
            return Ok(found);
        }
        nodes = found.children.as_slice();
    }
    // Unreachable for a valid StepPath (non-empty), and never falls back to root.
    Err(ResolveError::UnknownSegment {
        index: 0,
        segment: String::new(),
        resolved,
    })
}

/// Proposed change to one resolved step. Only fields set to `Some` are
/// replaced; `children` and sibling steps are never touched.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

impl StepChange {
    pub fn status(status: impl Into<String>) -> Self {
        Self {
            status: Some(status.into()),
            detail: None,
        }
    }

    pub fn detail(detail: Value) -> Self {
        Self {
            status: None,
            detail: Some(detail),
        }
    }

    pub fn with_status(mut self, status: impl Into<String>) -> Self {
        self.status = Some(status.into());
        self
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// One guarded snapshot rewrite request.
#[derive(Debug, Clone, PartialEq)]
pub struct RewriteRequest {
    pub run_id: u64,
    pub path: StepPath,
    pub change: StepChange,
    pub override_terminal: Option<TerminalOverride>,
}

impl RewriteRequest {
    /// Construct a request from a raw path string, rejecting empty or
    /// malformed paths up front.
    pub fn from_raw_path(
        run_id: u64,
        raw_path: &str,
        change: StepChange,
        override_terminal: Option<TerminalOverride>,
    ) -> Result<Self, RewriteError> {
        let path = StepPath::parse(raw_path)?;
        Ok(Self {
            run_id,
            path,
            change,
            override_terminal,
        })
    }
}

/// Structured outcome of an accepted rewrite: exactly which steps
/// changed and which were left alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewriteResult {
    pub run_id: u64,
    pub path: String,
    /// Paths of steps whose own status or detail changed (sorted by tree order).
    pub changed_steps: Vec<String>,
    /// Paths of every other step in the tree, left alone.
    pub unchanged_steps: Vec<String>,
    pub version_before: u64,
    pub version_after: u64,
    pub override_applied: bool,
}

/// Structured rejection of a rewrite. Every variant is produced before
/// any write, so [`RewriteError::snapshot_unmodified`] is always true.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewriteError {
    Path(PathError),
    Resolve(ResolveError),
    RunMismatch { expected: u64, found: u64 },
    TerminalRun { status: RunStatus },
    InvalidChange { reason: String },
    InvalidOverride { reason: String },
}

impl RewriteError {
    /// Always true: no variant is ever emitted after a partial write.
    pub fn snapshot_unmodified(&self) -> bool {
        true
    }
}

impl fmt::Display for RewriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Path(err) => write!(f, "invalid step path: {err}")?,
            Self::Resolve(err) => write!(f, "path does not resolve: {err}")?,
            Self::RunMismatch { expected, found } => write!(
                f,
                "snapshot run_id {found} does not match target run_id {expected}"
            )?,
            Self::TerminalRun { status } => write!(
                f,
                "run is in terminal state '{status}' which forbids rewriting without an explicit override"
            )?,
            Self::InvalidChange { reason } => write!(f, "invalid proposed change: {reason}")?,
            Self::InvalidOverride { reason } => write!(f, "invalid terminal override: {reason}")?,
        }
        write!(
            f,
            "; snapshot left unmodified (stored bytes are byte-identical, no write performed)"
        )
    }
}

impl std::error::Error for RewriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Path(err) => Some(err),
            Self::Resolve(err) => Some(err),
            _ => None,
        }
    }
}

impl From<PathError> for RewriteError {
    fn from(err: PathError) -> Self {
        Self::Path(err)
    }
}

impl From<ResolveError> for RewriteError {
    fn from(err: ResolveError) -> Self {
        Self::Resolve(err)
    }
}

/// Copy-on-write rewrite of a run snapshot.
///
/// Validates the run id, the proposed change, full-path resolution and
/// the terminal-run guard before building a new snapshot value. The
/// input `snapshot` is never mutated. Sibling and descendant step
/// records (including every later step) are preserved.
pub fn rewrite_snapshot(
    snapshot: &RunSnapshot,
    request: &RewriteRequest,
) -> Result<(RunSnapshot, RewriteResult), RewriteError> {
    if request.run_id != snapshot.run_id {
        return Err(RewriteError::RunMismatch {
            expected: request.run_id,
            found: snapshot.run_id,
        });
    }
    match (&request.change.status, &request.change.detail) {
        (None, None) => {
            return Err(RewriteError::InvalidChange {
                reason: "neither status nor detail is set".to_string(),
            });
        }
        (Some(status), _) if status.trim().is_empty() => {
            return Err(RewriteError::InvalidChange {
                reason: "status must not be blank".to_string(),
            });
        }
        _ => {}
    }
    if let Some(ov) = &request.override_terminal {
        if ov.actor.trim().is_empty() || ov.reason.trim().is_empty() {
            return Err(RewriteError::InvalidOverride {
                reason: "override actor and reason must both be non-blank".to_string(),
            });
        }
    }

    // Resolve every segment first; never falls back to the root on error.
    resolve_path(snapshot, &request.path)?;

    if snapshot.status.is_terminal() && request.override_terminal.is_none() {
        return Err(RewriteError::TerminalRun {
            status: snapshot.status,
        });
    }

    let next_steps = apply_change_at(&snapshot.steps, request.path.segments(), &request.change);
    let mut next = snapshot.clone();
    next.steps = next_steps;
    next.version = snapshot.version.saturating_add(1);
    let override_applied = snapshot.status.is_terminal() && request.override_terminal.is_some();
    if let Some(ov) = &request.override_terminal {
        if override_applied {
            next.overrides.push(RecordedOverride {
                path: request.path.to_string(),
                actor: ov.actor.clone(),
                reason: ov.reason.clone(),
                from_version: snapshot.version,
            });
        }
    }

    let mut before_entries = Vec::new();
    let mut after_entries = Vec::new();
    collect_entries(&snapshot.steps, "", &mut before_entries);
    collect_entries(&next.steps, "", &mut after_entries);

    let mut changed_steps = Vec::new();
    let mut unchanged_steps = Vec::new();
    for ((before_path, before_node), (after_path, after_node)) in
        before_entries.iter().zip(after_entries.iter())
    {
        if before_node.status != after_node.status || before_node.detail != after_node.detail {
            changed_steps.push(before_path.clone());
        } else {
            unchanged_steps.push(after_path.clone());
        }
    }

    let result = RewriteResult {
        run_id: snapshot.run_id,
        path: request.path.to_string(),
        changed_steps,
        unchanged_steps,
        version_before: snapshot.version,
        version_after: next.version,
        override_applied,
    };
    Ok((next, result))
}

/// Replace only the addressed node's status/detail, cloning everything
/// else and keeping `children` intact at every level.
fn apply_change_at(nodes: &[StepNode], segments: &[String], change: &StepChange) -> Vec<StepNode> {
    let Some((first, rest)) = segments.split_first() else {
        return nodes.to_vec();
    };
    nodes
        .iter()
        .map(|node| {
            if node.id != *first {
                return node.clone();
            }
            let mut updated = node.clone();
            if rest.is_empty() {
                if let Some(status) = &change.status {
                    updated.status = status.clone();
                }
                if let Some(detail) = &change.detail {
                    updated.detail = detail.clone();
                }
            } else {
                updated.children = apply_change_at(&node.children, rest, change);
            }
            updated
        })
        .collect()
}

fn collect_entries<'a>(nodes: &'a [StepNode], prefix: &str, out: &mut Vec<(String, &'a StepNode)>) {
    for node in nodes {
        let path = if prefix.is_empty() {
            node.id.clone()
        } else {
            format!("{prefix}{SEPARATOR}{}", node.id)
        };
        out.push((path.clone(), node));
        collect_entries(&node.children, &path, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(status: RunStatus) -> RunSnapshot {
        RunSnapshot::new(
            42,
            status,
            vec![
                StepNode::new("build", "completed").with_children(vec![
                    StepNode::new("compile", "completed"),
                    StepNode::new("lint", "completed"),
                ]),
                StepNode::new("test", "completed").with_children(vec![
                    StepNode::new("unit", "completed"),
                    StepNode::new("integration", "completed"),
                ]),
                StepNode::new("deploy", "completed").with_detail(json!({"env": "prod"})),
            ],
        )
        .with_factory("abcdef123456")
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn empty_and_malformed_paths_are_rejected() -> TestResult {
        for raw in [
            "",
            "   ",
            "/",
            "/build",
            "build/",
            "build//test",
            ".",
            "..",
            "build/./test",
            "build/../test",
            "build/ unit",
            " build",
            "build ",
        ] {
            let parsed = StepPath::parse(raw);
            assert!(parsed.is_err(), "expected {raw:?} to be rejected");
            assert!(StepPath::new(Vec::<String>::new()).is_err());
            let serde_err = serde_json::from_str::<StepPath>(&format!("\"{raw}\""));
            assert!(serde_err.is_err(), "serde accepted {raw:?}");
        }
        assert!(StepPath::new(["build", "test"]).is_ok());
        Ok(())
    }

    #[test]
    fn unknown_nested_tail_is_rejected_and_names_first_unknown_segment() -> TestResult {
        let snap = snapshot(RunStatus::Running);
        let path = StepPath::parse("test/unit/nonexistent")?;
        let err = resolve_path(&snap, &path).err().ok_or("expected error")?;
        match &err {
            ResolveError::UnknownSegment {
                index,
                segment,
                resolved,
            } => {
                assert_eq!(*index, 2);
                assert_eq!(segment, "nonexistent");
                assert_eq!(resolved, &vec!["test".to_string(), "unit".to_string()]);
            }
            other => return Err(format!("wrong error: {other}").into()),
        }
        Ok(())
    }

    #[test]
    fn rewrite_of_earlier_step_preserves_all_later_steps_and_children() -> TestResult {
        let snap = snapshot(RunStatus::Running);
        let req = RewriteRequest::from_raw_path(42, "build", StepChange::status("failed"), None)?;
        let (next, report) = rewrite_snapshot(&snap, &req)?;
        assert_eq!(next.steps.len(), 3);
        assert_eq!(next.steps[0].status, "failed");
        assert_eq!(next.steps[0].children, snap.steps[0].children);
        assert_eq!(next.steps[1], snap.steps[1]);
        assert_eq!(next.steps[2], snap.steps[2]);
        assert_eq!(report.changed_steps, vec!["build".to_string()]);
        assert!(report.unchanged_steps.contains(&"test".to_string()));
        assert!(report.unchanged_steps.contains(&"test/unit".to_string()));
        assert!(report
            .unchanged_steps
            .contains(&"test/integration".to_string()));
        assert!(report.unchanged_steps.contains(&"deploy".to_string()));
        assert_eq!(report.unchanged_steps.len() + report.changed_steps.len(), 7);
        Ok(())
    }

    #[test]
    fn terminal_run_rejected_without_override_and_allowed_with_recorded_override() -> TestResult {
        for status in [RunStatus::Completed, RunStatus::Failed] {
            let snap = snapshot(status);
            let before = snap.clone();
            let req =
                RewriteRequest::from_raw_path(42, "test", StepChange::status("failed"), None)?;
            let err = rewrite_snapshot(&snap, &req)
                .err()
                .ok_or("expected rejection")?;
            assert!(err.snapshot_unmodified());
            assert_eq!(snap, before, "input snapshot must not mutate");
            assert!(matches!(err, RewriteError::TerminalRun { .. }));

            let req = RewriteRequest::from_raw_path(
                42,
                "test",
                StepChange::status("failed"),
                Some(TerminalOverride::new("operator", "manual audit correction")),
            )?;
            let (next, report) = rewrite_snapshot(&snap, &req)?;
            assert_eq!(next.status, status, "run-level status stays truthful");
            assert!(report.override_applied);
            assert_eq!(next.overrides.len(), 1);
            assert_eq!(next.overrides[0].path, "test");
            assert_eq!(next.overrides[0].reason, "manual audit correction");
            assert_eq!(next.steps[0], snap.steps[0]);
            assert_eq!(next.steps[2], snap.steps[2]);
        }
        Ok(())
    }

    #[test]
    fn malformed_override_and_change_are_rejected() -> TestResult {
        let snap = snapshot(RunStatus::Completed);
        let req = RewriteRequest::from_raw_path(
            42,
            "test",
            StepChange::status("failed"),
            Some(TerminalOverride::new("  ", "")),
        )?;
        assert!(matches!(
            rewrite_snapshot(&snap, &req),
            Err(RewriteError::InvalidOverride { .. })
        ));
        let req = RewriteRequest::from_raw_path(42, "test", StepChange::default(), None)?;
        assert!(matches!(
            rewrite_snapshot(&snap, &req),
            Err(RewriteError::InvalidChange { .. })
        ));
        Ok(())
    }
}
