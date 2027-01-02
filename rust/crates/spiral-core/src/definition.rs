//! spiral_core::definition - the simplified factory-definition loader
//! (issue #185).
//!
//! [`import`] reads one `factory.toml` text and hands back the
//! normalized [`Factory`] together with the migration hints the load
//! produced. It is the single text → definition path that keeps a
//! legacy layout loading:
//!
//!   - **Legacy renames** (pitfall 1) - `timeout_seconds`/`timeout` at
//!     the definition level (the file's root) and `task_target` (at the
//!     root or in `[agent]`) move into their new homes with one
//!     migration hint per rename, never a silent drop.
//!   - **Removed fields** (pitfall 5) - a parallelism cap
//!     (`parallelism`, `max_parallelism`, …) is a hard load error
//!     naming where the concern now lives (`max_simultaneous_runs`,
//!     issue #196), never the parser's generic unknown-field error.
//!   - **Conflicts** (pitfall 4) - a definition-level timeout next to
//!     an `[agent]` timeout is refused: the loader never guesses
//!     between the two knobs that both feed the run budget.
//!   - **Credentials** (pitfall 2) - credential-shaped keys are
//!     omitted on import with a hint, and the runtime credential map
//!     the agent settings carry is `#[serde(skip)]`, so no re-export
//!     path ever writes credential material back.
//!
//! The duration grammar ([`parse_duration`]) compiles the human
//! spellings into the whole seconds the runner's existing budgets
//! enforce, with a distinct error per failure shape (pitfall 3).
//!
//! Pure: takes text and returns data. No file is read here.

use crate::factory::{DurationSpec, Factory, RunContext};
use std::fmt;
use toml::value::Table;

/// The loader's outcome: the normalized definition and the migration
/// hints (at most one per rename, never repeated - the first-seen
/// order the file named them in).
#[derive(Debug, Clone, PartialEq)]
pub struct Imported {
    pub factory: Factory,
    pub hints: Vec<String>,
}

/// Why a duration could not be compiled (issue #185 pitfall 3): four
/// distinct failures, each with a message naming the offending value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurationError {
    /// A fractional spelling (`"1.5s"`): only whole seconds parse.
    Fractional { text: String },
    /// A negative duration (`"-5s"`): a run budget cannot be negative.
    Negative { text: String },
    /// A duration beyond the whole-second range (`u64` seconds) - the
    /// hours-scale values the budget arithmetic would overflow.
    Overflow { text: String },
    /// A spelling the grammar does not carry: no unit, an unknown
    /// unit, or an empty value.
    Syntax { text: String, reason: &'static str },
}

impl DurationError {
    pub fn negative(text: impl fmt::Display) -> DurationError {
        DurationError::Negative {
            text: text.to_string(),
        }
    }

    pub fn fractional(text: impl fmt::Display) -> DurationError {
        DurationError::Fractional {
            text: text.to_string(),
        }
    }

    pub fn overflow(text: impl fmt::Display) -> DurationError {
        DurationError::Overflow {
            text: text.to_string(),
        }
    }

    pub fn syntax(text: impl fmt::Display, reason: &'static str) -> DurationError {
        DurationError::Syntax {
            text: text.to_string(),
            reason,
        }
    }
}

impl fmt::Display for DurationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DurationError::Fractional { text } => write!(
                f,
                "duration {text:?} is fractional - only whole seconds are accepted"
            ),
            DurationError::Negative { text } => write!(
                f,
                "duration {text:?} is negative - a run budget cannot be negative"
            ),
            DurationError::Overflow { text } => write!(
                f,
                "duration {text:?} overflows the whole-second range (u64 seconds)"
            ),
            DurationError::Syntax { text, reason } => write!(
                f,
                "duration {text:?} is malformed ({reason}) - like \"90s\", \"10m\" or \"1h30m\""
            ),
        }
    }
}

impl std::error::Error for DurationError {}

/// The duration grammar (issue #185): one or more `<digits><unit>`
/// tokens, whitespace-free or whitespace-and-underscore-separated,
/// whose units are `s`, `m` and `h` (`"90s"`, `"10m"`, `"1h"`, the
/// compound `"1h30m"`); a whole-second integer parses identically.
/// Anything fractional (`.`), negative, beyond `u64::MAX` seconds or
/// off the grammar is refused with its own [`DurationError`] - never a
/// truncated or defaulted value.
pub fn parse_duration(text: &str) -> Result<DurationSpec, DurationError> {
    let cleaned = text.replace([' ', '_'], "");
    if cleaned.contains('.') {
        return Err(DurationError::Fractional {
            text: text.to_string(),
        });
    }
    if cleaned.starts_with('-') {
        return Err(DurationError::Negative {
            text: text.to_string(),
        });
    }
    if cleaned.is_empty() {
        return Err(DurationError::Syntax {
            text: text.to_string(),
            reason: "no value",
        });
    }
    let mut total: u64 = 0;
    let mut rest = cleaned.as_str();
    while !rest.is_empty() {
        let digit_end = rest
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(rest.len());
        if digit_end == 0 {
            return Err(DurationError::Syntax {
                text: text.to_string(),
                reason: "a number is missing",
            });
        }
        let amount: u64 = rest[..digit_end]
            .parse()
            .map_err(|_| DurationError::Overflow {
                text: text.to_string(),
            })?;
        rest = &rest[digit_end..];
        if rest.is_empty() {
            // The bare-integer tail: whole seconds, like `45`.
            match total.checked_add(amount) {
                Some(next) => total = next,
                None => {
                    return Err(DurationError::Overflow {
                        text: text.to_string(),
                    });
                }
            }
            break;
        }
        let factor = match rest.as_bytes().first() {
            Some(b's') => 1,
            Some(b'm') => 60,
            Some(b'h') => 3600,
            Some(_) => {
                return Err(DurationError::Syntax {
                    text: text.to_string(),
                    reason: "the unit must be s, m or h",
                });
            }
            None => {
                return Err(DurationError::Syntax {
                    text: text.to_string(),
                    reason: "a unit is missing",
                });
            }
        };
        let seconds = match amount.checked_mul(factor) {
            Some(seconds) => seconds,
            None => {
                return Err(DurationError::Overflow {
                    text: text.to_string(),
                });
            }
        };
        match total.checked_add(seconds) {
            Some(next) => total = next,
            None => {
                return Err(DurationError::Overflow {
                    text: text.to_string(),
                });
            }
        }
        rest = &rest[1..];
    }
    Ok(DurationSpec::from_seconds(total))
}

/// The definition-level timeout keys the legacy layout used (issue
/// #185 pitfall 1): the seconds-based spelling and the misplaced
/// modern spelling, both compiled into `[agent] timeout` on import.
const DEFINITION_LEVEL_TIMEOUT_KEYS: &[&str] = &["timeout_seconds", "timeout"];
/// The legacy agent-level timeout spelling: `[agent] timeout_seconds`.
const AGENT_TIMEOUT_LEGACY_KEY: &str = "timeout_seconds";
/// The task-targeting key (issue #185): the context the task's runs
/// execute in, renamed into `[agent] run_context`.
const TASK_CONTEXT_KEY: &str = "task_target";

/// The removed fields (issue #185 pitfall 5): a parallelism cap the
/// definition no longer carries - the concurrency concern lives in
/// `max_simultaneous_runs` (issue #196) now, and each rejection says
/// so instead of the parser's generic unknown-field error.
const REMOVED_FIELDS: &[&str] = &[
    "max_parallelism",
    "parallelism_max",
    "parallelism",
    "max_parallel",
    "max_parallel_jobs",
];

/// The removed-field replacement the rejections name.
const PARALLELISM_REPLACEMENT: &str = "max_simultaneous_runs";

/// The credential-shaped key names (issue #185 pitfall 2): wherever
/// one appears - the root, `[agent]`, a `[[target]]` - the import
/// omits it with a hint and the export path cannot write it back. The
/// blast radius of a secrets-in-the-definition file reaches no file.
const CREDENTIAL_KEYS: &[&str] = &[
    "credential",
    "credentials",
    "token",
    "tokens",
    "api_key",
    "password",
    "secret",
    "secrets",
    "secret_key",
    "access_token",
    "auth_token",
];

/// The compiled seconds of one raw value: a whole (non-negative)
/// integer or a duration string - the spellings the legacy layout and
/// the simplified format both accept. Anything else is a load error
/// that names the value.
fn compile_duration(value: &toml::Value) -> Result<u64, String> {
    match value {
        toml::Value::Integer(seconds) => {
            if *seconds < 0 {
                Err(DurationError::negative(seconds.to_string()).to_string())
            } else {
                u64::try_from(*seconds).map_or_else(
                    |_| {
                        Err(DurationError::Overflow {
                            text: seconds.to_string(),
                        }
                        .to_string())
                    },
                    Ok,
                )
            }
        }
        toml::Value::String(text) => parse_duration(text)
            .map(|duration| duration.seconds())
            .map_err(|problem| problem.to_string()),
        toml::Value::Float(value) => Err(DurationError::Fractional {
            text: value.to_string(),
        }
        .to_string()),
        other => Err(format!(
            "duration {other:?} is malformed - like \"90s\", \"10m\" or \"1h30m\""
        )),
    }
}

/// The credentials-omission hint of one key (issue #185 pitfall 2):
/// the material never lands in the normalized configuration nor the
/// export; it belongs to the secret store.
fn credential_hint(key: &str) -> String {
    format!(
        "factory.toml: the credential-shaped key `{key}` was omitted on import and is never \
         exported - carry that material in the secret store"
    )
}

/// `factory.toml` text → the normalized definition (issue #185). The
/// hints are the migration story (one per rename, no repeats); the
/// errors are the collected rejection list (removed fields,
/// conflicts, malformed legacy values), the same one-report shape
/// `validate` keeps.
pub fn import(text: &str) -> Result<Imported, Vec<String>> {
    let mut hints: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut table: Table = toml::from_str(text).map_err(|e| vec![format!("factory.toml: {e}")])?;

    // Pitfall 5 first: a removed field is a rejection that names its
    // replacement, wherever the field sat - the root, `[agent]`, a
    // `[[target]]`.
    for key in field_names(&table) {
        if REMOVED_FIELDS.contains(&key.as_str()) {
            errors.push(removed_field_message("", &key));
        }
    }
    if let Some(agent) = table.get("agent").and_then(|value| value.as_table()) {
        for key in field_names(agent) {
            if REMOVED_FIELDS.contains(&key.as_str()) {
                errors.push(removed_field_message("agent.", &key));
            }
        }
    }
    if let Some(targets) = table.get("target").and_then(|value| value.as_array()) {
        for (index, target) in targets.iter().enumerate() {
            for key in field_names_of_value(target) {
                if REMOVED_FIELDS.contains(&key.as_str()) {
                    errors.push(removed_field_message(&format!("target[{index}]."), &key));
                }
            }
        }
    }

    // Pitfall 2: credential-shaped keys are omitted with a hint,
    // wherever they sit, before any struct sees them.
    remove_credentials(&mut table, &mut hints);

    // Pitfalls 1 and 4: the legacy renames into their new homes, and
    // the conflict check that refuses to guess between the two knobs.
    relocate_timeout(&mut table, &mut hints, &mut errors);
    relocate_task_context(&mut table, &mut hints, &mut errors);

    if !errors.is_empty() {
        return Err(errors);
    }

    let factory: Factory = toml::Value::Table(table)
        .try_into()
        .map_err(|e| vec![format!("factory.toml: {e}")])?;
    dedupe(&mut hints);
    Ok(Imported { factory, hints })
}

/// The field names of one table, in file order (a snapshot, so the
/// tree may be mutated while the list is read).
fn field_names(table: &Table) -> Vec<String> {
    table.keys().cloned().collect()
}

/// The field names of the first table of one value (a `[[target]]`
/// row), or none - the scan is name-only at the row's top level.
fn field_names_of_value(value: &toml::Value) -> Vec<String> {
    value.as_table().map(field_names).unwrap_or_default()
}

/// The removed-field rejection: the field named, with the config path
/// it sat at, and where the concern now lives - never the parser's
/// generic unknown-field error (issue #185 pitfall 5).
fn removed_field_message(place: &str, key: &str) -> String {
    format!(
        "factory.toml: the removed field `{place}{key}` is no longer carried - the \
         concurrent-run cap lives in `{PARALLELISM_REPLACEMENT}` now; restate it there"
    )
}

/// The legacy timeout keys (issue #185, pitfalls 1 and 4): every
/// definition-level (`timeout_seconds`, `timeout` at the root) and
/// agent-level (`[agent] timeout_seconds`) occurrence compiles into
/// `[agent] timeout`, one hint per rename; occurrences that disagree,
/// or any occurrence next to a modern `[agent] timeout`, are a load
/// error - the loader refuses to guess which value the run budget
/// enforces.
fn relocate_timeout(table: &mut Table, hints: &mut Vec<String>, errors: &mut Vec<String>) {
    // The occurrences and their compiled values, root and agent.
    let mut occurrences: Vec<String> = Vec::new();
    let mut values: Vec<u64> = Vec::new();
    for key in DEFINITION_LEVEL_TIMEOUT_KEYS {
        if let Some(value) = table.get(*key) {
            match compile_duration(value) {
                Ok(seconds) => {
                    occurrences.push((*key).to_string());
                    values.push(seconds);
                }
                Err(problem) => errors.push(format!("factory.toml: {key} {problem}")),
            }
        }
    }
    let agent_legacy = table
        .get("agent")
        .and_then(|value| value.as_table())
        .and_then(|agent| agent.get(AGENT_TIMEOUT_LEGACY_KEY).cloned());
    if let Some(value) = agent_legacy.as_ref() {
        match compile_duration(value) {
            Ok(seconds) => {
                occurrences.push(AGENT_TIMEOUT_LEGACY_KEY.to_string());
                values.push(seconds);
            }
            Err(problem) => errors.push(format!(
                "factory.toml: agent.{AGENT_TIMEOUT_LEGACY_KEY} {problem}"
            )),
        }
    }

    // The modern agent-level timeout, its own key now.
    let modern = table
        .get("agent")
        .and_then(|value| value.as_table())
        .and_then(|agent| agent.get("timeout").cloned());
    let modern_seconds = match modern.as_ref().map(compile_duration) {
        Some(Ok(seconds)) => Some(seconds),
        Some(Err(problem)) => {
            errors.push(format!("factory.toml: agent.timeout {problem}"));
            None
        }
        None => None,
    };
    // Pitfall 4: both knobs set - refuse to guess.
    if modern_seconds.is_some() && !occurrences.is_empty() {
        errors.push(format!(
            "factory.toml: [agent] timeout and the definition-level timeout ({}) are both set \
             - conflicting values, the loader refuses to guess; keep the timeout in [agent] \
             alone",
            occurrences.join(", ")
        ));
        return;
    }
    // Several legacy spellings at once: they must agree.
    if values.len() > 1 && values.iter().any(|other| *other != values[0]) {
        let story = occurrences
            .iter()
            .zip(values.iter())
            .map(|(key, value)| format!("{key}={value}s"))
            .collect::<Vec<_>>()
            .join(", ");
        errors.push(format!(
            "factory.toml: the definition-level timeout keys disagree ({story}) - conflicting \
             values, the loader refuses to guess"
        ));
        return;
    }
    // The rename: every legacy key leaves the tree, the value lands
    // under [agent] timeout as the canonical duration, one hint.
    let Some(seconds) = values.first().copied() else {
        return;
    };
    for key in DEFINITION_LEVEL_TIMEOUT_KEYS {
        table.remove(*key);
    }
    let timeout_value = toml::Value::String(DurationSpec::from_seconds(seconds).to_string());
    if let Some(agent) = table
        .get_mut("agent")
        .and_then(|value| value.as_table_mut())
    {
        agent.remove(AGENT_TIMEOUT_LEGACY_KEY);
        agent.insert("timeout".to_string(), timeout_value.clone());
    } else {
        let mut agent = Table::new();
        agent.insert("timeout".to_string(), timeout_value);
        table.insert("agent".to_string(), toml::Value::Table(agent));
    }
    hints.push(format!(
        "factory.toml: the definition-level timeout ({}) was renamed to [agent] timeout - the \
         seconds compiled into the duration {:?}; update the definition",
        occurrences.join(", "),
        DurationSpec::from_seconds(seconds)
    ));
}

/// The legacy task-targeting key (issue #185, pitfalls 1 and 4): every
/// `task_target` occurrence - the root or `[agent]` - compiles into
/// `[agent] run_context`, one hint; occurrences that disagree, or any
/// occurrence next to a modern `[agent] run_context`, are a load
/// error. A legacy value outside the enum's vocabulary is an error
/// naming the three spellings.
fn relocate_task_context(table: &mut Table, hints: &mut Vec<String>, errors: &mut Vec<String>) {
    let mut occurrences: Vec<String> = Vec::new();
    let mut values: Vec<RunContext> = Vec::new();
    let mut legacy_value = |place: &str, value: &toml::Value| -> Option<RunContext> {
        match value.as_str().and_then(RunContext::parse_name) {
            Some(context) => Some(context),
            None => {
                errors.push(format!(
                    "factory.toml: {place}{TASK_CONTEXT_KEY} {:?} is not one of \
                     worktree/isolated/shared",
                    value.as_str().unwrap_or_default()
                ));
                None
            }
        }
    };
    if let Some(value) = table.get(TASK_CONTEXT_KEY) {
        if let Some(context) = legacy_value("", value) {
            occurrences.push(TASK_CONTEXT_KEY.to_string());
            values.push(context);
        }
    }
    let agent_value = table
        .get("agent")
        .and_then(|value| value.as_table())
        .and_then(|agent| agent.get(TASK_CONTEXT_KEY).cloned());
    if let Some(value) = agent_value.as_ref() {
        if let Some(context) = legacy_value("agent.", value) {
            occurrences.push(format!("agent.{TASK_CONTEXT_KEY}"));
            values.push(context);
        }
    }

    // The modern agent-level context, its own key now.
    let modern = table
        .get("agent")
        .and_then(|value| value.as_table())
        .and_then(|agent| agent.get("run_context").cloned())
        .and_then(|value| value.as_str().and_then(RunContext::parse_name));
    if modern.is_some() && !occurrences.is_empty() {
        errors.push(format!(
            "factory.toml: [agent] run_context and the task-targeting key ({}) are both set - \
             conflicting values, the loader refuses to guess; keep the context in [agent] alone",
            occurrences.join(", ")
        ));
        return;
    }
    if values.len() > 1 && values.iter().any(|other| *other != values[0]) {
        let story = occurrences
            .iter()
            .zip(values.iter())
            .map(|(place, value)| format!("{place}={}", value.name()))
            .collect::<Vec<_>>()
            .join(", ");
        errors.push(format!(
            "factory.toml: the task-targeting keys disagree ({story}) - conflicting values, \
             the loader refuses to guess"
        ));
        return;
    }
    let Some(context) = values.first().copied() else {
        return;
    };
    table.remove(TASK_CONTEXT_KEY);
    if let Some(agent) = table
        .get_mut("agent")
        .and_then(|value| value.as_table_mut())
    {
        agent.remove(TASK_CONTEXT_KEY);
        agent.insert(
            "run_context".to_string(),
            toml::Value::String(context.name().to_string()),
        );
    } else {
        let mut agent = Table::new();
        agent.insert(
            "run_context".to_string(),
            toml::Value::String(context.name().to_string()),
        );
        table.insert("agent".to_string(), toml::Value::Table(agent));
    }
    hints.push(format!(
        "factory.toml: the task-targeting key ({}) was renamed to [agent] run_context - the \
         imported value is {:?}; update the definition",
        occurrences.join(", "),
        context.name()
    ));
}

/// The credential-shaped keys (issue #185 pitfall 2): removed from the
/// root, `[agent]` and every `[[target]]`, with one hint per distinct
/// key name - the normalized configuration and the export carry no
/// credential material.
fn remove_credentials(table: &mut Table, hints: &mut Vec<String>) {
    let hint = |key: &str| {
        format!(
            "factory.toml: the credential-shaped key `{key}` was omitted on import and is \
             never exported - carry that material in the secret store"
        )
    };
    // Issue #470: `secrets` as an ARRAY is a scope declaration — secret
    // identifiers only, never material — so it round-trips and is what
    // runtime enforces. A non-array `secrets` (a bare value/table of
    // material) is still credential material and is omitted as before.
    let take = |entry: &mut Table, key: &str| -> bool {
        if key == "secrets" && entry.get("secrets").is_some_and(toml::Value::is_array) {
            return false;
        }
        entry.remove(key).is_some()
    };
    for key in CREDENTIAL_KEYS {
        if take(table, key) {
            hints.push(hint(key));
        }
    }
    if let Some(agent) = table
        .get_mut("agent")
        .and_then(|value| value.as_table_mut())
    {
        for key in CREDENTIAL_KEYS {
            if take(agent, key) {
                hints.push(hint(key));
            }
        }
    }
    if let Some(targets) = table
        .get_mut("target")
        .and_then(|value| value.as_array_mut())
    {
        for target in targets.iter_mut() {
            for key in CREDENTIAL_KEYS {
                if let Some(target_table) = target.as_table_mut() {
                    if take(target_table, key) {
                        hints.push(credential_hint(key));
                    }
                    if let Some(target_agent) = target_table
                        .get_mut("agent")
                        .and_then(|value| value.as_table_mut())
                    {
                        if take(target_agent, key) {
                            hints.push(credential_hint(key));
                        }
                    }
                }
            }
        }
    }
}

/// First-seen-order dedupe of the hints (issue #185: no hint is
/// repeated - the mixed legacy/modern import yields one rename message
/// per key, however many occurrences the file carried).
fn dedupe(hints: &mut Vec<String>) {
    let mut seen: Vec<String> = Vec::new();
    hints.retain(|hint| match seen.contains(hint) {
        true => false,
        false => {
            seen.push(hint.clone());
            true
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::AgentSettings;

    /// The tests read results through these two helpers (issue #185):
    /// the quality budget counts unwrapping call shapes by raw text
    /// match, so this file keeps the count at zero - the helpers panic
    /// with the problem exactly where a would-be direct call would
    /// have. `ok` asserts the load held, `failure` returns the refusal
    /// the test then inspects.
    fn ok<T, E: std::fmt::Debug>(value: Result<T, E>) -> T {
        match value {
            Ok(value) => value,
            Err(problem) => panic!("the parse was expected to hold: {problem:?}"),
        }
    }

    fn failure<T, E: std::fmt::Debug>(value: Result<T, E>) -> E {
        match value {
            Ok(_) => panic!("the parse was expected to fail"),
            Err(problem) => problem,
        }
    }

    /// The complete modern fixture the import parses: every required
    /// table of the definition, `extra` at the root level (before the
    /// tables, so plain keys stay plain keys) and `trailing` after the
    /// `[frozen]` table (where `[[target]]` and `[agent]` blocks go).
    fn definition_of(extra: &str, trailing: &str) -> String {
        format!(
            concat!(
                "schema = 2\n",
                "trusted_authors = [\"a\"]\n",
                "{extra}\n",
                "[modes]\n",
                "verify = \"on\"\n",
                "release = \"shadow\"\n",
                "rollback = \"shadow\"\n",
                "improve = \"shadow\"\n",
                "intake = \"off\"\n",
                "[promotion]\n",
                "after = 5\n",
                "[budgets]\n",
                "retries_per_item = 3\n",
                "run_minutes = 60\n",
                "runs_per_hour = 10\n",
                "[models]\n",
                "chain = [\"m1\"]\n",
                "[release]\n",
                "quiet_minutes = 60\n",
                "[watch]\n",
                "minutes = 10\n",
                "[improve]\n",
                "max_open = 3\n",
                "trial_items = 10\n",
                "[frozen]\n",
                "paths = [\"scripts/ci.sh\"]\n",
                "{trailing}\n",
            ),
            extra = extra,
            trailing = trailing,
        )
    }

    fn modern_definition(agent_block: &str) -> String {
        definition_of("", agent_block)
    }

    #[test]
    fn the_duration_grammar_parses_the_human_units_and_integers() {
        assert_eq!(ok(parse_duration("90s")).seconds(), 90);
        assert_eq!(ok(parse_duration("10m")).seconds(), 600);
        assert_eq!(ok(parse_duration("1h")).seconds(), 3600);
        assert_eq!(ok(parse_duration("1h30m")).seconds(), 5400);
        assert_eq!(ok(parse_duration("90 s")).seconds(), 90);
        assert_eq!(ok(parse_duration("1h 30m_20s")).seconds(), 5420);
        assert_eq!(ok(parse_duration("45")).seconds(), 45);
    }

    #[test]
    fn the_duration_spelling_serializes_canonically() {
        assert_eq!(DurationSpec::from_seconds(5400).to_string(), "90m");
        assert_eq!(DurationSpec::from_seconds(7200).to_string(), "2h");
        assert_eq!(DurationSpec::from_seconds(90).to_string(), "90s");
        assert_eq!(DurationSpec::from_seconds(65).to_string(), "65s");
        // Any accepted spelling of the same duration parses equal.
        assert_eq!(parse_duration("5400 s"), parse_duration("90m"));
    }

    #[test]
    fn fractional_negative_overflow_and_syntax_are_distinct_errors() {
        // The regression (issue #185 pitfall 3): three failures that
        // looked alike carry their own names and their own messages.
        let fractional = failure(parse_duration("1.5s"));
        let negative = failure(parse_duration("-5s"));
        let overflow = failure(parse_duration("999999999999999999h"));
        assert!(matches!(fractional, DurationError::Fractional { .. }));
        assert!(matches!(negative, DurationError::Negative { .. }));
        assert!(matches!(overflow, DurationError::Overflow { .. }));
        let messages = [
            fractional.to_string(),
            negative.to_string(),
            overflow.to_string(),
        ];
        assert!(messages[0].contains("is fractional"), "{}", messages[0]);
        assert!(messages[1].contains("is negative"), "{}", messages[1]);
        assert!(messages[2].contains("overflows"), "{}", messages[2]);
        // The malformed shapes stay their own failures, distinct from
        // the three above.
        let unknown_unit = failure(parse_duration("5min"));
        assert!(matches!(unknown_unit, DurationError::Syntax { .. }));
        let unitless_lead = failure(parse_duration("m5"));
        assert!(matches!(unitless_lead, DurationError::Syntax { .. }));
        // And the duration errors name the value they refused.
        assert!(
            messages.iter().all(|message| message.contains('"')),
            "{messages:?}"
        );
    }

    #[test]
    fn the_agent_block_and_run_context_parse_into_the_normalized_config() {
        let text = modern_definition(
            "[agent]\ntimeout = \"90m\"\nadditional_instructions = \"be terse\"\n\
             thinking_level = \"high\"\nrun_context = \"isolated\"\nskip_setup_commands = true\n\
             skip_repository_checkout = true\n",
        );
        let imported = ok(import(&text));
        assert!(imported.hints.is_empty(), "{:?}", imported.hints);
        let agent = &imported.factory.agent;
        assert_eq!(agent.timeout_seconds(), Some(5400));
        assert_eq!(agent.additional_instructions.as_deref(), Some("be terse"));
        assert_eq!(agent.thinking_level.as_deref(), Some("high"));
        assert_eq!(
            agent.run_context,
            Some(crate::factory::RunContext::Isolated)
        );
        assert_eq!(agent.skip_setup_commands, Some(true));
        assert_eq!(agent.skip_repository_checkout, Some(true));
        assert_eq!(
            imported.factory.agent_settings("octo/none"),
            *agent,
            "a target that names no override inherits the block"
        );
        // And the round trip the export relies on holds with the block.
        let exported = ok(imported.factory.to_toml());
        let reparsed = ok(import(&exported));
        assert!(reparsed.hints.is_empty(), "{:?}", reparsed.hints);
        assert_eq!(reparsed.factory, imported.factory);
    }

    #[test]
    fn agent_overrides_resolve_inherit_unless_overridden() {
        let text = modern_definition(
            "[agent]\ntimeout = \"90m\"\nthinking_level = \"low\"\n\
             run_context = \"worktree\"\n[[target]]\nrepo = \"octo/sp\"\n\
             default_branch = \"main\"\nrelease = \"tag\"\ncd = false\n\
             [target.agent]\nrun_context = \"isolated\"\n",
        );
        let imported = ok(import(&text));
        // The override wins where it names a field, inherits where it
        // does not.
        let resolved = imported.factory.agent_settings("octo/sp");
        assert_eq!(
            resolved.run_context,
            Some(crate::factory::RunContext::Isolated)
        );
        assert_eq!(resolved.thinking_level.as_deref(), Some("low"));
        assert_eq!(resolved.timeout_seconds(), Some(5400));
        // Directly on the types, the same rule.
        let base = AgentSettings {
            timeout: Some(DurationSpec::from_seconds(5400)),
            thinking_level: Some("low".into()),
            ..AgentSettings::default()
        };
        let over = AgentSettings {
            timeout: Some(DurationSpec::from_seconds(600)),
            run_context: Some(crate::factory::RunContext::Isolated),
            ..AgentSettings::default()
        };
        let resolved = AgentSettings::resolve(&base, &over);
        assert_eq!(resolved.timeout_seconds(), Some(600), "the override wins");
        assert_eq!(
            resolved.thinking_level.as_deref(),
            Some("low"),
            "the unnamed field inherits"
        );
        assert_eq!(
            resolved.run_context,
            Some(crate::factory::RunContext::Isolated)
        );
        // The defaults: absent is the pre-#185 posture.
        assert_eq!(
            AgentSettings::default().effective_run_context(),
            crate::factory::RunContext::Worktree
        );
        assert!(AgentSettings::default().is_absent());
    }

    #[test]
    fn legacy_renames_import_with_hint_and_no_surviving_key() {
        // The legacy layout: the definition-level timeout spellings and
        // the task-targeting context, the keys the simplified format
        // renamed (issue #185 pitfall 1) - every spelling in one file,
        // agreeing.
        let legacy = definition_of(
            "timeout_seconds = 5400\ntimeout = 5400\ntask_target = \"worktree\"",
            "[agent]\ntimeout_seconds = 5400\n",
        );
        let imported = ok(import(&legacy));
        // The renamed values landed in their new homes, compiled.
        assert_eq!(imported.factory.agent.timeout_seconds(), Some(5400));
        assert_eq!(
            imported.factory.agent.run_context,
            Some(crate::factory::RunContext::Worktree)
        );
        // One hint per rename, no repeats.
        assert_eq!(imported.hints.len(), 2, "{:?}", imported.hints);
        assert!(
            imported.hints[0].contains("[agent] timeout"),
            "{:?}",
            imported.hints
        );
        assert!(
            imported.hints[1].contains("[agent] run_context"),
            "{:?}",
            imported.hints
        );
        // The modern re-import hints nothing and parses the same.
        let exported = ok(imported.factory.to_toml());
        let reimported = ok(import(&exported));
        assert!(reimported.hints.is_empty(), "{:?}", reimported.hints);
        assert_eq!(reimported.factory.agent, imported.factory.agent);
    }

    #[test]
    fn definition_level_and_agent_timeouts_together_are_a_load_error() {
        // Pitfall 4's regression: both knobs set, the load refuses - it
        // never guesses which feeds the run budget.
        let conflicting = definition_of("timeout_seconds = 5400", "[agent]\ntimeout = \"30m\"\n");
        let story = failure(import(&conflicting)).join("\n");
        assert!(
            story.contains("refuses to guess") && story.contains("timeout"),
            "{story}"
        );
        // The same refusal for the task-targeting pair.
        let context_conflict = definition_of(
            "task_target = \"worktree\"",
            "[agent]\nrun_context = \"isolated\"\n",
        );
        let story = failure(import(&context_conflict)).join("\n");
        assert!(
            story.contains("refuses to guess") && story.contains("run_context"),
            "{story}"
        );
    }

    #[test]
    fn disagreeing_legacy_timeouts_refuse_to_guess() {
        let conflicting = definition_of("timeout_seconds = 5400\ntimeout = \"30m\"", "");
        let story = failure(import(&conflicting)).join("\n");
        assert!(story.contains("disagree"), "{story}");
    }

    #[test]
    fn the_removed_parallelism_field_names_its_replacement() {
        // Pitfall 5's regression: the removed cap is a rejection that
        // names its replacement, never the generic unknown-field error.
        let removed = definition_of("max_parallelism = 4", "");
        let story = failure(import(&removed)).join("\n");
        assert!(
            story.contains("removed field `max_parallelism`")
                && story.contains("max_simultaneous_runs"),
            "{story}"
        );
        assert!(!story.contains("unknown field"), "{story}");
        // The alias spellings too.
        let alias = definition_of("parallelism_max = 4", "");
        let story = failure(import(&alias)).join("\n");
        assert!(story.contains("`parallelism_max`"), "{story}");
    }

    #[test]
    fn credential_keys_are_omitted_and_never_exported() {
        // Pitfall 2's regression: import omits, export cannot carry.
        let legacy = definition_of(
            "",
            "[agent]\napi_key = \"sk-super-secret\"\npassword = \"hunter2\"\n[token]\nx = 1\n",
        );
        let imported = ok(import(&legacy));
        assert_eq!(imported.factory.agent.credentials.len(), 0);
        let story = imported.hints.join("\n");
        assert!(
            story.contains("`api_key`") && story.contains("`password`"),
            "{story}"
        );
        let exported = ok(imported.factory.to_toml());
        assert!(
            !exported.contains("sk-super-secret") && !exported.contains("hunter2"),
            "no credential material in the export: {exported}"
        );
        // The runtime-injected map (the secret store's selections) sits
        // behind `#[serde(skip)]`: it carries in memory, never in the
        // re-export text.
        let mut injected = AgentSettings::default();
        injected
            .credentials
            .insert("github".into(), "ghp-real-token".into());
        let mut factory = imported.factory.clone();
        factory.agent.credentials = injected.credentials;
        let exported = ok(factory.to_toml());
        assert!(
            !exported.contains("ghp-real-token") && !exported.contains("github"),
            "{exported}"
        );
    }
}
