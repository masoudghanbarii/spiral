//! spiral_store::intake_claims — the cross-definition intake registry's
//! file side (issue #127): the append-only JSONL claim log under the
//! store home, the single source of truth for which pipeline
//! definition claimed which incoming event.
//!
//! File layout under the store home (`$SPIRAL_HOME`):
//!
//! ```text
//! intake/claims.jsonl   one claim record per line, in claim order
//! ```
//!
//! One line is one `{"key":…,"definition":…,"ts":…}` record, appended
//! once and never rewritten and never removed: removing a claim would
//! silently hand its events to whoever claims next, so the registry
//! has no removal — a re-claim appends nothing, and the first record
//! for a key stays the authority whatever any definition declares
//! later. Reader-side tolerance applies like every JSONL store here:
//! malformed lines are skipped, never fatal.
//!
//! The claim SEMANTICS live in `spiral_core::intake_registry` (ADR-0001
//! D2): this module only walks, reads, appends and lets
//! [`IntakeClaimStore::claim`] re-read the file after its append so the
//! authoritative claimant rides the verdict even when two daemons race
//! on one relay burst.

use spiral_core::intake_registry::{ClaimOutcome, IntakeClaim, IntakeRegistry};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The directory name under the store home (issue #127).
const INTAKE: &str = "intake";
/// The claim log's file name.
const CLAIMS: &str = "claims.jsonl";

/// The append-only intake claim log rooted at a store home.
#[derive(Debug, Clone)]
pub struct IntakeClaimStore {
    home: PathBuf,
}

impl IntakeClaimStore {
    /// Open (or create) the claim log under `home`: creates `home` and
    /// `home/intake/` with mode `0700` as needed, the log itself only
    /// when the first claim is appended (`0600`). An existing lax
    /// directory is tightened back (ADR-0001 D12).
    pub fn open(home: impl Into<PathBuf>) -> io::Result<IntakeClaimStore> {
        let home = home.into();
        for dir in [&home, &home.join(INTAKE)] {
            if let Err(e) = fs::create_dir(dir) {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("could not create {}: {e}", dir.display()),
                    ));
                }
            }
            enforce_dir_mode(dir, 0o700)?;
        }
        Ok(IntakeClaimStore { home })
    }

    /// The store home, under which `intake/claims.jsonl` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The claim log's path.
    fn path(&self) -> PathBuf {
        self.home.join(INTAKE).join(CLAIMS)
    }

    /// Every claim record of the log, in file order — the order the
    /// claims were appended in, and so the order the registry's
    /// authority reads from. Malformed lines are skipped (reader-side
    /// tolerance); a log that does not exist yet is zero claims.
    pub fn claims(&self) -> io::Result<Vec<IntakeClaim>> {
        let content = match fs::read_to_string(self.path()) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io::Error::new(e.kind(), e.to_string())),
        };
        Ok(content
            .lines()
            .filter(|line| !line.is_empty())
            .filter_map(|line| spiral_core::serde_json::from_str::<IntakeClaim>(line).ok())
            .collect())
    }

    /// Claim `key` for `definition`: consult, append when unclaimed,
    /// re-read and answer with the authoritative claimant ([`spiral_core::intake_registry::IntakeRegistry`]
    /// semantics — the first record for a key wins). Two daemons
    /// claiming in the same burst see one `Won` and one `Held`, each
    /// answered with the true claimant either way.
    pub fn claim(&self, key: &str, definition: &str, ts: &str) -> io::Result<ClaimOutcome> {
        // The consult first: a record already holding the key decides
        // — no write, no verdict from memory alone.
        let registry = IntakeRegistry::from_claims(self.claims()?);
        if let Some(claimant) = registry.claimant(key) {
            return Ok(ClaimOutcome::Held {
                definition: claimant.to_string(),
            });
        }
        // Nothing holds the key: append the record, then re-read and
        // answer by who led the file for the key. A racing writer's
        // record between the consult and the append sits before our
        // line in the file, so theirs is the authority; no racing
        // writer, and our own line leads — the claim is ours.
        self.append_record(key, definition, ts)?;
        let first = self
            .claims()?
            .into_iter()
            .find(|claim| claim.key == key)
            .map(|claim| claim.definition);
        Ok(match first {
            Some(first) if first == definition => ClaimOutcome::Won,
            Some(claimant) => ClaimOutcome::Held {
                definition: claimant,
            },
            // A line-buffered append cannot lose its own line: our own
            // record answering for itself.
            None => ClaimOutcome::Won,
        })
    }

    /// Append one claim record as one line. The file is created with
    /// mode `0600` (ADR-0001 D12); the record line goes out compact.
    fn append_record(&self, key: &str, definition: &str, ts: &str) -> io::Result<()> {
        let line = spiral_core::serde_json::json!({
            "key": key,
            "definition": definition,
            "ts": ts,
        })
        .to_string();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.path())
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("could not open {}: {e}", self.path().display()),
                )
            })?;
        // One write: the record and its newline together, so a racing
        // appender cannot interleave between the two and merge the
        // records into one unparseable line (the claim's own line
        // answering for itself needs the line whole).
        let mut bytes = line.into_bytes();
        bytes.push(b'\n');
        file.write_all(&bytes)?;
        Ok(())
    }
}

/// Tighten a directory to `mode` when it reads looser (ADR-0001 D12).
fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    let permissions = fs::metadata(dir)?.permissions();
    if permissions.mode() & 0o777 != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}
