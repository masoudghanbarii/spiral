//! spiral_core::stage_pipeline — user-defined stage pipelines for
//! production lines (issue #200).
//!
//! A line's queue was a flat FIFO: one implicit stage between dispatch
//! and done. This module is the declarative stage layer on top of it —
//! the pure model every edge shares, in the crate's own discipline
//! (takes data, returns data, no I/O, no clock, ADR-0001 D2):
//!
//!   - [`StagePipeline`] / [`StageDef`], the ordered stage definitions
//!     a line declares — parallel steps, per-stage capacity and the
//!     auto-advance flag, validated against a hard maximum stage count
//!     ([`MAX_STAGES`]);
//!   - [`configure`], the ONE parse of the declarative configuration —
//!     the plan and the apply paths both resolve through it, so equal
//!     inputs always produce equal stage identities
//!     ([`StageIdentity`]); a non-boolean auto-advance scalar is a
//!     configuration error, never an implicit `true`;
//!   - [`StepRow`], the queue identity of a pipeline line: **one row
//!     per step**, delivery + stage + step, siblings distinct
//!     ([`row_id`]);
//!   - [`admit_row`], stage-aware admission: the per-stage capacity is
//!     resolved from the LIVE definition first; a stage the live
//!     definition no longer names falls back to the snapshot captured
//!     on the dispatch; a legacy row with an empty stage key draws
//!     from the conservative shared pool ([`LEGACY_SHARED_CAPACITY`])
//!     instead of bypassing limits;
//!   - [`backfill`], the migration half: stage snapshots stamped onto
//!     existing dispatches, key-empty records kept on the shared pool;
//!   - [`retry_step`], retry scoped to the failed step: the step
//!     re-opens, its later stages settle, and the sibling steps of the
//!     same stage are untouched;
//!   - [`advance`], the auto-advance rule: a stage whose every step is
//!     done hands the dispatch to the next stage only when its
//!     `auto_advance` flag is set;
//!   - [`PipelineRows`], [`expand_legacy`], the reversible identity
//!     change: drain, re-key dispatch rows to one row per step,
//!     restore, with the pre-existing dispatch identity surviving the
//!     round trip;
//!   - [`remove_stage_plan`] / [`apply_removal`], the transactional
//!     removal: queued step rows cancelled, stage-bound automations
//!     deleted, explicit manual moves preserved, and display-only
//!     placements that referenced the stage cleared;
//!   - [`acquire_both`], the parent-then-child run-lock acquisition
//!     that fails fast on contention and retries the conflict instead
//!     of blocking both holders, so a stage removal cannot deadlock;
//!   - [`StageEditor`], the feature-flag gate: stage mutations are
//!     refused while the flag is off — the incomplete editing surface
//!     stays unreachable.
//!
//! The module is deliberately apart from [`crate::pipeline`] (issue
//! #206): there "pipeline" names the iterative loop engine a run
//! executes; here it names the stages a production line's queue is
//! organised into.

use crate::automation_yaml::{Yaml, YamlError};
use crate::span::ItemRef;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::{Mutex, MutexGuard};

// ------------------------------------------------------------------------
// The definitions
// ------------------------------------------------------------------------

/// The hard maximum of stages one line may declare (issue #200,
/// pitfall 11): a pathological definition cannot grow without limit.
/// The validator refuses a longer one at plan and apply alike.
pub const MAX_STAGES: usize = 16;

/// The hard maximum of parallel steps one stage may declare.
pub const MAX_STEPS: usize = 8;

/// The step name of a stage declared without explicit steps: the whole
/// stage is one step, so the row identity stays one row per step.
pub const IMPLICIT_STEP: &str = "main";

/// The per-stage admission limit of a stage that declares none: the
/// flat queue's own default capacity (`budgets.max_pending`, 12), so a
/// stage section that only names keys never narrows the old queue.
pub const DEFAULT_STAGE_CAPACITY: u64 = 12;

/// The conservative shared pool legacy rows draw from (issue #200,
/// pitfall 1): records backfilled with an EMPTY stage key share one
/// pool of this size instead of bypassing admission limits —
/// deliberately tighter than the flat queue's own `max_pending`
/// (12): a migrated line errs slow rather than over-free, and never
/// gives a stage-less record its own unbounded stage.
pub const LEGACY_SHARED_CAPACITY: u64 = 4;

/// One declared stage: its key, its optional parallel steps, its
/// optional per-stage capacity and its auto-advance flag.
///
/// Serialisation is the `[[pipeline.stages]]` table of `factory.toml`:
/// `deny_unknown_fields` keeps an operator's typo an error, and
/// `auto_advance` is a TOML boolean field — a scalar like `"yes"` is a
/// parse error, never an implicit `true` (issue #200, strict
/// booleans).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageDef {
    /// The stage key, a lowercase slug — the board column the stage is.
    pub key: String,
    /// The parallel steps, in declaration order. Absent or empty means
    /// the one implicit step ([`IMPLICIT_STEP`]).
    #[serde(default)]
    pub steps: Vec<String>,
    /// The per-stage admission limit: at this many open rows in the
    /// stage a new one is refused ([`StageAdmit::Full`]). Absent means
    /// [`DEFAULT_STAGE_CAPACITY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<u64>,
    /// Whether completing every step of this stage hands the dispatch
    /// to the next stage automatically. When false the dispatch parks
    /// on the stage until an operator moves it. Absent (TOML) means
    /// false — a bool, never a lenient string.
    #[serde(default)]
    pub auto_advance: bool,
}

impl StageDef {
    /// The stage's step names: the declared steps, or the one implicit
    /// step when none were declared.
    pub fn step_names(&self) -> Vec<String> {
        if self.steps.is_empty() {
            vec![IMPLICIT_STEP.to_string()]
        } else {
            self.steps.clone()
        }
    }

    /// The stage's admission limit: the declared one, or the default.
    pub fn limit(&self) -> u64 {
        self.capacity.unwrap_or(DEFAULT_STAGE_CAPACITY)
    }
}

/// The stage pipeline of one line: the ordered stages, in declaration
/// order — stage 0 is where a dispatch enters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagePipeline {
    /// The stages, in order.
    pub stages: Vec<StageDef>,
}

impl StagePipeline {
    /// The empty pipeline: the pre-pipeline flat queue. A line with it
    /// admits and dispatches exactly as before this module existed.
    pub fn empty() -> StagePipeline {
        StagePipeline::default()
    }

    /// Whether the line declares any stage at all.
    pub fn is_flat(&self) -> bool {
        self.stages.is_empty()
    }

    /// The definition out of already-parsed stage tables, validated.
    /// `Err` names every problem; the same validator the file parse
    /// and the editor's own edits run, so no surface can install a
    /// definition the rules would refuse.
    pub fn from_defs(stages: Vec<StageDef>) -> Result<StagePipeline, Vec<String>> {
        let errors = validate_stage_defs(&stages);
        if !errors.is_empty() {
            return Err(errors);
        }
        Ok(StagePipeline { stages })
    }

    /// The stage at `key`, with its position.
    pub fn stage_of(&self, key: &str) -> Option<(usize, &StageDef)> {
        self.stages
            .iter()
            .enumerate()
            .find(|(_, stage)| stage.key == key)
    }

    /// The per-stage admission limit resolved for `key` against this
    /// live definition: the stage's own limit, or `None` when the live
    /// definition does not name the key (the caller falls back to the
    /// dispatch's snapshot).
    pub fn limit_of(&self, key: &str) -> Option<u64> {
        self.stage_of(key).map(|(_, stage)| stage.limit())
    }

    /// The key of the next stage after `key`, in declaration order —
    /// `None` on the last stage or for a key the definition does not
    /// name.
    pub fn next_stage(&self, key: &str) -> Option<String> {
        self.stage_of(key)
            .and_then(|(index, _)| self.stages.get(index + 1))
            .map(|stage| stage.key.clone())
    }

    /// The identity of the first stage: where a dispatch enters.
    pub fn entry(&self) -> Option<&StageDef> {
        self.stages.first()
    }
}

/// A lowercase slug: `a`–`z`, digits, `_`, `.`, `-`, starting with a
/// letter or digit, at most 64 characters.
pub fn valid_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Validate a stage definition list against the pipeline rules. The
/// names in the messages match the `[[pipeline.stages]]` table, so the
/// TOML and YAML surfaces read the same error.
pub fn validate_stage_defs(stages: &[StageDef]) -> Vec<String> {
    let mut errors = Vec::new();
    if stages.len() > MAX_STAGES {
        errors.push(format!(
            "pipeline.stages declares {} stages, more than the hard maximum of {MAX_STAGES}",
            stages.len()
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for (index, stage) in stages.iter().enumerate() {
        let at = format!("pipeline.stages[{index}]");
        if stage.key.is_empty() {
            errors.push(format!("{at}: the key is empty"));
        } else if !valid_key(&stage.key) {
            errors.push(format!(
                "{at}: the key {:?} is not a lowercase slug (a-z0-9._-)",
                stage.key
            ));
        } else if !seen.insert(stage.key.clone()) {
            errors.push(format!("{at}: the key {:?} is declared twice", stage.key));
        }
        if stage.steps.len() > MAX_STEPS {
            errors.push(format!(
                "{at}: {} steps, more than the hard maximum of {MAX_STEPS}",
                stage.steps.len()
            ));
        }
        let mut step_seen = std::collections::HashSet::new();
        for step in &stage.steps {
            if step.is_empty() || !valid_key(step) {
                errors.push(format!("{at}: the step {:?} is not a lowercase slug", step));
            } else if !step_seen.insert(step.clone()) {
                errors.push(format!("{at}: the step {:?} is declared twice", step));
            }
        }
        if let Some(capacity) = stage.capacity {
            if capacity == 0 {
                errors.push(format!("{at}: a capacity of 0 holds nothing"));
            }
        }
    }
    errors
}

// ------------------------------------------------------------------------
// The declarative configuration (strict)
// ------------------------------------------------------------------------

/// A configuration error, phrased for an operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    /// What went wrong, with the stage table's own name in it.
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

impl From<YamlError> for ConfigError {
    fn from(e: YamlError) -> Self {
        ConfigError {
            message: e.to_string(),
        }
    }
}

fn conf_err(message: impl fmt::Display) -> ConfigError {
    ConfigError {
        message: message.to_string(),
    }
}

/// A strict boolean read (issue #200, pitfall 9): only `true` /
/// `false` are booleans. A scalar like `"yes"`, `"1"` or `0` is a
/// configuration error naming the field, never an implicit `true` —
/// the plan and the apply paths share this read, so no surface is
/// lenient on its own.
pub fn bool_strict(stage_key: &str, field: &str, value: &Yaml) -> Result<bool, ConfigError> {
    match value {
        Yaml::Bool(flag) => Ok(*flag),
        Yaml::Str(text) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: {text:?} is a string, not a boolean (true / false)"
        ))),
        Yaml::Int(i) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: {i} is an integer, not a boolean (true / false)"
        ))),
        Yaml::Float(fl) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: {fl} is a float, not a boolean (true / false)"
        ))),
        Yaml::Null => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: null is not a boolean (true / false)"
        ))),
        Yaml::Seq(_) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: a sequence is not a boolean (true / false)"
        ))),
        Yaml::Map(_) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: a mapping is not a boolean (true / false)"
        ))),
    }
}

/// A strict integer read for the capacity: a non-integer scalar is a
/// configuration error, never an implicit default.
fn int_strict(stage_key: &str, field: &str, value: &Yaml) -> Result<u64, ConfigError> {
    match value {
        Yaml::Int(i) if *i >= 0 => Ok(*i as u64),
        Yaml::Int(i) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: {i} is negative"
        ))),
        Yaml::Str(s) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: {s:?} is a string, not an integer"
        ))),
        Yaml::Bool(b) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: {b} is a boolean, not an integer"
        ))),
        Yaml::Float(fl) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: {fl} is a float, not an integer"
        ))),
        Yaml::Null => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: null is not an integer"
        ))),
        Yaml::Seq(_) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: a sequence is not an integer"
        ))),
        Yaml::Map(_) => Err(conf_err(format!(
            "pipeline stage {stage_key:?}: {field}: a mapping is not an integer"
        ))),
    }
}

/// A scalar string read for keys and steps: a string is required.
fn str_strict(field: &str, value: &Yaml) -> Result<String, ConfigError> {
    match value {
        Yaml::Str(s) => Ok(s.clone()),
        Yaml::Int(i) => Err(conf_err(format!(
            "{field}: {i} is an integer, not a string"
        ))),
        Yaml::Bool(b) => Err(conf_err(format!("{field}: {b} is a boolean, not a string"))),
        _ => Err(conf_err(format!("{field}: not a string"))),
    }
}

// ------------------------------------------------------------------------
// Stage identities — the one resolver the plan and apply paths share
// ------------------------------------------------------------------------

/// The identity one stage reports to the plan and to the apply: its
/// position, its key and its resolved concurrency (the admission
/// limit). Built by [`identities`], through the one
/// [`configure`]-shaped resolution both paths run, so equal inputs
/// always produce equal identities (issue #200, handoff step 8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageIdentity {
    /// The stage's position, 0-based: where a dispatch enters is 0.
    pub index: usize,
    /// The stage key.
    pub key: String,
    /// The resolved admission limit (the declared capacity or
    /// [`DEFAULT_STAGE_CAPACITY`]).
    pub concurrency: u64,
}

/// The identities of a validated pipeline, in declaration order.
pub fn identities(pipeline: &StagePipeline) -> Vec<StageIdentity> {
    pipeline
        .stages
        .iter()
        .enumerate()
        .map(|(index, stage)| StageIdentity {
            index,
            key: stage.key.clone(),
            concurrency: stage.limit(),
        })
        .collect()
}

/// The ONE read of a declarative stage configuration, from the YAML
/// value a surface parsed — the plan and the apply paths both call
/// this exact function ([`plan_stages`] and [`apply_stages`] are thin
/// over it), which is why equal inputs cannot produce divergent
/// definitions (issue #200, handoff step 8, pitfall 10's resolution).
///
/// `value` is the mapping that carries the `stages` sequence (the
/// document root or its `pipeline` table). Strict throughout:
///
///   - more than [`MAX_STAGES`] stages is a configuration error, at
///     this read — the hard maximum holds at plan AND apply (issue
///     #200, handoff step 10);
///   - `auto_advance` only accepts a boolean: a scalar like `"yes"`
///     is a configuration error naming the field, never an implicit
///     `true` (issue #200, handoff step 9, pitfall 10);
///   - `capacity` only accepts a non-negative integer, keys and steps
///     only strings, unknown fields are errors.
pub fn configure(value: &Yaml) -> Result<StagePipeline, ConfigError> {
    // The stages sequence: at `stages`, or under a `pipeline` table.
    let stages_value = match value.get("stages") {
        Some(found) => found,
        None => match value.get("pipeline").and_then(|p| p.get("stages")) {
            Some(found) => found,
            None => return Ok(StagePipeline::empty()),
        },
    };
    if matches!(stages_value, Yaml::Null) {
        return Ok(StagePipeline::empty());
    }
    let entries = match stages_value.as_seq() {
        Some(entries) => entries.as_slice(),
        None => {
            return Err(conf_err(format!(
                "pipeline.stages: expected a sequence of stage tables, found {}",
                yaml_kind(stages_value)
            )))
        }
    };
    if entries.len() > MAX_STAGES {
        return Err(conf_err(format!(
            "pipeline.stages declares {} stages, more than the hard maximum of {MAX_STAGES}",
            entries.len()
        )));
    }
    let mut stages: Vec<StageDef> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let at = format!("pipeline.stages[{index}]");
        let table = match entry.as_map() {
            Some(table) => table,
            None => {
                return Err(conf_err(format!(
                    "{at}: expected a stage table, found {}",
                    yaml_kind(entry)
                )))
            }
        };
        let key = match entry.get("key") {
            Some(found) => str_strict(&format!("{at}.key"), found)?,
            None => return Err(conf_err(format!("{at}: no key"))),
        };
        let steps = match entry.get("steps") {
            None | Some(Yaml::Null) => Vec::new(),
            Some(Yaml::Seq(items)) => {
                let mut steps = Vec::with_capacity(items.len());
                for item in items {
                    steps.push(str_strict(&format!("{at}.steps"), item)?);
                }
                steps
            }
            Some(other) => {
                return Err(conf_err(format!(
                    "pipeline stage {key:?}: steps: expected a sequence of step names, found {}",
                    yaml_kind(other)
                )))
            }
        };
        let capacity = match entry.get("capacity") {
            None | Some(Yaml::Null) => None,
            Some(found) => Some(
                int_strict(&key, "capacity", found).map_err(|e| conf_err(format!("{at}: {e}")))?,
            ),
        };
        let auto_advance = match entry.get("auto_advance") {
            // Strict (issue #200, pitfall 10): an explicit value —
            // `null` among them — is a non-boolean scalar when it is
            // not a boolean, and is refused. Absent means false.
            None => false,
            Some(found) => bool_strict(&key, "auto_advance", found)
                .map_err(|e| conf_err(format!("{at}: {e}")))?,
        };
        // Unknown fields are a configuration error: an operator's typo
        // is refused, never silently carried.
        for (name, _) in table {
            if !matches!(name.as_str(), "key" | "steps" | "capacity" | "auto_advance") {
                return Err(conf_err(format!("{at}: unknown field {name:?}")));
            }
        }
        stages.push(StageDef {
            key,
            steps,
            capacity,
            auto_advance,
        });
    }
    StagePipeline::from_defs(stages).map_err(|errors| {
        conf_err(
            errors
                .into_iter()
                .map(|e| format!("pipeline.stages: {e}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    })
}

/// Read a declarative stage pipeline from YAML text and return the
/// pipeline identity it would install — the PLAN path's resolution
/// (issue #200, handoff step 8). Reads only; nothing applies.
pub fn plan_stages(text: &str) -> Result<Vec<StageIdentity>, ConfigError> {
    let value = crate::automation_yaml::parse(text).map_err(ConfigError::from)?;
    Ok(identities(&configure(&value)?))
}

/// Read the same YAML text and return the pipeline it installs plus
/// the identities it reports — the APPLY path's resolution. It runs
/// the SAME [`configure`] the plan path runs, so both paths report
/// identical stage identities and concurrency for the same input
/// definition, by construction (issue #200, handoff step 8).
pub fn apply_stages(text: &str) -> Result<(StagePipeline, Vec<StageIdentity>), ConfigError> {
    let value = crate::automation_yaml::parse(text).map_err(ConfigError::from)?;
    let pipeline = configure(&value)?;
    let report = identities(&pipeline);
    Ok((pipeline, report))
}

/// The value's YAML kind, for the error text.
fn yaml_kind(value: &Yaml) -> &'static str {
    match value {
        Yaml::Null => "null",
        Yaml::Bool(_) => "a boolean",
        Yaml::Int(_) => "an integer",
        Yaml::Float(_) => "a float",
        Yaml::Str(_) => "a string",
        Yaml::Seq(_) => "a sequence",
        Yaml::Map(_) => "a mapping",
    }
}

// ------------------------------------------------------------------------
// The queue: one row per step
// ------------------------------------------------------------------------

/// The lifecycle of one step row: where a dispatched item sits between
/// admission and closure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowState {
    /// Waiting for its step's capacity or execution.
    Waiting,
    /// The step is executing.
    Running,
    /// The step failed; a step-scoped retry re-opens it.
    Failed,
    /// The step is done; it holds no more capacity.
    Done,
}

/// One queue row (issue #200, handoff step 2): **one row per step**.
/// A dispatch's rows share its delivery identity; sibling steps within
/// a stage stay distinct by their step. `capacity` is the snapshot
/// captured on the dispatch — the fallback an admission reads when the
/// live definition no longer names the stage (`stage` empty on a
/// legacy row: the conservative shared pool).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRow {
    /// The work item.
    pub item: ItemRef,
    /// The delivery GUID — the dispatch's identity.
    pub delivery: String,
    /// The stage key; empty on a legacy (pre-pipeline) row.
    pub stage: String,
    /// The step inside the stage; empty means the implicit step.
    pub step: String,
    /// The per-stage capacity captured on the dispatch (`0` = unset).
    pub capacity: u64,
    /// The row's lifecycle state.
    pub state: RowState,
}

impl StepRow {
    /// A legacy flat-queue row: no stage, no step, the shared pool.
    pub fn legacy(item: ItemRef, delivery: String) -> StepRow {
        StepRow {
            item,
            delivery,
            stage: String::new(),
            step: String::new(),
            capacity: 0,
            state: RowState::Waiting,
        }
    }

    /// The row's one-per-step identity: delivery, stage, step — stable
    /// across a drain and a restore (the identity change's reversibility
    /// proof, issue #200 handoff step 2).
    pub fn row_id(&self) -> String {
        row_id(&self.delivery, &self.stage, &self.step)
    }

    /// Whether the row still holds its stage's capacity: waiting,
    /// running and failed rows hold it; done steps hold nothing.
    pub fn holds_capacity(&self) -> bool {
        !matches!(self.state, RowState::Done)
    }
}

/// The one-per-step identity of a queue row, from its three names.
pub fn row_id(delivery: &str, stage: &str, step: &str) -> String {
    // The unit separator: a name may never contain it, so the join is
    // injective over the (delivery, stage, step) triples it names.
    format!("{delivery}\u{1f}{stage}\u{1f}{step}")
}

/// Why a pipeline operation refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineError {
    /// The row identity is already on the ledger — one row per step
    /// means exactly one, never an overwrite that would lose a step.
    DuplicateRow(String),
    /// The named row is not on the ledger.
    UnknownRow(String),
    /// The named stage is not in the definition (a removal or an
    /// advance named a stage the definition does not declare).
    UnknownStage(String),
    /// The stage edit ran while the feature flag was off.
    FeatureDisabled,
    /// The lock acquisition gave up after its bounded attempts: the
    /// contention is reported, never a blocking wait (pitfall 6).
    LockContention { attempts: u32 },
    /// The stage edit carried an invalid definition (the hard maximum,
    /// key and step rules apply to edits, as to the initial file).
    InvalidStage(String),
}

impl fmt::Display for PipelineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PipelineError::DuplicateRow(id) => write!(
                f,
                "pipeline row {id:?} is already on the ledger (one row per step)"
            ),
            PipelineError::UnknownRow(id) => {
                write!(f, "pipeline row {id:?} is not on the ledger")
            }
            PipelineError::UnknownStage(key) => {
                write!(f, "pipeline stage {key:?} is not in the definition")
            }
            PipelineError::FeatureDisabled => {
                write!(f, "stage editing is feature-flagged off")
            }
            PipelineError::LockContention { attempts } => write!(
                f,
                "the parent and child run locks stayed contended for {attempts} attempts"
            ),
            PipelineError::InvalidStage(message) => {
                write!(f, "the stage edit is invalid: {message}")
            }
        }
    }
}

impl std::error::Error for PipelineError {}

/// Push a row onto the ledger; a duplicate identity is refused
/// ([`PipelineError::DuplicateRow`]) — never an overwrite.
pub fn push_row(rows: &mut Vec<StepRow>, row: StepRow) -> Result<(), PipelineError> {
    let id = row.row_id();
    if rows.iter().any(|existing| existing.row_id() == id) {
        return Err(PipelineError::DuplicateRow(id));
    }
    rows.push(row);
    Ok(())
}

// ------------------------------------------------------------------------
// Stage-aware admission
// ------------------------------------------------------------------------

/// What stage-aware admission decided for one candidate row (issue
/// #200, handoff step 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageAdmit {
    /// The stage has room; the candidate is admitted.
    Admit,
    /// The stage is at its resolved capacity; the candidate is refused
    /// with the limit it was measured against.
    Full { limit: u64 },
}

/// Resolve the admission limit for one candidate row (issue #200,
/// pitfall 4). The resolution order is THE resolution — admission,
/// advance and reporting all read it:
///
///   1. an EMPTY stage key — a legacy record with no stage — draws
///      from the conservative shared pool ([`LEGACY_SHARED_CAPACITY`]),
///      never bypassing limits;
///   2. a stage the live definition names takes the live limit;
///   3. a stage the live definition no longer names — a custom stage
///      from another revision — falls back to the snapshot captured
///      on the dispatch (`0` = unset, the default).
pub fn capacity_at(pipeline: Option<&StagePipeline>, row: &StepRow) -> u64 {
    if row.stage.is_empty() {
        return LEGACY_SHARED_CAPACITY;
    }
    if let Some(pipeline) = pipeline {
        if let Some(limit) = pipeline.limit_of(&row.stage) {
            return limit;
        }
    }
    if row.capacity > 0 {
        row.capacity
    } else {
        DEFAULT_STAGE_CAPACITY
    }
}

/// Stage-aware admission of `candidate` against the open rows. The
/// occupancy is counted per stage: every open row (waiting, running,
/// failed — done steps hold nothing) sharing the candidate's stage
/// key counts, whatever its step, so the per-stage limit is the
/// configuration's declared capacity (issue #200, handoff step 4).
pub fn admit_row(
    pipeline: Option<&StagePipeline>,
    rows: &[StepRow],
    candidate: &StepRow,
) -> StageAdmit {
    let open = rows
        .iter()
        .filter(|row| row.stage == candidate.stage && row.holds_capacity())
        .count() as u64;
    let limit = capacity_at(pipeline, candidate);
    if open >= limit {
        StageAdmit::Full { limit }
    } else {
        StageAdmit::Admit
    }
}

// ------------------------------------------------------------------------
// Step-scoped retry
// ------------------------------------------------------------------------

/// What one step-scoped retry did (issue #200, handoff step 3): the
/// failed step re-opened, the same dispatch's LATER stages settled,
/// the sibling steps of the same stage untouched. Every part of the
/// report is returned explicitly, so a test or board asserts the
/// scoping, not just an `Ok`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetryReport {
    /// The identity of the row the retry re-opened.
    pub reopened: String,
    /// The identities of the rows the retry settled — the failed
    /// step's later stages on the same dispatch: downstream results of
    /// an earlier failure cannot stand.
    pub settled: Vec<String>,
    /// The identities of the failed step's sibling rows (same stage,
    /// same delivery, other steps) — untouched, named for the proof.
    pub siblings: Vec<String>,
}

/// Retry `target` (a row identity) in place. The failed row resets to
/// [`RowState::Waiting`]; every LATER stage of the same dispatch is
/// settled (reported, and dropped from the ledger when `settle_later`
/// is asked); rows of the same stage with a different step — the
/// siblings — are never touched (issue #200, pitfall 3). For a custom
/// stage the live definition no longer names, the ordering is unknown:
/// only the failed step re-opens, nothing downstream is guessed at.
pub fn retry_step(
    pipeline: Option<&StagePipeline>,
    rows: &mut Vec<StepRow>,
    target: &str,
    settle_later: bool,
) -> Result<RetryReport, PipelineError> {
    let index = rows
        .iter()
        .position(|row| row.row_id() == target)
        .ok_or_else(|| PipelineError::UnknownRow(target.to_string()))?;
    let (stage, delivery) = (rows[index].stage.clone(), rows[index].delivery.clone());
    let position = pipeline.and_then(|p| p.stage_of(&stage).map(|(i, _)| i));

    let mut report = RetryReport {
        reopened: target.to_string(),
        settled: Vec::new(),
        siblings: Vec::new(),
    };
    // Classify the affected rows first, then mutate: the scoping the
    // plan returns is the scoping the apply performed.
    for (i, row) in rows.iter().enumerate() {
        if row.delivery != delivery || i == index {
            continue;
        }
        if row.stage == stage {
            report.siblings.push(row.row_id());
            continue;
        }
        // A different stage of the same dispatch: settled when it is a
        // LATER stage of the pipeline order.
        let later = match (position, pipeline.and_then(|def| def.stage_of(&row.stage))) {
            (Some(i), Some((j, _))) => j > i,
            _ => false,
        };
        if later {
            report.settled.push(row.row_id());
        }
    }
    rows[index].state = RowState::Waiting;
    if settle_later {
        let settled: std::collections::HashSet<String> = report.settled.iter().cloned().collect();
        rows.retain(|row| !settled.contains(&row.row_id()));
    }
    Ok(report)
}

// ------------------------------------------------------------------------
// Auto-advance
// ------------------------------------------------------------------------

/// Advance one dispatch through the pipeline (issue #200, proposed
/// work 1): when EVERY step of the dispatch's frontmost stage is done
/// and that stage carries `auto_advance`, rows for the next stage are
/// created — one per next-stage step, each admitted against the next
/// stage's resolved capacity. A next stage at capacity defers the
/// advance (a later call retries it); a stage without the flag parks
/// its done dispatch until an operator moves it; the last stage never
/// advances. Returns the rows created.
pub fn advance(
    pipeline: &StagePipeline,
    rows: &mut Vec<StepRow>,
    delivery: &str,
) -> Result<Vec<StepRow>, PipelineError> {
    // The frontmost stage with a row of this dispatch: where it stands.
    let Some((index, stage)) = pipeline.stages.iter().enumerate().find(|(_, stage)| {
        rows.iter()
            .any(|row| row.delivery == delivery && row.stage == stage.key)
    }) else {
        return Ok(Vec::new());
    };
    if !stage.auto_advance {
        return Ok(Vec::new()); // parked until an operator moves it
    }
    let all_done = rows
        .iter()
        .filter(|row| row.delivery == delivery && row.stage == stage.key)
        .all(|row| row.state == RowState::Done);
    if !all_done {
        return Ok(Vec::new());
    }
    let Some(next_stage) = pipeline.stages.get(index + 1) else {
        return Ok(Vec::new()); // the last stage: the dispatch is complete
    };
    let item = rows
        .iter()
        .find(|row| row.delivery == delivery)
        .map(|row| row.item.clone())
        .expect("a frontmost stage implies a row");
    let mut created = Vec::new();
    for step in next_stage.step_names() {
        let candidate = StepRow {
            item: item.clone(),
            delivery: delivery.to_string(),
            stage: next_stage.key.clone(),
            step,
            capacity: next_stage.limit(),
            state: RowState::Waiting,
        };
        // The next stage's LIVE capacity is the gate (the same
        // resolution admission runs): a full stage defers.
        if let StageAdmit::Full { .. } = admit_row(Some(pipeline), rows, &candidate) {
            break;
        }
        push_row(rows, candidate.clone())?;
        created.push(candidate);
    }
    Ok(created)
}

// ------------------------------------------------------------------------
// The migration: backfill and the reversible identity change
// ------------------------------------------------------------------------

/// One existing dispatch awaiting its stage snapshot (the migration's
/// input). `stage`/`step`/`capacity` carry what the dispatch record
/// says — an empty `stage` is a LEGACY record with no stage at all
/// (pitfall 1), `capacity == 0` means the record captured no limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyDispatch {
    /// The work item.
    pub item: ItemRef,
    /// The delivery GUID — the dispatch's identity.
    pub delivery: String,
    /// The stage key the record carried (empty = legacy, no stage).
    pub stage: String,
    /// The step the record carried (empty = the implicit step).
    pub step: String,
    /// The per-stage capacity the record captured (`0` = unset).
    pub capacity: u64,
}

/// What the backfill migration wrote (issue #200, handoff step 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct BackfillReport {
    /// Dispatch records the migration read.
    pub dispatches: usize,
    /// Rows the migration wrote onto the ledger.
    pub rows: usize,
    /// Records that drew from the conservative shared pool because
    /// their stage key was empty (pitfall 1: never a bypass).
    pub legacy_pool: usize,
}

/// Backfill stage snapshots onto existing dispatches and return their
/// rows (issue #200, handoff step 1). A record that carries a stage
/// key is stamped as it stands; a record without one is backfilled
/// key-empty — it draws from the conservative shared pool, never from
/// a bypass. Duplicate identities (a redelivery whose row is already
/// on the ledger) are skipped, not double-written; the report counts
/// the rows actually written.
pub fn backfill(dispatches: &[LegacyDispatch]) -> (Vec<StepRow>, BackfillReport) {
    let mut rows = Vec::new();
    let mut report = BackfillReport::default();
    for dispatch in dispatches {
        report.dispatches += 1;
        if dispatch.stage.is_empty() {
            report.legacy_pool += 1;
        }
        let row = StepRow {
            item: dispatch.item.clone(),
            delivery: dispatch.delivery.clone(),
            stage: dispatch.stage.clone(),
            step: if dispatch.step.is_empty() && !dispatch.stage.is_empty() {
                IMPLICIT_STEP.to_string()
            } else {
                dispatch.step.clone()
            },
            capacity: dispatch.capacity,
            state: RowState::Waiting,
        };
        if push_row(&mut rows, row).is_ok() {
            report.rows += 1;
        }
    }
    (rows, report)
}

/// A queue ledger in transition (issue #200, handoff step 2): the
/// drain holds the rows, a re-key rewrites their identity in between,
/// the restore puts them back — the reversible identity change from
/// one row per dispatch to one row per step. No row is stranded: what
/// the drain holds the restore returns, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PipelineRows {
    /// The drained rows, in ledger order.
    pub drained: Vec<StepRow>,
}

impl PipelineRows {
    /// Drain the ledger into the transition document.
    pub fn drain(rows: &[StepRow]) -> PipelineRows {
        PipelineRows {
            drained: rows.to_vec(),
        }
    }

    /// Restore the drained rows into a live ledger, order preserved.
    pub fn restore(&self) -> Vec<StepRow> {
        self.drained.clone()
    }

    /// Re-key the drained rows (issue #200, handoff step 2): a
    /// stage-less row the live pipeline's entry stage now names gets
    /// the entry stage and the step the entry stage's steps assign in
    /// order (the one implicit step when none are declared), with the
    /// snapshot stamped from the live definition. A row that already
    /// carries its stage — and every row when no pipeline exists —
    /// survives untouched. The identity of the pre-existing dispatch
    /// survives the round trip: drain → re-key → restore never drops
    /// a row.
    pub fn rekey(&self, pipeline: Option<&StagePipeline>) -> Vec<StepRow> {
        let entry_index = 0;
        self.drained
            .iter()
            .map(|row| {
                let entry = pipeline.and_then(|p| p.stages.get(entry_index));
                match (row.stage.is_empty(), entry) {
                    (true, Some(entry)) => {
                        let steps = entry.step_names();
                        // The step the row was dispatched as: the
                        // implicit step when the record carried none,
                        // otherwise the record's own step.
                        let step = if row.step.is_empty() {
                            IMPLICIT_STEP.to_string()
                        } else {
                            steps
                                .iter()
                                .find(|named| **named == row.step)
                                .cloned()
                                .unwrap_or_else(|| row.step.clone())
                        };
                        StepRow {
                            stage: entry.key.clone(),
                            step,
                            capacity: entry.limit(),
                            ..row.clone()
                        }
                    }
                    _ => row.clone(),
                }
            })
            .collect()
    }
}

/// Expand one legacy record (ONE row per dispatch — the pre-pipeline
/// identity) onto the one-per-step identity for the stage it sits on:
/// a stage with parallel steps becomes one row per step — siblings
/// distinct; a single-step stage becomes the one implicit row (issue
/// #200, handoff step 2). `steps` empty means the implicit step.
pub fn expand_legacy(legacy: &LegacyDispatch, steps: &[String]) -> Vec<StepRow> {
    let steps = if steps.is_empty() {
        vec![IMPLICIT_STEP.to_string()]
    } else {
        steps.to_vec()
    };
    steps
        .into_iter()
        .map(|step| StepRow {
            item: legacy.item.clone(),
            delivery: legacy.delivery.clone(),
            stage: legacy.stage.clone(),
            step,
            capacity: legacy.capacity,
            state: RowState::Waiting,
        })
        .collect()
}

// ------------------------------------------------------------------------
// Stage removal
// ------------------------------------------------------------------------

/// One board placement (issue #200, pitfall 8): where the board shows
/// an item. A display-only placement is the board's own presentation
/// of the stage — a removal CLEARS it (a dangling reference after the
/// stage is gone is exactly pitfall 8); a `manual` placement is an
/// explicit operator move, whose record a removal PRESERVES.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagePlacement {
    /// The work item the placement shows.
    pub item: ItemRef,
    /// The delivery GUID of the dispatch it rides, when it does.
    pub delivery: String,
    /// The stage key the placement sits on.
    pub stage: String,
    /// Whether the placement is display-only (the board's rendering).
    pub display_only: bool,
    /// Whether the placement is an explicit operator move.
    pub manual: bool,
}

/// The transactional removal plan of one stage (issue #200, handoff
/// steps 6-7, pitfalls 6-8): everything a removal will do, computed
/// BEFORE anything moves and applied atomically by [`apply_removal`],
/// so the removal can be reviewed and never half-fires.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StageRemovalPlan {
    /// The stage the plan removes.
    pub stage: String,
    /// Queued step rows on the stage, CANCELLED by the removal (their
    /// identities, so no queued step row is orphaned — pitfall 7).
    pub cancelled_rows: Vec<String>,
    /// Automations bound to the stage, DELETED by the removal (their
    /// names — the automations must stop firing — pitfall 7).
    pub deleted_automations: Vec<String>,
    /// EXPLICIT manual moves onto the stage — preserved verbatim, the
    /// removal never wipes them (pitfall 7).
    pub preserved_manual_moves: Vec<String>,
    /// Display-only placements that referenced the stage — CLEARED
    /// (pitfall 8: never left dangling).
    pub cleared_placements: Vec<String>,
}

/// Compute the stage removal plan: queued rows on the stage are
/// cancelled, automations bound to the stage (names beside their bound
/// stage key) are deleted, manual moves are preserved, display-only
/// placements are cleared — computed before anything moves. Fails
/// ([`PipelineError::UnknownStage`]) when the stage is not in the
/// pipeline: a removal is a definition edit against a real stage,
/// never a guess.
pub fn remove_stage_plan(
    pipeline: &StagePipeline,
    stage: &str,
    rows: &[StepRow],
    stage_automations: &[(String, String)],
    placements: &[StagePlacement],
) -> Result<StageRemovalPlan, PipelineError> {
    pipeline
        .stage_of(stage)
        .ok_or_else(|| PipelineError::UnknownStage(stage.to_string()))?;
    let mut plan = StageRemovalPlan {
        stage: stage.to_string(),
        cancelled_rows: Vec::new(),
        deleted_automations: Vec::new(),
        preserved_manual_moves: Vec::new(),
        cleared_placements: Vec::new(),
    };
    for row in rows {
        if row.stage == stage {
            plan.cancelled_rows.push(row.row_id());
        }
    }
    for (name, bound) in stage_automations {
        if bound == stage {
            plan.deleted_automations.push(name.clone());
        }
    }
    for placement in placements {
        if placement.stage != stage {
            continue;
        }
        let named = format!("{}@{}", placement.item, placement.delivery);
        if placement.manual {
            plan.preserved_manual_moves.push(named);
        } else if placement.display_only {
            plan.cleared_placements.push(named);
        }
    }
    Ok(plan)
}

/// The transactional half: apply the plan to the ledger — every
/// planned row leaves the ledger (the cancelled identities are the
/// record of what was cancelled); everything else stays in place.
/// Returns the rows cancelled.
pub fn apply_removal(rows: &mut Vec<StepRow>, plan: &StageRemovalPlan) -> usize {
    let cancelled: std::collections::HashSet<String> =
        plan.cancelled_rows.iter().cloned().collect();
    let before = rows.len();
    rows.retain(|row| !cancelled.contains(&row.row_id()));
    before - rows.len()
}

// ------------------------------------------------------------------------
// The parent / child run locks — fail fast, retry the conflict
// ------------------------------------------------------------------------

/// The bounded attempts a dual-lock acquisition takes before it
/// reports the contention (pitfall 6): fail fast, retry the conflict,
/// NEVER block while holding one lock and waiting for the other.
pub const LOCK_ATTEMPTS: u32 = 8;

/// The two guards, both held: the caller got the pair or nothing.
#[derive(Debug)]
pub struct HeldLocks<'a> {
    /// The first lock's guard (the parent run lock).
    pub parent: MutexGuard<'a, ()>,
    /// The second lock's guard (the child run lock).
    pub child: MutexGuard<'a, ()>,
}

/// Fail-fast, retriable acquisition of the parent and the child run
/// lock (issue #200, handoff step 6, pitfall 6). Each attempt takes
/// `try_lock` — never blocks — and on contention DROPS whatever it
/// holds before the next round, so a contender pair whose orders
/// differ resolves instead of deadlocking: no thread ever waits while
/// holding. After [`LOCK_ATTEMPTS`] failed rounds the conflict is
/// reported ([`PipelineError::LockContention`]) for the caller to
/// retry later — bounded, never blocking forever.
pub fn acquire_both<'a>(
    parent: &'a Mutex<()>,
    child: &'a Mutex<()>,
) -> Result<HeldLocks<'a>, PipelineError> {
    for _ in 0..LOCK_ATTEMPTS {
        let Ok(parent_guard) = parent.try_lock() else {
            std::thread::yield_now();
            continue;
        };
        match child.try_lock() {
            Ok(child_guard) => {
                return Ok(HeldLocks {
                    parent: parent_guard,
                    child: child_guard,
                });
            }
            Err(_) => {
                // The parent guard drops here: never wait while
                // holding one half of the pair.
                drop(parent_guard);
                std::thread::yield_now();
            }
        }
    }
    Err(PipelineError::LockContention {
        attempts: LOCK_ATTEMPTS,
    })
}

// ------------------------------------------------------------------------
// The stage-editing feature flag (pitfall 5)
// ------------------------------------------------------------------------

/// The `[pipeline]` table of the line definition file (issue #200):
/// the declared stages and the stage-editing feature flag. Absent in
/// the file means every field default — `stages` empty (the flat
/// queue, exactly the pre-#200 behavior) and `stage_editing` off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineConfig {
    /// The declared stages, in file order.
    #[serde(default)]
    pub stages: Vec<StageDef>,
    /// Whether stage editing (the operator's removal, rename and add
    /// surface) is switched on. Absent means FALSE — the surface is
    /// incomplete until the flag is flipped deliberately (pitfall 5:
    /// half-finished stage editing reaches no operator).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stage_editing: bool,
}

impl PipelineConfig {
    /// Whether the table is every default (the flat queue, editing
    /// off) — the factory's `skip_serializing_if`.
    pub fn is_default(&self) -> bool {
        self.stages.is_empty() && !self.stage_editing
    }

    /// The validated pipeline model, the one the queue, admission and
    /// removal read. `Err` carries the validation errors verbatim.
    pub fn pipeline(&self) -> Result<StagePipeline, Vec<String>> {
        StagePipeline::from_defs(self.stages.clone())
    }
}

/// Why a stage edit was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditError {
    /// The stage edit ran while the feature flag was off (pitfall 5).
    FeatureDisabled,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditError::FeatureDisabled => {
                write!(f, "stage editing is feature-flagged off")
            }
        }
    }
}

impl std::error::Error for EditError {}

/// The stage-mutation surface (issue #200, handoff step 5, pitfall 5):
/// an editor EXISTS only while the flag is on. Every stage mutation
/// goes through one of its methods, and no way reaches the methods
/// without `StageEditor::open(flag)` succeeding — the
/// half-finished editing surface stays unreachable behind a flag
/// that is off, and the refusal is a named error, not a silent pass.
#[derive(Debug, Clone, Copy)]
pub struct StageEditor {
    // No fields: existence itself is the proof the flag was on when
    // the editor was minted. Private, so no editor can be forged.
    _private: (),
}

impl StageEditor {
    /// Open an editing session when — and only when — the flag is on.
    pub fn open(config: &PipelineConfig) -> Result<StageEditor, EditError> {
        if !config.stage_editing {
            return Err(EditError::FeatureDisabled);
        }
        Ok(StageEditor { _private: () })
    }

    /// Remove one stage from the pipeline (issue #200, handoff steps
    /// 6-7): the removal is planned from the CURRENT ledger state
    /// (rows, automations, placements) and the plan is returned — the
    /// caller applies it transactionally and edits `pipeline` when the
    /// plan commits. The plan, not the edit: a removal is reviewable.
    pub fn remove_stage_plan(
        &self,
        pipeline: &StagePipeline,
        stage: &str,
        rows: &[StepRow],
        stage_automations: &[(String, String)],
        placements: &[StagePlacement],
    ) -> Result<StageRemovalPlan, PipelineError> {
        remove_stage_plan(pipeline, stage, rows, stage_automations, placements)
    }

    /// Add one stage at the end of the pipeline. The hard maximum and
    /// the key rules apply to the edit as to the initial file.
    pub fn add_stage(
        &self,
        pipeline: &mut StagePipeline,
        stage: StageDef,
    ) -> Result<(), PipelineError> {
        if pipeline.stages.len() + 1 > MAX_STAGES {
            return Err(PipelineError::InvalidStage(format!(
                "{} stages after the edit, more than the hard maximum of {MAX_STAGES}",
                pipeline.stages.len() + 1
            )));
        }
        let mut stages = pipeline.stages.clone();
        stages.push(stage);
        if let Some(error) = validate_stage_defs(&stages).into_iter().next() {
            return Err(PipelineError::InvalidStage(error));
        }
        pipeline.stages = stages;
        Ok(())
    }

    /// Rename one stage; the key rules (slug, uniqueness) apply.
    pub fn rename_stage(
        &self,
        pipeline: &mut StagePipeline,
        stage: &str,
        new_key: &str,
    ) -> Result<(), PipelineError> {
        if pipeline.stage_of(stage).is_none() {
            return Err(PipelineError::UnknownStage(stage.to_string()));
        }
        if !valid_key(new_key) {
            return Err(PipelineError::InvalidStage(format!(
                "the key {new_key:?} is not a lowercase slug (a-z0-9._-)"
            )));
        }
        let mut stages = pipeline.stages.clone();
        for def in &mut stages {
            if def.key == stage {
                def.key = new_key.to_string();
            }
        }
        if !validate_stage_defs(&stages).is_empty() {
            return Err(PipelineError::InvalidStage(format!(
                "the key {new_key:?} is declared twice"
            )));
        }
        pipeline.stages = stages;
        Ok(())
    }

    /// Rename one stage AND plan the migration of the in-flight queue
    /// rows (issue #196, pitfall 3): the definition-side edit of
    /// [`StageEditor::rename_stage`] plus the row rebinds the rename
    /// moves, planned from the CURRENT ledger state the way a removal
    /// is. Rows on a stage-key neither the renamed stage nor the new
    /// pipeline name strand — the plan refuses before any write, with
    /// the dry-run diff naming them, so a rename can never leave a task
    /// parked on a key that no longer exists. The caller applies the
    /// plan with [`apply_stage_rename`] and keeps the edited pipeline
    /// on the same commit.
    pub fn rename_stage_with_migration(
        &self,
        pipeline: &mut StagePipeline,
        stage: &str,
        new_key: &str,
        rows: &[StepRow],
    ) -> Result<StageRenamePlan, PipelineError> {
        // The definition-side edit first (the same rules a bare rename
        // answers to), then the plan reads the EDITED pipeline — the
        // stage the rows must land on is the renamed key.
        self.rename_stage(pipeline, stage, new_key)?;
        match plan_stage_rename(pipeline, stage, new_key, rows) {
            Ok(plan) => Ok(plan),
            Err(error) => {
                // The pipeline edit did not commit when the migration
                // refuses: rename back, leaving the definition exactly
                // as it was — an aborted plan aborts whole.
                let _ = self.rename_stage(pipeline, new_key, stage);
                Err(error)
            }
        }
    }
}

/// The rebinds one stage rename performs (issue #196, pitfall 3): the
/// in-flight rows (waiting, running or failed — a done row is history,
/// its key is the record) that move from the old key to the new one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StageRenamePlan {
    /// The stage key that existed when the rename was planned.
    pub from: String,
    /// The key the rows land on (the new pipeline's spelling).
    pub to: String,
    /// The in-flight rows the rename moves: (item, delivery, step) —
    /// the dry-run's own list, applied wholesale by
    /// [`apply_stage_rename`].
    pub rebindings: Vec<(ItemRef, String, String)>,
}

/// Plan the migration of the in-flight rows across a stage rename
/// (issue #196, pitfall 3): every row either sits on the renamed key
/// (it rebinds to `to`), sits on a key the new pipeline still names
/// (it stays), or is a legacy pre-pipeline row (the shared pool, no
/// stage name to strand). A row on a key none of those cover is
/// STRANDED — the abort names it, so the apply never runs with a task
/// parked on a stage name that no longer exists.
pub fn plan_stage_rename(
    new_pipeline: &StagePipeline,
    from: &str,
    to: &str,
    rows: &[StepRow],
) -> Result<StageRenamePlan, PipelineError> {
    // The plan's contract with the definition: the destination names,
    // the source does not (the edit already happened or is about to).
    if new_pipeline.stage_of(to).is_none() {
        return Err(PipelineError::InvalidStage(format!(
            "the rename lands on {to:?}, which the new pipeline does not name"
        )));
    }
    if new_pipeline.stage_of(from).is_some() {
        return Err(PipelineError::InvalidStage(format!(
            "the renamed key {from:?} is still declared — a rename moves it away"
        )));
    }
    let mut rebindings = Vec::new();
    for row in rows {
        if row.stage == from && row.holds_capacity() {
            rebindings.push((row.item.clone(), row.delivery.clone(), row.step.clone()));
        }
        // A done row on `from` keeps its historical key: the record of
        // where a finished step ran is data, not routing.
        // A stranded check: an open row on a stage neither `from` nor
        // the new pipeline names (and not a legacy row) would go
        // unmapped — the abort names it and the caller stops.
        let unmapped = row.holds_capacity()
            && !row.stage.is_empty()
            && row.stage != from
            && new_pipeline.stage_of(&row.stage).is_none();
        if unmapped {
            return Err(PipelineError::InvalidStage(format!(
                "the stage rename would strand {} row ({} on stage {:?}): it names a stage the \
                 new pipeline does not declare and the rename does not move — add it to the \
                 new definition or rename it too, then re-plan",
                if matches!(row.state, RowState::Running) {
                    "a building"
                } else {
                    "an in-flight"
                },
                row.item,
                row.stage
            )));
        }
    }
    Ok(StageRenamePlan {
        from: from.to_string(),
        to: to.to_string(),
        rebindings,
    })
}

/// Apply a rename plan to the row ledger: every in-flight row on the
/// renamed key moves to the destination (the row identity changes with
/// it — the caller re-indexes the rows through the one-per-step row
/// id). Returns the count moved. Done rows keep their historical key.
pub fn apply_stage_rename(rows: &mut [StepRow], plan: &StageRenamePlan) -> usize {
    let mut moved = 0;
    for row in rows.iter_mut() {
        if row.stage == plan.from && row.holds_capacity() {
            row.stage = plan.to.clone();
            moved += 1;
        }
    }
    moved
}
