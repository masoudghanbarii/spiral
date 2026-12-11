//! spiral_store::regressions — the regression ledger (issue #35). A
//! shipped defect that escaped is only worth something if the next run
//! can see it: one line per escaped defect, in
//! `$SPIRAL_HOME/regressions/<owner>__<repo>.jsonl`, carrying the cause
//! item, the kind, the evidence number, the cause issue's acceptance
//! criteria text and the merged SHA — the exact record a regression
//! replay reads later, with no store to rebuild first.
//!
//! The ledger follows the trace store's conventions (ADR-0001 D4/D12):
//! append-only JSONL, one directory per repo never split, the
//! directory created `0700`, the file `0600`, repeats dropped by line —
//! a `(cause, kind, evidence)` already in the ledger is written once,
//! so running the linking pass twice appends one line per link.

use serde_json::{Map, Value};
use spiral_core::span::ItemRef;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// One line of `$SPIRAL_HOME/regressions/<owner>__<repo>.jsonl` (issue
/// #35). `cause` is the canonical `owner/repo#issue` form of the item
/// whose run shipped the defect; `kind` is `reopened`, `follow_up` or
/// `reverted`; `evidence` is the GitHub number of the escape; `criteria`
/// is the cause issue's acceptance-criteria text; `sha` is the merged
/// SHA, when the merge spoke one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RegressionLine {
    /// The item whose run shipped the defect.
    pub cause: String,
    /// How the defect escaped (`reopened`, `follow_up`, `reverted`).
    pub kind: String,
    /// The GitHub number of the escape (issue or pull request).
    pub evidence: u64,
    /// The cause issue's acceptance-criteria text.
    pub criteria: String,
    /// The merged SHA of the shipping run.
    pub sha: Option<String>,
}

/// The ledger file of one item's repo (issue #35): one file per
/// `owner/repo`, items of the same repo share it.
pub fn ledger_path(home: &Path, item: &ItemRef) -> PathBuf {
    home.join("regressions")
        .join(format!("{}__{}.jsonl", item.owner, item.repo))
}

/// Append one regression line to the item's repo ledger. The line is
/// written once; a `(cause, kind, evidence)` already present is a no-op
/// (`Ok(false)`), so every pass may offer every link. The file is
/// created with mode `0600` on first append, its directory `0700`
/// (ADR-0001 D12).
pub fn append_regression(home: &Path, item: &ItemRef, line: &RegressionLine) -> io::Result<bool> {
    let path = ledger_path(home, item);
    create_owner_only(&path)?;
    if recorded(&path, line)? {
        return Ok(false);
    }
    // `mode` applies only when the file is created here (ADR-0001 D12).
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("could not open {}: {e}", path.display())))?;
    file.write_all(to_line(line).as_bytes())?;
    file.write_all(b"\n")?;
    Ok(true)
}

/// One line as JSON: `cause`, `kind`, `evidence`, `criteria`, `sha` —
/// serialised with that field order. A missing SHA serialises as no
/// field, never a null.
fn to_line(line: &RegressionLine) -> String {
    let mut object = Map::new();
    object.insert(String::from("cause"), Value::String(line.cause.clone()));
    object.insert(String::from("kind"), Value::String(line.kind.clone()));
    object.insert(
        String::from("evidence"),
        Value::Number(line.evidence.into()),
    );
    object.insert(
        String::from("criteria"),
        Value::String(line.criteria.clone()),
    );
    if let Some(sha) = &line.sha {
        object.insert(String::from("sha"), Value::String(sha.clone()));
    }
    Value::Object(object).to_string()
}

/// One recorded line from the ledger: its `(cause, kind, evidence)`.
/// Malformed lines cannot match: they are skipped like the trace
/// reader's errors (a ledger stays append-only, and a later line of the
/// same defect is still offered on the next pass).
fn recorded(path: &Path, line: &RegressionLine) -> io::Result<bool> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    Ok(content.lines().any(|text| recorded_line(text, line)))
}

/// Whether one ledger line records the same `(cause, kind, evidence)` as
/// `line`.
fn recorded_line(text: &str, line: &RegressionLine) -> bool {
    let Ok(Value::Object(other)) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    other.get("cause").and_then(Value::as_str) == Some(line.cause.as_str())
        && other.get("kind").and_then(Value::as_str) == Some(line.kind.as_str())
        && other.get("evidence").and_then(Value::as_u64) == Some(line.evidence)
}

/// Create the ledger's directory owner-only (ADR-0001 D12): the store
/// home and `regressions/` each `0700` on creation, tightened when they
/// exist from before (the `TraceStore::open` pattern).
fn create_owner_only(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let Some(parent) = path.parent().and_then(Path::parent) else {
        return Ok(());
    };
    for dir in [parent, path.parent().expect("checked above")] {
        match fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("could not create {}: {e}", dir.display()),
                ))
            }
        }
        let permissions = fs::metadata(dir)?.permissions();
        if permissions.mode() & 0o777 != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}
