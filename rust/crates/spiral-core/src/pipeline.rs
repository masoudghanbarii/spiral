//! spiral_core::pipeline — iterative pipeline definitions and the loop
//! engine (issue #206).
//!
//! A [`PipelineDefinition`] is an ordered step list whose steps are
//! `run` steps, `gate` steps and — the reason this module exists —
//! loop steps: a named body of child steps that repeats until its
//! `break_when` condition holds, bounded by `max_iterations`. Several
//! of the factory's planned capabilities are iterative (verify
//! retries, the post-release watch, the engine diagnostics sweep);
//! this is the one loop implementation they share.
//!
//! The pieces, all pure (ADR-0001 D2):
//!
//!   - the schema ([`PipelineDefinition`], [`PipelineStep`],
//!     [`BreakWhen`]) with round-trip serde; unknown keys are an
//!     error;
//!   - [`pipeline_errors`], the parse-time validators, in the
//!     definition's own message vocabulary — every known pitfall is
//!     rejected at definition time, never discovered mid-run
//!     (issue #206's pitfalls);
//!   - [`apply_override`], the harness/model override application
//!     that always returns a fresh definition (the deep-clone pitfall:
//!     an override applied for one preset must never mutate another's
//!     loop body) and propagates to `run` children inside loops only —
//!     gate children carry no model, so the gate's own configuration
//!     is never overridden;
//!   - the loop engine ([`run_pipeline`], [`run_loop`], the
//!     [`PipelineExecutor`] seam): iterate the body, evaluate
//!     `break_when` after each iteration, enforce `max_iterations`,
//!     emit iteration spans stamped with `attrs.iteration`;
//!   - [`live_loops`], the span fold the control plane's status
//!     endpoint and the desktop page read.
//!
//! Spans: kind [`PIPELINE_STEP_KIND`] per top-level run/gate step,
//! kind [`PIPELINE_LOOP_KIND`] per loop iteration, stage
//! [`Stage::Run`].

use crate::lifecycle::to_epoch;
use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::collections::BTreeSet;

/// The pipeline definition schema version. A reader meeting a document
/// whose schema it does not know refuses it (the store's one check).
pub const PIPELINE_SCHEMA: u64 = 1;

/// The trace kind of one recorded top-level pipeline step outcome.
pub const PIPELINE_STEP_KIND: &str = "pipeline_step";
/// The trace kind of one recorded loop iteration.
pub const PIPELINE_LOOP_KIND: &str = "pipeline_loop_iteration";

/// The script dialect version this reader stamps and speaks (issue
/// #201). Every saved definition that carries script steps carries the
/// stamp next to them: a reader that meets a *newer* stamp refuses the
/// document loudly (migrate or refuse — never a misread), and one that
/// meets a definition holding script steps without the stamp calls it
/// invalid at validation.
pub const SCRIPT_STEP_VERSION: u64 = 1;

/// The trace kind of one script step's start record (issue #201).
pub const SCRIPT_STARTED_KIND: &str = "script_started";
/// The trace kind of one script step's finish record (issue #201).
pub const SCRIPT_FINISHED_KIND: &str = "script_finished";
/// The trace kind of one script step's error record (issue #201).
pub const SCRIPT_ERROR_KIND: &str = "script_error";
/// The trace kind of one script step's budget-exhaustion record
/// (issue #201): the wall clock or the operation budget ran out.
pub const SCRIPT_BUDGET_KIND: &str = "script_budget_exhausted";

// ------------------------------------------------------------- document

/// One pipeline definition: the ordered step list the control plane
/// stores and the runner executes (issue #206).
/// `deny_unknown_fields` keeps every future field honest;
/// [`pipeline_errors`] carries the semantic rules.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineDefinition {
    /// The schema version; [`PIPELINE_SCHEMA`] today.
    pub schema: u64,
    /// The identity. The store's key; an iteration span stamps it as
    /// `attrs.pipeline`.
    pub name: String,
    /// The steps, in the order they run.
    pub steps: Vec<PipelineStep>,
    /// The script-dialect stamp (issue #201): written on every saved
    /// definition that carries script steps, absent otherwise. A
    /// reader meeting a stamp above [`SCRIPT_STEP_VERSION`] refuses
    /// the document (`migrate or refuse`), one meeting script steps
    /// without the stamp or with a lower stamp calls it invalid —
    /// a script step is never silently misread as an empty prompt
    /// step (the issue's revert pitfall).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_version: Option<u64>,
}

/// One pipeline step (issue #206): `kind: run` names a `run` action,
/// `kind: gate` a `check`, and `kind: loop` carries `body`,
/// `break_when` and `max_iterations`. The kind's own fields are
/// rejected on the other kinds — a `run` field on a gate step is a
/// configuration mistake, never a silent default ([`pipeline_errors`]).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineStep {
    /// The kind: `run`, `gate` or `loop`.
    pub kind: String,
    /// The name. Unique among a sibling group — the loop body's
    /// children and the pipeline's own steps alike — so logs, spans
    /// and overrides can name one step.
    pub name: String,
    /// The runner action a `run` step executes. Required on run steps,
    /// rejected elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// The check a `gate` step judges (the executor decides it).
    /// Required on gate steps, rejected elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    /// The model this step's harness invocation names; `None` falls
    /// through to the pipeline's override ([`apply_override`]). A
    /// `run`-step field only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The harness this step's invocation runs through, the shape
    /// `model` is. A `run`-step field only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// The action run before the step. A `run`-step field — and, the
    /// pitfall (issue #206), never legal on a loop body's children:
    /// inside an iteration the ordering is the body's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    /// The action run after the step; the `before` note applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// A `loop` step's child steps, in the order each iteration runs
    /// them. Required on loop steps, rejected elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Vec<PipelineStep>>,
    /// A `loop` step's break condition, evaluated after every
    /// iteration. Required on loop steps, rejected elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub break_when: Option<BreakWhen>,
    /// A `loop` step's iteration ceiling; a loop stops there even when
    /// its break condition never holds. Required on loop steps, and
    /// must be at least 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_iterations: Option<u32>,
    /// A `loop` step's optional per-iteration hooks: `run` actions the
    /// executor runs after the body, before the break evaluation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_iteration_hooks: Option<Vec<String>>,
    /// A `script` step's JavaScript source (the SDK dialect, issue
    /// #201), `{{name}}` placeholders inside string literals and
    /// nowhere else — required on script steps, rejected elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    /// A `script` step's input literals, substituted into the source
    /// at save and run time by the literal resolver (issue #201).
    /// Required on no step; rejected on every kind but `script`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<ScriptInput>,
}

/// One script step's input literal (issue #201). A tagged scalar: the
/// tag keeps a text value the spelling `"3"` and a numeric value the
/// number 3 apart, so a resolved script never mistakes data for code.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, tag = "type", rename_all = "snake_case")]
pub enum ScriptInput {
    /// A text literal, substituted into the source escaped (the
    /// resolver's rules: quotes, backticks, dollar signs, line
    /// separators).
    Text {
        /// The placeholder name the script uses: `{{name}}`.
        name: String,
        /// The literal's value, verbatim.
        value: String,
    },
    /// A numeric literal, an exact decimal spelling the resolver
    /// re-checks (a placeholder resolves to text; a script converts
    /// with `Number(…)` when arithmetic needs a number).
    Number {
        /// The placeholder name the script uses.
        name: String,
        /// The numeric spelling, e.g. `"3"` or `"2.5"`.
        value: String,
    },
    /// A boolean literal.
    Flag {
        /// The placeholder name the script uses.
        name: String,
        /// The value.
        value: bool,
    },
}

impl ScriptInput {
    /// The placeholder name.
    pub fn name(&self) -> &str {
        match self {
            ScriptInput::Text { name, .. }
            | ScriptInput::Number { name, .. }
            | ScriptInput::Flag { name, .. } => name,
        }
    }
}

/// One loop step's break condition (issue #206), stored verbatim and
/// resolved once by [`BreakWhen::resolve`]. The `when` field is the
/// discriminant: `file` (break when a workspace file turns up),
/// `expression` (a check over the iteration's outcomes) or `timeout`
/// (a per-loop elapsed-seconds ceiling).
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BreakWhen {
    /// The discriminant: `file`, `expression` or `timeout`.
    pub when: String,
    /// The `file` condition's workspace-relative path; the pitfall is
    /// the path traversal the validators reject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The `expression` condition's name: `passed` or `failed` — the
    /// iteration's run children's outcomes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// The `timeout` condition's ceiling in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<u64>,
}

/// The one break condition the engine evaluates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BreakCondition {
    /// Break when the workspace file named by the relative path exists.
    File(String),
    /// Break when the iteration's run children all passed.
    Passed,
    /// Break when any run child of the iteration failed.
    Failed,
    /// Break when the loop's elapsed seconds reach the ceiling.
    Timeout(u64),
}

impl BreakWhen {
    /// The engine's condition when the document states it correctly;
    /// every problem is one error message.
    pub fn resolve(&self, loop_name: &str) -> Result<BreakCondition, String> {
        let fail = |message: String| Err(format!("pipeline: loop {loop_name}: {message}"));
        match self.when.as_str() {
            "file" => match self.path.as_deref() {
                Some(path) if is_safe_workspace_path(path) => Ok(BreakCondition::File(path.into())),
                Some(path) => fail(format!(
                    "break_when path {path:?} must be a workspace-relative path without \
                     parent-directory references"
                )),
                None => fail("break_when.when \"file\" needs a path".into()),
            },
            "expression" => match self.condition.as_deref() {
                Some(condition) if condition.eq_ignore_ascii_case("passed") => {
                    Ok(BreakCondition::Passed)
                }
                Some(condition) if condition.eq_ignore_ascii_case("failed") => {
                    Ok(BreakCondition::Failed)
                }
                Some(other) => fail(format!(
                    "unknown break_when condition {other:?} (passed or failed)"
                )),
                None => fail(
                    "break_when.when \"expression\" needs a condition (passed or failed)".into(),
                ),
            },
            "timeout" => match self.seconds {
                Some(seconds) if seconds > 0 => Ok(BreakCondition::Timeout(seconds)),
                Some(0) => fail("break_when seconds must be at least 1".into()),
                Some(_) => fail("break_when seconds must be at least 1".into()),
                None => fail("break_when.when \"timeout\" needs seconds".into()),
            },
            other => fail(format!(
                "unknown break_when when {other:?} (file, expression or timeout)"
            )),
        }
    }

    /// The short summary the live fold and the pages show.
    pub fn summary(&self) -> String {
        match self.when.as_str() {
            "file" => match self.path.as_deref() {
                Some(path) => format!("file {path}"),
                None => "file".into(),
            },
            "expression" => match self.condition.as_deref() {
                Some(condition) => format!("expression {condition}"),
                None => "expression".into(),
            },
            "timeout" => match self.seconds {
                Some(seconds) => format!("timeout {seconds}s"),
                None => "timeout".into(),
            },
            other => format!("unknown {other}"),
        }
    }
}

impl std::fmt::Display for BreakWhen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary())
    }
}

/// A workspace-relative break path the engine may probe: non-empty, no
/// parent-directory or dot component, no absolute or home-tilde form.
/// The engine asks the executor whether the file exists; this check is
/// what keeps the *path* honest wherever it is spelled.
pub fn is_safe_workspace_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    if path.starts_with('/') || path.starts_with('~') {
        return false;
    }
    std::path::Path::new(path)
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
}

// ------------------------------------------------------------ validation

/// Every problem with a pipeline definition (issue #206), in one
/// report, in the definition's own message vocabulary
/// (`pipeline: …`). Empty when the definition is valid.
pub fn pipeline_errors(def: &PipelineDefinition) -> Vec<String> {
    let mut errors = Vec::new();
    if def.schema != PIPELINE_SCHEMA {
        errors.push(format!(
            "pipeline: unknown schema {} (this reader speaks {PIPELINE_SCHEMA})",
            def.schema
        ));
    }
    if def.name.trim().is_empty() {
        errors.push("pipeline: the definition's name must not be empty".into());
    }
    // The script stamp (issue #201): a definition that carries script
    // steps must carry the stamp this reader writes, and only that one
    // — a future stamp is refused with the migrate-or-refuse message,
    // a missing or stale stamp is an invalid document. A definition
    // without script steps carries no stamp (a stray stamp is an
    // error, not a round-trip surprise).
    let has_scripts = def.steps.iter().any(|step| step.kind == "script");
    if has_scripts {
        match def.script_version {
            None => errors.push(format!(
                "pipeline: a definition with script steps needs script_version \
                 {SCRIPT_STEP_VERSION} (the stamp, issue #201)"
            )),
            Some(n) if n < SCRIPT_STEP_VERSION => errors.push(format!(
                "pipeline: script_version {n} predates this reader ({SCRIPT_STEP_VERSION}); \
                 migrate the definition or refuse it"
            )),
            Some(n) if n > SCRIPT_STEP_VERSION => errors.push(format!(
                "pipeline: script_version {n} is ahead of this reader ({SCRIPT_STEP_VERSION}); \
                 refuse and migrate — never misread"
            )),
            Some(_) => {}
        }
    } else if def.script_version.is_some() {
        errors.push("pipeline: script_version without script steps".into());
    }
    let mut names = BTreeSet::new();
    for step in &def.steps {
        errors.extend(step_errors(step, None));
        if !names.insert(step.name.clone()) {
            errors.push(format!(
                "pipeline: step names must be unique ({:?} repeats)",
                step.name
            ));
        }
    }
    errors
}

/// The placeholder name's spelling: ASCII lead, letters/digits/underscore after.
fn is_placeholder_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// One `{{name}}` placeholder the scanner found, with the context the
/// validator and the resolver need: `in_string` tells whether the
/// placeholder sat inside a string literal (the only legal home),
/// and `quote` the opening quote of that literal.
#[derive(Debug, Clone, PartialEq)]
pub struct Placeholder {
    /// The input's name, between the braces.
    pub name: String,
    /// The byte offset of the `{{`.
    pub start: usize,
    /// The byte offset just past the `}}`.
    pub end: usize,
    /// Whether the placeholder sat inside a string literal.
    pub in_string: bool,
    /// The quoting character of the surrounding string literal, when
    /// `in_string` holds.
    pub quote: char,
}

/// Scan a script source (issue #201): walk the text, tracking
/// double- and single-quoted string literals (backslash escapes
/// honoured; a backslash-escaped brace never opens a placeholder) and
/// comments, and return every `{{name}}` placeholder with its
/// string-literal state. Backtick code positions are the error: the
/// SDK dialect has no template literals — its values move through
/// string literals only, so a template literal in the source is a
/// validation failure before it can ever become an interpolation
/// vector (the issue's third pitfall, at the source boundary).
pub fn scan_script(source: &str) -> Result<Vec<Placeholder>, String> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut placeholders = Vec::new();
    let mut string_open: Option<(char, usize)> = None;
    let mut i = 0;
    while i < len {
        let c = bytes[i];
        match c {
            b'/' if string_open.is_none() && i + 1 < len => {
                if bytes[i + 1] == b'/' {
                    // A line comment: skip to the end of the line.
                    while i < len && bytes[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                if bytes[i + 1] == b'*' {
                    // A block comment: skip to its closing star-slash.
                    let mut closed = false;
                    i += 2;
                    while i + 1 < len {
                        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                            closed = true;
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    if !closed {
                        return Err("script: unterminated block comment".into());
                    }
                    continue;
                }
                i += 1;
            }
            b'"' | b'\'' if string_open.is_none() => {
                string_open = Some((c as char, i));
                i += 1;
            }
            b'\\' if string_open.is_some() => {
                // The escape pair skips, and the escaped brace never
                // opens a placeholder: `"\{\{"` is literal braces.
                i += 2;
            }
            b'"' | b'\'' => {
                if let Some((quote, _)) = string_open {
                    if quote == c as char {
                        string_open = None;
                    }
                }
                i += 1;
            }
            b'`' if string_open.is_none() => {
                return Err(
                    "script: a script source must not use template literals (backticks); \
                     inputs move through string literals only"
                        .into(),
                );
            }
            b'{' if i + 1 < len && bytes[i + 1] == b'{' && string_open.is_none() => {
                // A code-position placeholder: reported with
                // `in_string: false` — the validator rejects it (the
                // bare-identifier pitfall), the resolver refuses it.
                let rest = &source[i + 2..];
                let close = rest.find("}}");
                match close {
                    Some(offset) => {
                        let name = &rest[..offset];
                        placeholders.push(Placeholder {
                            name: name.to_string(),
                            start: i,
                            end: i + 2 + offset + 2,
                            in_string: false,
                            quote: '\0',
                        });
                        i += 2 + offset + 2;
                    }
                    None => return Err("script: unterminated placeholder `{{…`".into()),
                }
            }
            _ if c == b'{' && string_open.is_none() => {
                i += 1;
            }
            _ => {
                // Inside a string literal: watch for the placeholder
                // opener; else step one char (UTF-8 safe: we only
                // compare ASCII bytes and step by bytes until the next
                // ASCII-relevant position — non-ASCII bytes fall here).
                if string_open.is_some() && c == b'{' && i + 1 < len && bytes[i + 1] == b'{' {
                    let after = i + 2;
                    let rest = &source[after.min(len)..];
                    let close = rest.find('}');
                    match close {
                        Some(offset) => {
                            let name = &rest[..offset];
                            placeholders.push(Placeholder {
                                name: name.to_string(),
                                start: i,
                                end: after + offset + 2,
                                in_string: true,
                                quote: string_open.map(|(quote, _)| quote).unwrap_or('\0'),
                            });
                            i = after + offset + 2;
                        }
                        None => return Err("script: unterminated placeholder `{{…`".into()),
                    }
                } else {
                    i += 1;
                }
            }
        }
    }
    if let Some((quote, _)) = string_open {
        return Err(format!(
            "script: unterminated string literal ({quote}… without its closer)"
        ));
    }
    // A `{{` inside a string literal that scanned as a *closed*
    // placeholder already pushed itself; malformed `{{` inside strings
    // (no terminator before the literal's quote) fall out as text —
    // the resolver treats them as literal text, never as names.
    Ok(placeholders)
}

/// The script body's own validation report (issue #201): the scanner
/// errors, the placeholders' placement and declared-input checks, in
/// the step-agnostic form both the parse-time validator and the
/// resolver reuse. `inputs` is the declared set (an empty slice means
/// "no inputs declared").
pub fn script_source_errors(source: &str, inputs: &[ScriptInput]) -> Vec<String> {
    let mut errors = Vec::new();
    let placeholders = match scan_script(source) {
        Ok(list) => list,
        Err(reason) => {
            errors.push(reason);
            return errors;
        }
    };
    for placeholder in placeholders {
        let name = placeholder.name.as_str();
        if !is_placeholder_name(name) {
            errors.push(format!(
                "script: placeholder {{{{{name}}}}} is not an input name (letters, digits \
                 and underscores, not starting with a digit)"
            ));
            continue;
        }
        if !placeholder.in_string {
            errors.push(format!(
                "script: placeholder {{{{{name}}}}} sits outside a string literal; a bare \
                 input identifier is a validation error, not a value (issue #201 pitfall)"
            ));
            continue;
        }
        if !inputs.iter().any(|input| input.name() == name) {
            errors.push(format!(
                "script: placeholder {{{{{name}}}}} names no declared input"
            ));
        }
    }
    // The declared inputs: unique names, numbers carry a numeric
    // spelling. An unused declared input is data, allowed.
    let mut names = BTreeSet::new();
    for input in inputs {
        if !names.insert(input.name().to_string()) {
            errors.push(format!(
                "script: input {:?} is declared twice",
                input.name()
            ));
        }
        if let ScriptInput::Number { value, .. } = input {
            if !is_numeric_spelling(value) {
                errors.push(format!(
                    "script: input {:?} is a number but {value:?} is not a numeric spelling",
                    input.name()
                ));
            }
        }
    }
    errors
}

/// The numeric spelling a `number` input accepts: an optional sign,
/// digits, an optional fraction and exponent. Nothing that could turn
/// code.
fn is_numeric_spelling(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let body = text.strip_prefix(['-', '+']).unwrap_or(text);
    let mut had_digit = false;
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '0'..='9' => had_digit = true,
            '.' => {
                // Exactly one dot, digits on its left or right.
                if chars.clone().any(|c| c == '.') {
                    return false;
                }
                if !had_digit && !chars.clone().any(|c| c.is_ascii_digit()) {
                    return false;
                }
            }
            'e' | 'E' => {
                if !had_digit {
                    return false;
                }
                // The exponent: an optional sign then digits only.
                let rest: String = chars.by_ref().collect();
                let digits = rest.strip_prefix(['-', '+']).unwrap_or(&rest);
                return !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit());
            }
            _ => return false,
        }
    }
    // A lone dot is not a number; the fraction needs its digits.
    had_digit
}

/// The literal resolver (issue #201): substitute the declared inputs
/// into the script source's `{{name}}` placeholders so the resolved
/// text is inert — data, never code, never re-scanned. Every
/// placeholder must sit inside a string literal (the bare-identifier
/// rule) and name a declared input; numbers are re-checked against
/// their spelling; text is escaped so the resolved output is literal:
///
/// - the surrounding quote and the backslash,
/// - the backtick and the dollar sign (inert either way in quoted
///   strings, escaped so a future reader cannot re-open them),
/// - U+2028 and U+2029 (line separators the JavaScript spec treats
///   as line terminators inside literals),
/// - the real control characters (`\n`, `\r`, `\t`, and the rest as
///   `\u00XX`) — a newline inside a single-quoted literal is a
///   syntax error if it moves through raw.
pub fn resolve_script_source(source: &str, inputs: &[ScriptInput]) -> Result<String, String> {
    let placeholders = scan_script(source)?;
    let mut resolved = source.to_string();
    // Right to left: the earlier placeholders' offsets survive.
    for placeholder in placeholders.iter().rev() {
        let name = placeholder.name.as_str();
        if !placeholder.in_string {
            return Err(format!(
                "script: placeholder {{{{{name}}}}} sits outside a string literal; the \
                 resolver refuses it (issue #201 pitfall)"
            ));
        }
        let Some(input) = inputs.iter().find(|input| input.name() == name) else {
            return Err(format!(
                "script: placeholder {{{{{name}}}}} names no declared input"
            ));
        };
        let literal = match input {
            ScriptInput::Text { value, .. } => escape_js_literal(value, placeholder.quote),
            ScriptInput::Number { value, .. } => {
                if !is_numeric_spelling(value) {
                    return Err(format!(
                        "script: input {name:?} is a number but {value:?} is not a numeric \
                         spelling"
                    ));
                }
                value.clone()
            }
            ScriptInput::Flag { value, .. } => value.to_string(),
        };
        resolved.replace_range(placeholder.start..placeholder.end, &literal);
    }
    Ok(resolved)
}

/// Escape one text value for embedding in a string literal the
/// `quote` character opens (issue #201 pitfall 3): the four character
/// classes (single quote, backtick, dollar sign, the U+2028 and
/// U+2029 line separators) plus the backslash and the control
/// characters, so the resolved output is inert and never re-scanned.
pub fn escape_js_literal(value: &str, quote: char) -> String {
    let mut out = String::with_capacity(value.len() + 16);
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => {
                if quote == '\'' {
                    out.push_str("\\'");
                } else {
                    out.push('\'');
                }
            }
            '"' => {
                if quote == '"' {
                    out.push_str("\\\"");
                } else {
                    out.push('"');
                }
            }
            '`' => out.push_str("\\`"),
            '$' => out.push_str("\\$"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0}'..='\u{1f}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            _ => out.push(c),
        }
    }
    out
}

/// One step's own errors, `loop_name` naming the enclosing loop when
/// the step is a child of one — the pitfall rules differ there.
fn step_errors(step: &PipelineStep, loop_name: Option<&str>) -> Vec<String> {
    let mut errors = Vec::new();
    let name = &step.name;
    let child = loop_name.is_some();
    let enclosing = loop_name.unwrap_or_default();
    if name.trim().is_empty() {
        errors.push(match loop_name {
            None => "pipeline: step names must not be empty".into(),
            Some(loop_name) => format!("pipeline: loop {loop_name}: a child must name itself"),
        });
    }
    match step.kind.as_str() {
        "run" => {
            if step.run.as_deref().unwrap_or("").trim().is_empty() {
                errors.push(format!(
                    "pipeline: step {name:?}: run actions must not be empty"
                ));
            }
            // The hooks: legal on run steps — and, the pitfall, never
            // on a loop body's children.
            if child && step.before.is_some() {
                errors.push(format!(
                    "pipeline: loop {enclosing}: child {name:?} may not carry a before hook"
                ));
            }
            if child && step.after.is_some() {
                errors.push(format!(
                    "pipeline: loop {enclosing}: child {name:?} may not carry an after hook"
                ));
            }
        }
        "gate" => {
            if step.check.as_deref().unwrap_or("").trim().is_empty() {
                errors.push(format!(
                    "pipeline: step {name:?}: gate checks must not be empty"
                ));
            }
        }
        "script" => {
            // The script step's own rules (issue #201): a source that
            // exists and validates, never a step that could be misread
            // as an empty prompt step.
            match step.script.as_deref().map(str::trim) {
                None => errors.push(format!(
                    "pipeline: step {name:?}: script steps need a script source"
                )),
                Some("") => errors.push(format!(
                    "pipeline: step {name:?}: script steps need a script source (an empty \
                     one reads as a silent prompt step and is refused)"
                )),
                Some(source) => {
                    for reason in script_source_errors(source, &step.inputs) {
                        errors.push(format!("pipeline: step {name:?}: {reason}"));
                    }
                }
            }
        }
        "loop" => {
            if child {
                // The nesting pitfall: a loop inside a loop is a
                // definition error at parse time.
                errors.push(format!(
                    "pipeline: loop {enclosing}: a loop body must not contain another loop \
                     step ({name:?} nests)"
                ));
            }
            if step.body.as_ref().is_none_or(Vec::is_empty) {
                errors.push(format!(
                    "pipeline: step {name:?}: a loop body must not be empty"
                ));
            }
            match step.max_iterations {
                None => errors.push(format!(
                    "pipeline: step {name:?}: a loop step needs max_iterations"
                )),
                Some(0) => errors.push(format!(
                    "pipeline: step {name:?}: max_iterations must be at least 1"
                )),
                Some(_) => {}
            }
            let Some(break_when) = &step.break_when else {
                errors.push(format!(
                    "pipeline: step {name:?}: a loop step needs break_when"
                ));
                return errors;
            };
            if let Err(message) = break_when.resolve(name) {
                errors.push(message);
            }
            if let Some(hooks) = &step.per_iteration_hooks {
                if hooks.is_empty() {
                    errors.push(format!(
                        "pipeline: step {name:?}: per_iteration_hooks must not be empty when \
                         set"
                    ));
                }
                if hooks.iter().any(|hook| hook.trim().is_empty()) {
                    errors.push(format!(
                        "pipeline: step {name:?}: per_iteration_hooks must name actions"
                    ));
                }
            }
            // The body's rules (issue #206): unique child names, no
            // hooks on the children, and the gate children only at the
            // end of the body.
            if let Some(body) = &step.body {
                let mut child_names = BTreeSet::new();
                let mut gate_seen = false;
                for gate_child in body {
                    errors.extend(step_errors(gate_child, Some(name.as_str())));
                    if !child_names.insert(gate_child.name.clone()) {
                        errors.push(format!(
                            "pipeline: loop {name}: child step names must be unique \
                             ({:?} repeats)",
                            gate_child.name
                        ));
                    }
                    match gate_child.kind.as_str() {
                        "gate" => gate_seen = true,
                        "run" | "script" | "loop" if gate_seen => errors.push(format!(
                            "pipeline: loop {name}: the gate child {:?} must come after \
                             every run child (a gate decides this iteration's exit)",
                            gate_child.name
                        )),
                        _ => {}
                    }
                }
            }
        }
        // Note: a nested loop's body loop is caught by the "loop" arm
        // above; this arm is the genuinely unknown kind.
        other => {
            errors.push(format!(
                "pipeline: step {name:?}: unknown kind {other:?} (run, gate or loop)"
            ));
        }
    }
    // One body's children only ever name loop steps when nesting, and
    // that is its own error in the "loop" arm; everything else here is
    // a misplaced field.
    let wrong_for_kind = match step.kind.as_str() {
        "run" => vec![
            "check",
            "body",
            "break_when",
            "max_iterations",
            "per_iteration_hooks",
            "script",
            "inputs",
        ],
        "gate" => vec![
            "run",
            "model",
            "harness",
            "before",
            "after",
            "body",
            "break_when",
            "max_iterations",
            "per_iteration_hooks",
            "script",
            "inputs",
        ],
        "loop" => vec![
            "run", "check", "model", "harness", "before", "after", "script", "inputs",
        ],
        "script" => vec![
            "run",
            "check",
            "model",
            "harness",
            "before",
            "after",
            "body",
            "break_when",
            "max_iterations",
            "per_iteration_hooks",
        ],
        _ => return errors,
    };
    for field in [
        ("check", step.check.is_some()),
        ("run", step.run.is_some()),
        ("model", step.model.is_some()),
        ("harness", step.harness.is_some()),
        ("before", step.before.is_some()),
        ("after", step.after.is_some()),
        ("body", step.body.is_some()),
        ("break_when", step.break_when.is_some()),
        ("max_iterations", step.max_iterations.is_some()),
        ("per_iteration_hooks", step.per_iteration_hooks.is_some()),
        ("script", step.script.is_some()),
        ("inputs", !step.inputs.is_empty()),
    ] {
        if field.1 && wrong_for_kind.contains(&field.0) {
            // The field's home kind: checks to gates, the loop's
            // body fields to loops, script source and inputs to
            // scripts, everything else to runs.
            let owner = match field.0 {
                "check" => "gate",
                "body" | "break_when" | "max_iterations" | "per_iteration_hooks" => "loop",
                "script" | "inputs" => "script",
                _ => "run",
            };
            errors.push(format!(
                "pipeline: step {name:?}: {} belongs on {owner} steps",
                field.0
            ));
        }
    }
    errors
}

// ------------------------------------------------------------- overrides

/// The harness/model overrides ([`apply_override`]) — the shape the
/// control plane's definition edits carry.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StepOverrides {
    /// The model every overridden `run` step names afterwards.
    pub model: Option<String>,
    /// The harness every overridden `run` step names afterwards.
    pub harness: Option<String>,
}

/// Apply harness/model overrides to a whole pipeline definition and
/// return the result (the deep-clone pitfall): the input is never
/// touched — the caller's other presets (whatever holds the next
/// definition) keep their loop bodies exactly as they were. The
/// propagation reaches `run` steps at every level, including loop
/// children; `gate` steps carry no model at all, so the gate's own
/// configuration can never be overridden past it. A step that names
/// its own model or harness keeps it — the step-level value wins over
/// the pipeline-level default, the same precedence
/// [`crate::factory::Models::resolved_effort`] gives a chain entry.
pub fn apply_override(def: &PipelineDefinition, overrides: &StepOverrides) -> PipelineDefinition {
    let mut out = def.clone();
    for step in &mut out.steps {
        apply_to_step(step, overrides);
    }
    out
}

fn apply_to_step(step: &mut PipelineStep, overrides: &StepOverrides) {
    if step.kind == "run" {
        if step.model.is_none() {
            step.model = overrides.model.clone();
        }
        if step.harness.is_none() {
            step.harness = overrides.harness.clone();
        }
    }
    if let Some(body) = &mut step.body {
        // The loop's children: run children receive the overrides,
        // gate children keep theirs (they carry none — propagating to
        // them would step on the gate's own deliberately different
        // configuration).
        for child in body {
            apply_to_step(child, overrides);
        }
    }
}

// ---------------------------------------------------------------- engine

/// The executor seam: the engine iterates and decides; the executor
/// runs and probes. Spiral's runners implement it over their own real
/// abilities; tests implement it with fakes (no processes, no I/O).
pub trait PipelineExecutor {
    /// Run one action; `ran` is `false` only for an unsupported or
    /// broken action — the engine treats that as a failure, never an
    /// empty success.
    fn run(&mut self, action: &str, iteration: Option<u32>) -> ChildOutcome;
    /// Judge one gate check; the iteration's run outcomes so far reach
    /// the gate in body order, so the trailing gate can end the loop.
    fn check(&mut self, check: &str, passed_runs: &[bool]) -> ChildOutcome;
    /// Run one script step (issue #201): the executor owns the
    /// embedded interpreter, the SDK operations, and the budgets —
    /// it grants its budget from the factory's `[budgets]` and
    /// stamps it on the returned [`ScriptRun`] for the spans. The
    /// engine only folds the result into spans. The default seam
    /// supplies no script execution — an explicit unsupported
    /// outcome, never an empty success.
    fn script(&mut self, step: &PipelineStep) -> ScriptRun {
        let _ = step;
        ScriptRun::unsupported()
    }
    /// The workspace existence probe for the `file` break condition.
    fn file_exists(&self, path: &str) -> bool;
}

/// One executed or judged step's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildOutcome {
    /// Whether the executor actually ran it (`false` = unsupported or
    /// broken runner action, an explicit engine failure).
    pub ran: bool,
    /// Whether it passed.
    pub pass: bool,
    /// The executor's note, when any — the message the result's
    /// failure states carry.
    pub message: Option<String>,
}

impl ChildOutcome {
    /// A passed outcome.
    pub fn passed() -> Self {
        Self {
            ran: true,
            pass: true,
            message: None,
        }
    }
}

/// One script step's run budget (issue #201): the wall-clock and
/// operation ceilings the host grants the interpreter, out of the
/// factory's `[budgets]` (`script_seconds`, `script_operations`)
/// under the run's own permission envelope.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScriptBudget {
    /// The wall-clock ceiling, seconds.
    pub seconds: f64,
    /// The SDK-operation ceiling: at most this many `spiral.*` calls.
    pub operations: u32,
}

/// How one script run ended (issue #201), the span it becomes:
/// `Finished` → [`SCRIPT_FINISHED_KIND`], `Error` →
/// [`SCRIPT_ERROR_KIND`], `Budget` → [`SCRIPT_BUDGET_KIND`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptEnd {
    /// The script ran to its end (or returned) and passed.
    Finished,
    /// The script failed: a malformed source at run time, a denied
    /// operation, an interpreter error.
    Error,
    /// The wall clock or the operation budget ran out — the run stops
    /// there, never a hang, never a silent half-effect.
    Budget,
}

/// One script step's run result (issue #201): the child outcome the
/// pipeline engine reads, the operation count and elapsed time the
/// spans stamp, the ending, and the budget the script was granted.
#[derive(Debug, Clone, PartialEq)]
pub struct ScriptRun {
    /// The outcome (`ran`: the seam actually executed; `pass`: the
    /// script did not report failure).
    pub outcome: ChildOutcome,
    /// The SDK operations the script performed.
    pub ops_used: u32,
    /// The wall seconds the script ran.
    pub elapsed_s: f64,
    /// How the run ended.
    pub ended: ScriptEnd,
    /// The budget the script was granted.
    pub budget: Option<ScriptBudget>,
}

impl ScriptRun {
    /// A seam that supplies no script execution (the trait's default):
    /// an explicit unsupported outcome, never an empty success.
    pub fn unsupported() -> ScriptRun {
        ScriptRun {
            outcome: ChildOutcome {
                ran: false,
                pass: false,
                message: Some("the executor supplies no script seam".into()),
            },
            ops_used: 0,
            elapsed_s: 0.0,
            ended: ScriptEnd::Error,
            budget: None,
        }
    }

    /// Whether the script counted as passing (it ran and did not fail).
    pub fn passed(&self) -> bool {
        self.outcome.ran && self.outcome.pass
    }
}

/// A `{{name}}` placeholder's declared input, resolved to its JS
/// value (issue #201): the interpreter's `inputs` object entry.
#[derive(Debug, Clone, PartialEq)]
pub enum InputValue {
    /// A text value.
    Text(String),
    /// A numeric value (parsed from the input's spelling).
    Number(f64),
    /// A boolean value.
    Flag(bool),
}

/// One loop run's result (issue #206 handoff 7).
#[derive(Debug, Clone, PartialEq)]
pub struct LoopRunResult {
    /// Why the loop stopped.
    pub status: LoopStatus,
    /// The iterations that ran.
    pub iterations: u32,
    /// The iteration spans, in iteration order — one
    /// [`PIPELINE_LOOP_KIND`] span per iteration, `attrs.iteration`
    /// stamped (the trace's first-class loop context).
    pub spans: Vec<Span>,
}

/// The loop statuses the spans carry, as `attrs.status`:
/// `broke_file` / `broke_expression` / `broke_timeout` / `exhausted` /
/// `gate_rejected` / `failed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopStatus {
    /// The break condition held after the named iteration.
    Broke {
        /// The last iteration the loop ran.
        iteration: u32,
        /// The span status word: `broke_file`, `broke_expression` or
        /// `broke_timeout`.
        status: &'static str,
    },
    /// `max_iterations` ran without a break.
    Exhausted,
    /// The trailing gate child refused the iteration.
    GateRejected {
        /// The iteration whose gate refused.
        iteration: u32,
        /// The gate child's name.
        name: String,
    },
    /// A child or hook the executor could not run — explicit, never an
    /// empty success.
    Failed {
        /// The message the failure carries.
        message: String,
    },
}

impl LoopStatus {
    /// The `attrs.status` spelling.
    pub fn as_str(&self) -> String {
        match self {
            LoopStatus::Broke { status, .. } => (*status).to_string(),
            LoopStatus::Exhausted => "exhausted".into(),
            LoopStatus::GateRejected { .. } => "gate_rejected".into(),
            LoopStatus::Failed { .. } => "failed".into(),
        }
    }
}

/// The whole pipeline run's result.
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineRunResult {
    /// `ok` when every run step passed, every gate held and no loop
    /// failed.
    pub ok: bool,
    /// The message the failure carries, when `ok` is `false`.
    pub message: Option<String>,
    /// Every span the run produced (steps and iterations), in the
    /// order the caller appends them.
    pub spans: Vec<Span>,
}

/// Run one pipeline definition end to end (issue #206): the steps run
/// in order — run steps execute their action, gate steps judge their
/// check, loop steps iterate their body with the break semantics. The
/// executor, the timestamps and the item stamp are the caller's; the
/// engine owns none of them (ADR-0001 D2). A failed run step, a
/// refused gate or a failed loop ends the pipeline early with an
/// explicit result; the spans are returned for the caller to append.
#[allow(clippy::too_many_arguments)]
pub fn run_pipeline(
    def: &PipelineDefinition,
    executor: &mut dyn PipelineExecutor,
    item: Option<&ItemRef>,
    run: Option<u64>,
    ts: impl Fn() -> String,
    clock_s: impl Fn() -> f64,
    factory_version: &str,
) -> PipelineRunResult {
    let mut spans = Vec::new();
    for step in &def.steps {
        match step.kind.as_str() {
            "run" => {
                let outcome = executor.run(step.run.as_deref().unwrap_or_default(), None);
                spans.push(step_span(
                    def,
                    step,
                    &outcome,
                    item,
                    run,
                    ts(),
                    factory_version,
                ));
                if !outcome.ran || !outcome.pass {
                    return PipelineRunResult {
                        ok: false,
                        message: Some(format!(
                            "pipeline {}: step {:?} {}: {}",
                            def.name,
                            step.name,
                            if outcome.ran { "failed" } else { "cannot run" },
                            outcome.message.unwrap_or_else(|| "no note".into())
                        )),
                        spans,
                    };
                }
            }
            "gate" => {
                let outcome = executor.check(step.check.as_deref().unwrap_or_default(), &[]);
                spans.push(step_span(
                    def,
                    step,
                    &outcome,
                    item,
                    run,
                    ts(),
                    factory_version,
                ));
                if !outcome.ran || !outcome.pass {
                    return PipelineRunResult {
                        ok: false,
                        message: Some(format!(
                            "pipeline {}: gate {:?} refused: {}",
                            def.name,
                            step.name,
                            outcome.message.unwrap_or_else(|| "the check failed".into())
                        )),
                        spans,
                    };
                }
            }
            "script" => {
                // The script step (issue #201): the seam runs the
                // embedded interpreter with the SDK operations; the
                // engine folds the result into the script's own
                // started/end spans plus the standard pipeline-step
                // outcome span, so every reader that knows pipeline
                // steps sees the outcome too.
                let start_ts = ts();
                let run_result = executor.script(step);
                spans.extend(script_spans(
                    def,
                    step,
                    &run_result,
                    item,
                    run,
                    start_ts,
                    ts(),
                    factory_version,
                ));
                spans.push(step_span(
                    def,
                    step,
                    &run_result.outcome,
                    item,
                    run,
                    ts(),
                    factory_version,
                ));
                if !run_result.passed() {
                    return PipelineRunResult {
                        ok: false,
                        message: Some(format!(
                            "pipeline {}: script {:?} {}: {}",
                            def.name,
                            step.name,
                            match run_result.ended {
                                ScriptEnd::Error => "failed",
                                ScriptEnd::Budget => "hit its budget",
                                ScriptEnd::Finished => "did not run",
                            },
                            run_result
                                .outcome
                                .message
                                .unwrap_or_else(|| "no note".into())
                        )),
                        spans,
                    };
                }
            }
            "loop" => {
                let loop_result = run_loop(
                    def,
                    step,
                    executor,
                    &ts,
                    &clock_s,
                    item,
                    run,
                    factory_version,
                );
                spans.extend(loop_result.spans);
                match loop_result.status {
                    LoopStatus::Failed { message } => {
                        return PipelineRunResult {
                            ok: false,
                            message: Some(message),
                            spans,
                        };
                    }
                    LoopStatus::GateRejected { name, .. } => {
                        return PipelineRunResult {
                            ok: false,
                            message: Some(format!(
                                "pipeline {}: loop {:?} was refused by gate {name:?}",
                                def.name, step.name
                            )),
                            spans,
                        };
                    }
                    // A break and a cap are the loop's own endings; the
                    // pipeline carries on.
                    LoopStatus::Broke { .. } | LoopStatus::Exhausted => {}
                }
            }
            // The validators reject unknown kinds; the runner refuses
            // one loudly rather than skipping it.
            other => {
                return PipelineRunResult {
                    ok: false,
                    message: Some(format!(
                        "pipeline {}: step {:?} has an unsupported kind {other:?}",
                        def.name, step.name
                    )),
                    spans,
                };
            }
        }
    }
    PipelineRunResult {
        ok: true,
        message: None,
        spans,
    }
}

/// Run one loop step: each iteration executes the body's children in
/// order (a trailing gate child that refuses ends the loop), then any
/// per-iteration hooks, then the break condition is evaluated; the
/// iteration cap ends the loop even when no break ever holds. Every
/// iteration appends one span with `attrs.iteration`; the cap's end
/// appends the `exhausted` one. Any child or hook the executor cannot
/// run is an explicit failure — the loop never reports an empty
/// success.
#[allow(clippy::too_many_arguments)]
fn run_loop(
    def: &PipelineDefinition,
    step: &PipelineStep,
    executor: &mut dyn PipelineExecutor,
    ts: impl Fn() -> String,
    clock_s: impl Fn() -> f64,
    item: Option<&ItemRef>,
    run: Option<u64>,
    factory_version: &str,
) -> LoopRunResult {
    let body = step.body.clone().unwrap_or_default();
    let max = step.max_iterations.unwrap_or(0);
    let break_condition = step
        .break_when
        .as_ref()
        .and_then(|when| when.resolve(&step.name).ok());
    let started = clock_s();
    let mut spans = Vec::new();
    // The script children's own started/end spans (issue #201): they
    // fold into the loop's collected spans, in the order they ran.
    let mut child_spans = Vec::new();
    let mut iterations = 0_u32;
    for iteration in 0..max {
        iterations = iteration + 1;
        let mut outcomes: Vec<ChildOutcome> = Vec::new();
        // The run children's passes only: a gate child judges the run
        // children, never another gate.
        let mut run_passes: Vec<bool> = Vec::new();
        let mut stop: Option<LoopStatus> = None;
        for child in &body {
            let outcome = match child.kind.as_str() {
                "run" => {
                    let outcome =
                        executor.run(child.run.as_deref().unwrap_or_default(), Some(iteration));
                    if outcome.ran {
                        run_passes.push(outcome.pass);
                    }
                    outcome
                }
                "gate" => executor.check(child.check.as_deref().unwrap_or_default(), &run_passes),
                "script" => {
                    let start_ts = ts();
                    let run_result = executor.script(child);
                    let mut script_run_spans = script_spans(
                        def,
                        child,
                        &run_result,
                        item,
                        run,
                        start_ts,
                        ts(),
                        factory_version,
                    );
                    child_spans.append(&mut script_run_spans);
                    run_result.outcome
                }
                _ => ChildOutcome {
                    ran: false,
                    pass: false,
                    message: Some("a loop body may not contain another loop step".into()),
                },
            };
            if !outcome.ran {
                stop = Some(LoopStatus::Failed {
                    message: format!(
                        "pipeline {}: loop {:?} child {:?} cannot run: {}",
                        def.name,
                        step.name,
                        child.name,
                        outcome.message.as_deref().unwrap_or("unsupported")
                    ),
                });
                outcomes.push(outcome);
                break;
            }
            if child.kind == "gate" && !outcome.pass {
                stop = Some(LoopStatus::GateRejected {
                    iteration,
                    name: child.name.clone(),
                });
                outcomes.push(outcome);
                break;
            }
            outcomes.push(outcome);
        }
        // The per-iteration hooks run after the body, before the break
        // evaluation; a hook the executor cannot run is the same
        // explicit failure a child is.
        if stop.is_none() {
            for hook in step.per_iteration_hooks.iter().flatten() {
                let outcome = executor.run(hook, Some(iteration));
                if outcome.ran && outcome.pass {
                    continue;
                }
                stop = Some(LoopStatus::Failed {
                    message: format!(
                        "pipeline {}: loop {:?} hook {hook:?} did not run clean: {}",
                        def.name,
                        step.name,
                        outcome.message.as_deref().unwrap_or("unsupported")
                    ),
                });
                break;
            }
        }
        // The iteration's span, whatever the iteration's end was: the
        // attrs carry the loop's identity, the iteration index, the
        // outcome summary and the break condition, so the trace holds
        // the loop context every reader needs.
        let (status, ok) = match &stop {
            Some(LoopStatus::Failed { .. }) => ("failed", false),
            Some(LoopStatus::GateRejected { .. }) => ("gate_rejected", false),
            // `stop` only ever holds Failed or GateRejected; the
            // Broke/Exhausted endings return below, via the break
            // check.
            Some(LoopStatus::Broke { .. } | LoopStatus::Exhausted) | None => {
                match evaluate_break(
                    break_condition.as_ref(),
                    &outcomes,
                    executor,
                    clock_s(),
                    started,
                ) {
                    Some(word) => (word, true),
                    None => ("ran", true),
                }
            }
        };
        spans.append(&mut child_spans);
        spans.push(loop_span(
            def,
            step,
            iteration,
            status,
            ok,
            max,
            &step.break_when,
            &outcomes,
            clock_s() - started,
            item,
            run,
            ts(),
            factory_version,
        ));
        match stop {
            Some(status) => {
                return LoopRunResult {
                    status,
                    iterations,
                    spans,
                };
            }
            None => {
                if status != "ran" {
                    return LoopRunResult {
                        status: LoopStatus::Broke {
                            iteration,
                            status: status_leak(status),
                        },
                        iterations,
                        spans,
                    };
                }
            }
        }
    }
    // The cap without a break is an ending too — the `exhausted` span
    // the live fold reads as done.
    spans.append(&mut child_spans);
    spans.push(loop_span(
        def,
        step,
        iterations.saturating_sub(1),
        "exhausted",
        false,
        max,
        &step.break_when,
        &[],
        clock_s() - started,
        item,
        run,
        ts(),
        factory_version,
    ));
    LoopRunResult {
        status: LoopStatus::Exhausted,
        iterations,
        spans,
    }
}

/// The break evaluation after one iteration: `Some(status)` breaks the
/// loop with the span status word, `None` carries it on. `started` is
/// the loop's first clock tick and `now` the caller's current tick —
/// the engine owns no clock.
fn evaluate_break(
    condition: Option<&BreakCondition>,
    outcomes: &[ChildOutcome],
    executor: &dyn PipelineExecutor,
    now: f64,
    started: f64,
) -> Option<&'static str> {
    match condition? {
        BreakCondition::File(path) => executor.file_exists(path).then_some("broke_file"),
        BreakCondition::Passed => {
            let ran: Vec<bool> = outcomes.iter().filter(|o| o.ran).map(|o| o.pass).collect();
            (!ran.is_empty() && ran.iter().all(|pass| *pass)).then_some("broke_expression")
        }
        BreakCondition::Failed => {
            let ran: Vec<bool> = outcomes.iter().filter(|o| o.ran).map(|o| o.pass).collect();
            ran.iter().any(|pass| !*pass).then_some("broke_expression")
        }
        BreakCondition::Timeout(seconds) => {
            (now - started >= *seconds as f64).then_some("broke_timeout")
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn status_leak(status: &str) -> &'static str {
    match status {
        "broke_file" => "broke_file",
        "broke_expression" => "broke_expression",
        "broke_timeout" => "broke_timeout",
        _ => "ran",
    }
}

/// One script step's spans (issue #201): a [`SCRIPT_STARTED_KIND`]
/// record before the run's outcome is known — the trace shows the run
/// even one that later errors or hits its budget — and then exactly
/// one end record, [`SCRIPT_FINISHED_KIND`], [`SCRIPT_ERROR_KIND`] or
/// [`SCRIPT_BUDGET_KIND`], with the operation count, the elapsed wall
/// time and the budget the run was granted. The engine owns no clock
/// and runs nothing: `start_ts` is the start tick's stamp, `ts` the
/// end tick's; the budget stamped is the one the executor granted
/// (`None` = none was granted, which the end record still shows).
#[allow(clippy::too_many_arguments)]
pub fn script_spans(
    def: &PipelineDefinition,
    step: &PipelineStep,
    outcome: &ScriptRun,
    item: Option<&ItemRef>,
    run: Option<u64>,
    start_ts: String,
    ts: String,
    factory_version: &str,
) -> Vec<Span> {
    let budget = outcome.budget.as_ref();
    let end_kind = match outcome.ended {
        ScriptEnd::Finished => SCRIPT_FINISHED_KIND,
        ScriptEnd::Error => SCRIPT_ERROR_KIND,
        ScriptEnd::Budget => SCRIPT_BUDGET_KIND,
    };
    let mut start_attrs = Map::new();
    start_attrs.insert("pipeline".into(), json!(def.name));
    start_attrs.insert("step".into(), json!(step.name));
    if let Some(budget) = budget {
        start_attrs.insert("budget_seconds".into(), json!(budget.seconds));
        start_attrs.insert("budget_operations".into(), json!(budget.operations));
    }
    let started = Span::new(
        span_id(
            "spiral",
            &format!("script_started:{}:{}", def.name, step.name),
        ),
        start_ts,
        item.cloned(),
        run,
        Stage::Run,
        SCRIPT_STARTED_KIND,
        "spiral",
        factory_version,
        start_attrs,
    );
    let mut attrs = Map::new();
    attrs.insert("pipeline".into(), json!(def.name));
    attrs.insert("step".into(), json!(step.name));
    attrs.insert("status".into(), json!(status_leak_script(outcome.ended)));
    attrs.insert("passed".into(), json!(outcome.passed()));
    attrs.insert("ops_used".into(), json!(outcome.ops_used));
    attrs.insert("elapsed_s".into(), json!(outcome.elapsed_s));
    if let Some(budget) = budget {
        attrs.insert("budget_seconds".into(), json!(budget.seconds));
        attrs.insert("budget_operations".into(), json!(budget.operations));
    }
    if let Some(message) = &outcome.outcome.message {
        attrs.insert("message".into(), json!(message));
    }
    if outcome.ended == ScriptEnd::Budget {
        match budget {
            Some(b) => attrs.insert(
                "exhausted".into(),
                json!(if outcome.elapsed_s >= b.seconds {
                    "seconds"
                } else {
                    "operations"
                }),
            ),
            None => attrs.insert("exhausted".into(), json!("unknown")),
        };
    }
    let ended = Span::new(
        span_id(
            "spiral",
            &format!(
                "script_{}:{}:{}",
                status_leak_script(outcome.ended),
                def.name,
                step.name
            ),
        ),
        ts,
        item.cloned(),
        run,
        Stage::Run,
        end_kind,
        "spiral",
        factory_version,
        attrs,
    );
    vec![started, ended]
}

/// The status word one script end stamps (`finished`/`error`/
/// `budget_exhausted`) — the span's `attrs.status`, and the raw span
/// id's seed.
fn status_leak_script(ended: ScriptEnd) -> &'static str {
    match ended {
        ScriptEnd::Finished => "finished",
        ScriptEnd::Error => "error",
        ScriptEnd::Budget => "budget_exhausted",
    }
}

/// One top-level step's outcome span (issue #206): kind
/// [`PIPELINE_STEP_KIND`], stage [`Stage::Run`], the step's name and
/// kind in the attrs.
#[allow(clippy::too_many_arguments)]
fn step_span(
    def: &PipelineDefinition,
    step: &PipelineStep,
    outcome: &ChildOutcome,
    item: Option<&ItemRef>,
    run: Option<u64>,
    ts: String,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("pipeline".into(), json!(def.name));
    attrs.insert("step".into(), json!(step.name));
    attrs.insert("kind".into(), json!(step.kind));
    attrs.insert("passed".into(), json!(outcome.ran && outcome.pass));
    let raw = format!(
        "pipeline_step:{}:{}:{}",
        def.name,
        step.name,
        outcome.ran && outcome.pass
    );
    Span::new(
        span_id("spiral", &raw),
        ts,
        item.cloned(),
        run,
        Stage::Run,
        PIPELINE_STEP_KIND,
        "spiral",
        factory_version,
        attrs,
    )
}

/// One loop iteration's span: kind [`PIPELINE_LOOP_KIND`], stage
/// [`Stage::Run`], the loop's identity and the iteration index as
/// `attrs.iteration` — the metadata every live reader names.
#[allow(clippy::too_many_arguments)]
fn loop_span(
    def: &PipelineDefinition,
    step: &PipelineStep,
    iteration: u32,
    status: &str,
    ok: bool,
    max: u32,
    break_when: &Option<BreakWhen>,
    outcomes: &[ChildOutcome],
    elapsed_s: f64,
    item: Option<&ItemRef>,
    run: Option<u64>,
    ts: String,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("pipeline".into(), json!(def.name));
    attrs.insert("loop".into(), json!(step.name));
    attrs.insert("iteration".into(), json!(iteration));
    attrs.insert("status".into(), json!(status));
    attrs.insert("passed".into(), json!(ok));
    attrs.insert("max_iterations".into(), json!(max));
    attrs.insert(
        "passed_children".into(),
        json!(outcomes.iter().filter(|o| o.ran && o.pass).count()),
    );
    attrs.insert(
        "failed_children".into(),
        json!(outcomes.iter().filter(|o| o.ran && !o.pass).count()),
    );
    // A stopping iteration carries its reason: the executor's note
    // behind an unsupported action or a refused check — the trace's
    // answer to "why did this stop".
    if let Some(message) = outcomes.iter().find_map(|outcome| {
        outcome
            .message
            .as_deref()
            .filter(|_| !outcome.ran || !outcome.pass)
    }) {
        attrs.insert("message".into(), json!(message));
    }
    if let Some(when) = break_when {
        attrs.insert("break_when".into(), json!(when.summary()));
    }
    if elapsed_s.is_finite() && elapsed_s >= 0.0 {
        attrs.insert("elapsed_s".into(), json!(elapsed_s));
    }
    let raw = format!(
        "pipeline_loop:{}:{}:{iteration}:{status}",
        def.name, step.name
    );
    Span::new(
        span_id("spiral", &raw),
        ts,
        item.cloned(),
        run,
        Stage::Run,
        PIPELINE_LOOP_KIND,
        "spiral",
        factory_version,
        attrs,
    )
}

// ------------------------------------------------------------------ live

/// One in-flight or finished loop, as the live fold reads it (issue
/// #206): the loop's identity, the current iteration index, the break
/// condition, the elapsed time and the span status.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveLoop {
    /// The pipeline definition the span stamps (`attrs.pipeline`).
    pub pipeline: String,
    /// The loop step's name.
    pub loop_name: String,
    /// The work item the loop belongs to, when any.
    pub item: Option<String>,
    /// The run the loop belongs to, when any.
    pub run: Option<u64>,
    /// The newest iteration index the trace holds.
    pub iteration: u32,
    /// The newest iteration span's status: `ran` while in flight;
    /// `broke_*`, `exhausted`, `gate_rejected` or `failed` when
    /// stopped.
    pub status: String,
    /// The break condition's summary, as the spans stamp it.
    pub break_when: Option<String>,
    /// Seconds from the first in-flight span to `now_s` while the loop
    /// runs; the stopping iteration's recorded elapsed when done.
    pub elapsed_s: f64,
    /// Whether the loop has stopped (a break, the cap, a gate or a
    /// failure).
    pub done: bool,
}

/// Fold the trace's [`PIPELINE_LOOP_KIND`] spans into the live loop
/// states (issue #206 item 11): the newest span per
/// (pipeline, item, run, loop) decides the iteration and status; the
/// elapsed time runs from the group's first span. `now_s` pins the
/// clock (the endpoints take `?now=`; the wall clock otherwise).
pub fn live_loops(spans: &[Span], now_s: f64) -> Vec<LiveLoop> {
    let mut groups: BTreeMap<(String, String, Option<u64>, String), Vec<&Span>> = BTreeMap::new();
    for span in spans.iter().filter(|span| span.kind == PIPELINE_LOOP_KIND) {
        let pipeline = span
            .attrs
            .get("pipeline")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let loop_name = span
            .attrs
            .get("loop")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let item = span
            .item
            .as_ref()
            .map(std::string::ToString::to_string)
            .unwrap_or_default();
        groups
            .entry((pipeline, item, span.run, loop_name))
            .or_default()
            .push(span);
    }
    let mut live = Vec::new();
    for ((pipeline, item, run, loop_name), group) in groups {
        let first = group.first().expect("non-empty group");
        let last = group.last().expect("non-empty group");
        let status = last
            .attrs
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("ran")
            .to_string();
        let done = status != "ran";
        // The stopping iterations record their own elapsed; an
        // in-flight loop's elapsed runs to `now_s`.
        let recorded = last
            .attrs
            .get("elapsed_s")
            .and_then(Value::as_f64)
            .unwrap_or_default();
        let started = to_epoch(&json!(first.ts.clone())).unwrap_or_default();
        let elapsed_s = if done {
            recorded
        } else {
            (now_s - started).max(0.0)
        };
        live.push(LiveLoop {
            pipeline,
            loop_name,
            item: (!item.is_empty()).then_some(item),
            run,
            iteration: last
                .attrs
                .get("iteration")
                .and_then(Value::as_u64)
                .unwrap_or_default() as u32,
            status,
            break_when: last
                .attrs
                .get("break_when")
                .and_then(Value::as_str)
                .map(str::to_string),
            elapsed_s,
            done,
        });
    }
    live
}
