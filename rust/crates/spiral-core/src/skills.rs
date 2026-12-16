//! spiral_core::skills — the skill and principle definitions with the
//! selection router (issue #153).
//!
//! Three layers, all data:
//!
//!   - [`Principle`], one concise engineering principle — a declarative
//!     statement about quality, safety and correctness, loaded at agent
//!     startup and injected as context, never a procedure;
//!   - [`SkillDefinition`], one named, structured skill — a description,
//!     selection criteria ([`SkillCondition`]) and stop rules
//!     ([`StopRule`]), each field required in the schema (a skill without
//!     selection criteria is never registered; a skill without stop rules
//!     never registers either, so an agent can never churn on it);
//!   - [`select_skill`], the router: it evaluates the registry in
//!     priority order against one work item's [`SkillInput`] and returns
//!     the first match ([`SkillDecision`]) — or nothing, and an ambiguous
//!     match (two same-priority skills both matching) is rejected, never
//!     guessed.
//!
//! A matched skill's stop rules are judged on the same input: a rule that
//! already fires (no acceptance criteria exist, a run ceiling was reached,
//! the item reached a settled state) halts the selection — the agent stops
//! before working, the unproductive loop the issue names is closed by
//! construction.
//!
//! The definition files live beside the build definition
//! (`factory/principles/` and `factory/skills/`, TOML), so they version
//! with it: a selection's span ([`SKILL_DECISION_KIND`]) stamps the
//! skill's own `version` field and the factory version at selection time.
//!
//! Pure: takes data and returns data. No file is read here; the file side
//! lives in `spiral_store::factory_files` (ADR-0001 D2).

use crate::context::{ContextEnvelope, PrincipleNote, SkillNote};
use crate::runner::RUNNER_SOURCE;
use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map};

/// The principle file's schema version (issue #153). A reader built for
/// this schema refuses a file that claims a different one.
pub const PRINCIPLE_SCHEMA: u64 = 1;

/// The skill file's schema version (issue #153).
pub const SKILL_SCHEMA: u64 = 1;

/// The kind of the span that records what the router decided at a
/// dispatch (issue #153). Unknown to the fold: it changes no state —
/// the decision is observability, the outcome rides the envelope.
pub const SKILL_DECISION_KIND: &str = "skill_decision";

/// The longest principle statement the schema accepts (issue #153): a
/// principle is a short paragraph, not a procedure — anything longer
/// reads as a workflow step and the conflation guard rejects it.
pub const PRINCIPLE_MAX_CHARS: usize = 600;

// ----------------------------------------------------------- principles

/// One engineering principle (issue #153): a single declarative
/// statement, its own file, its own version. Deserialization is strict
/// (`deny_unknown_fields`) — a principle carrying skill machinery
/// (`selection`, `stop_rules`) is rejected, the conflation guard's
/// schema side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Principle {
    /// The schema version; must be [`PRINCIPLE_SCHEMA`].
    pub schema: u64,
    /// The principle's unique id, a lowercase slug (`p-001`).
    pub id: String,
    /// The principle's version, stamped on the injections.
    pub version: u64,
    /// The statement: one short paragraph, declarative.
    pub statement: String,
}

impl Principle {
    /// The principle one TOML file describes, validated against the
    /// schema. Every missing field, unknown key, wrong version, empty
    /// statement and oversized statement is an error with the field
    /// named — the validator rejects, never repairs.
    pub fn parse(text: &str) -> Result<Principle, String> {
        let principle: Principle =
            toml::from_str(text).map_err(|e| format!("principle does not parse: {e}"))?;
        principle.validate()?;
        Ok(principle)
    }

    /// The schema checks beyond deserialization.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != PRINCIPLE_SCHEMA {
            return Err(format!(
                "principle {}: schema is {}, this reader is built for {}",
                self.id, self.schema, PRINCIPLE_SCHEMA
            ));
        }
        if !valid_slug(&self.id) {
            return Err(format!(
                "principle id {:?} is not a lowercase slug ([a-z0-9-])",
                self.id
            ));
        }
        if self.version == 0 {
            return Err(format!("principle {}: version must be at least 1", self.id));
        }
        let statement = self.statement.trim();
        if statement.is_empty() {
            return Err(format!("principle {}: statement is empty", self.id));
        }
        if statement.chars().count() > PRINCIPLE_MAX_CHARS {
            return Err(format!(
                "principle {}: the statement is {} characters, a principle \
                 stays under {PRINCIPLE_MAX_CHARS} (a paragraph, not a \
                 procedure)",
                self.id,
                statement.chars().count()
            ));
        }
        Ok(())
    }
}

// --------------------------------------------------------------- skills

/// One skill definition (issue #153): the four required fields the issue
/// names — a name, a description, selection criteria and stop rules —
/// plus the version every definition carries. `priority` orders the
/// router: the lower number is evaluated first. Strict keys; a skill
/// carrying a principle's `statement` key is rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillDefinition {
    /// The schema version; must be [`SKILL_SCHEMA`].
    pub schema: u64,
    /// The skill's unique name, a lowercase slug (`plan-feature`).
    pub name: String,
    /// The skill's version — the stamp a selection span records, so a
    /// later redefinition never rewrites what an older decision meant.
    pub version: u64,
    /// The router's precedence: lower numbers are evaluated first.
    pub priority: i64,
    /// What the skill is for, one sentence to one paragraph.
    pub description: String,
    /// When this skill applies to a work item; the list may not be
    /// empty — a skill without selection criteria is never registered
    /// (the pitfall: an arbitrary or never-chosen skill).
    #[serde(default)]
    pub selection: Vec<SkillCondition>,
    /// When the agent must stop on this skill; the list may not be
    /// empty — a skill without stop rules is never registered (the
    /// pitfall: unbounded churn).
    #[serde(default)]
    pub stop_rules: Vec<StopRule>,
}

impl SkillDefinition {
    /// The skill one TOML file describes, validated against the schema.
    /// Missing required fields, unknown keys, wrong versions, an empty
    /// selection list and an empty stop-rule list are all rejections.
    pub fn parse(text: &str) -> Result<SkillDefinition, String> {
        let skill: SkillDefinition =
            toml::from_str(text).map_err(|e| format!("skill does not parse: {e}"))?;
        skill.validate()?;
        Ok(skill)
    }

    /// The schema checks beyond deserialization.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != SKILL_SCHEMA {
            return Err(format!(
                "skill {}: schema is {}, this reader is built for {}",
                self.name, self.schema, SKILL_SCHEMA
            ));
        }
        if !valid_slug(&self.name) {
            return Err(format!(
                "skill name {:?} is not a lowercase slug ([a-z0-9-])",
                self.name
            ));
        }
        if self.version == 0 {
            return Err(format!("skill {}: version must be at least 1", self.name));
        }
        if self.description.trim().is_empty() {
            return Err(format!("skill {}: description is empty", self.name));
        }
        if self.selection.is_empty() {
            return Err(format!(
                "skill {}: selection criteria are empty — a skill without \
                 explicit selection criteria is chosen arbitrarily or not \
                 at all (issue #153, pitfall 2)",
                self.name
            ));
        }
        for (index, condition) in self.selection.iter().enumerate() {
            condition
                .validate()
                .map_err(|e| format!("skill {}: selection {index}: {e}", self.name))?;
        }
        if self.stop_rules.is_empty() {
            return Err(format!(
                "skill {}: stop rules are empty — a skill without stop \
                 rules lets agents churn indefinitely (issue #153, pitfall 3)",
                self.name
            ));
        }
        for (index, rule) in self.stop_rules.iter().enumerate() {
            rule.validate()
                .map_err(|e| format!("skill {}: stop rule {index}: {e}", self.name))?;
        }
        Ok(())
    }
}

/// One selection criterion (issue #153): the conditions under which a
/// skill should be chosen for a work item. Every named term must hold;
/// naming none is rejected (a term-less condition would match every
/// item). The five matchable terms are the work item's state and
/// metadata the router receives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct SkillCondition {
    /// The item's folded lifecycle state, lowercase snake_case
    /// (`queued`, `building`, …).
    pub state: Option<String>,
    /// The item carries this label.
    pub label: Option<String>,
    /// The title contains this text, case-insensitive.
    pub title_contains: Option<String>,
    /// The event action that queued the item (`opened`, `created`, …).
    pub action: Option<String>,
}

impl SkillCondition {
    /// The condition names at least one term, and every named term is
    /// non-empty.
    pub fn validate(&self) -> Result<(), String> {
        let named: [(&str, Option<&str>); 4] = [
            ("state", self.state.as_deref()),
            ("label", self.label.as_deref()),
            ("title_contains", self.title_contains.as_deref()),
            ("action", self.action.as_deref()),
        ];
        if named.iter().all(|(_, value)| value.is_none()) {
            return Err("names no term — a term-less condition matches every item, \
                 the ambiguity the router must reject"
                .into());
        }
        for (field, value) in named.into_iter() {
            if let Some(value) = value {
                if value.trim().is_empty() {
                    return Err(format!("empty {field} term"));
                }
            }
        }
        Ok(())
    }

    /// Whether the condition holds for `input`: every named term holds
    /// (unnamed terms are skipped).
    fn matches(&self, input: &SkillInput) -> bool {
        if let Some(state) = self.state.as_deref() {
            if input.state != Some(state) {
                return false;
            }
        }
        if let Some(label) = self.label.as_deref() {
            if !input.labels.iter().any(|one| one == label) {
                return false;
            }
        }
        if let Some(needle) = self.title_contains.as_deref() {
            if !input.title.to_lowercase().contains(&needle.to_lowercase()) {
                return false;
            }
        }
        if let Some(action) = self.action.as_deref() {
            if input.action != action {
                return false;
            }
        }
        true
    }
}

/// One stop rule (issue #153): the condition under which the agent
/// halts on a skill. Exactly one of the three rules is named — a rule
/// naming none is rejected, and two names together are ambiguous.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct StopRule {
    /// Halt once the item has reached this many runs (the run-count
    /// ceiling a skill may spend).
    pub runs_reached: Option<u64>,
    /// Halt when the item carries no acceptance criteria — there is no
    /// concrete, verifiable improvement criterion, so there is no
    /// qualifying work (the unbounded self-improvement gate).
    pub no_criteria: bool,
    /// Halt when the item's folded state reached one of these settled
    /// states (`merged`, `closed`, …).
    pub states: Option<Vec<String>>,
}

impl StopRule {
    /// The rule names exactly one condition, and the named one is
    /// non-empty.
    pub fn validate(&self) -> Result<(), String> {
        let named = self.runs_reached.is_some() || self.no_criteria || self.states.is_some();
        let named_twice = (self.runs_reached.is_some() && self.no_criteria)
            || (self.runs_reached.is_some() && self.states.is_some())
            || (self.no_criteria && self.states.is_some());
        if named_twice {
            return Err("names more than one condition — a halt reason must \
                        be one readable rule"
                .into());
        }
        if !named {
            return Err("names no condition — a stop rule that never fires \
                        is no stop rule"
                .into());
        }
        if let Some(states) = self.states.as_ref() {
            if states.is_empty() || states.iter().any(|state| state.trim().is_empty()) {
                return Err("states is empty or carries an empty state name".into());
            }
        }
        Ok(())
    }

    /// The lowercase display name of the rule, the span's `rule`
    /// attribute and the envelope's stop-rule note.
    pub fn reason(&self) -> String {
        match self {
            StopRule {
                runs_reached: Some(n),
                ..
            } => format!("runs_reached({n})"),
            StopRule {
                no_criteria: true, ..
            } => "no_criteria".into(),
            StopRule {
                states: Some(states),
                ..
            } => format!("state({})", states.join("|")),
            StopRule { .. } => "unknown".into(),
        }
    }

    /// Whether the rule fires for `input`.
    fn fires(&self, input: &SkillInput) -> bool {
        match self {
            StopRule {
                runs_reached: Some(reached),
                ..
            } => input.runs >= *reached as usize,
            StopRule {
                no_criteria: true, ..
            } => input.criteria == 0,
            StopRule {
                states: Some(states),
                ..
            } => states
                .iter()
                .any(|state| input.state == Some(state.as_str())),
            StopRule { .. } => false,
        }
    }
}

// ---------------------------------------------------------------- input

/// The skill and principle definitions one startup carries (issue #153):
/// the two registries as data. The default carries no skills and no
/// principles — the factory without the directories routes nothing and
/// injects nothing, and runs proceed exactly as before.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillSet {
    /// The registered skills, file order.
    pub skills: Vec<SkillDefinition>,
    /// The registered principles, file order.
    pub principles: Vec<Principle>,
}

/// One work item's routing material (issue #153): the state and the
/// metadata the router selects against — the folded lifecycle state, the
/// queued event's labels, the title and action, the item's criteria
/// count and the folded run count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInput<'a> {
    /// The folded lifecycle state, lowercase snake_case; none before
    /// the item's first state-setting span.
    pub state: Option<&'a str>,
    /// The queued event's label names.
    pub labels: &'a [String],
    /// The issue title.
    pub title: &'a str,
    /// The subscribed event action.
    pub action: &'a str,
    /// How many acceptance criteria the item body declares (the
    /// qualitative-gate side of the stop rules).
    pub criteria: usize,
    /// How many runs the item has had so far.
    pub runs: usize,
}

impl<'a> SkillInput<'a> {
    /// The empty input: no state, no labels, no title, no action, no
    /// criteria, no runs.
    pub fn empty() -> SkillInput<'a> {
        SkillInput {
            state: None,
            labels: &[],
            title: "",
            action: "",
            criteria: 0,
            runs: 0,
        }
    }
}

// -------------------------------------------------------------- routing

/// What the router decided (issue #153): the outcome the span records
/// and the envelope carries. `None` names its reason when the match was
/// ambiguous — the router rejects, never guesses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillDecision {
    /// A skill matched, no stop rule fired — its note rides the
    /// envelope.
    Selected {
        /// The matched skill's name.
        name: String,
        /// The matched skill's version, the span's stamp.
        version: u64,
        /// The skill's description.
        description: String,
        /// The matched condition's index in the skill's selection list.
        condition: usize,
        /// The stop rules, named as their reasons (the agent watches
        /// these during the run).
        stop_rules: Vec<String>,
    },
    /// A skill matched, but a stop rule fires already — the agent halts
    /// before working; nothing rides the envelope.
    Halted {
        /// The matched skill's name.
        name: String,
        /// The matched skill's version.
        version: u64,
        /// The firing rule's reason text.
        rule: String,
    },
    /// Nothing matched (or the registry is empty), or the match was
    /// ambiguous and was rejected.
    None {
        /// Why nothing matched: `ambiguous` when same-priority skills
        /// matched together — the pitfall's reject-don't-guess rule.
        reason: Option<String>,
    },
}

impl SkillDecision {
    /// The decision's outcome spelling, the span's `outcome` attribute:
    /// `selected`, `halted` or `none`.
    pub fn outcome(&self) -> &'static str {
        match self {
            SkillDecision::Selected { .. } => "selected",
            SkillDecision::Halted { .. } => "halted",
            SkillDecision::None { .. } => "none",
        }
    }

    /// The decision skill's name, `none` when nothing matched.
    pub fn skill_name(&self) -> &str {
        match self {
            SkillDecision::Selected { name, .. } => name,
            SkillDecision::Halted { name, .. } => name,
            SkillDecision::None { .. } => "none",
        }
    }

    /// The decision skill's version, when one was identified — the
    /// version stamp of the selection, which a later redefinition of
    /// the same skill never rewrites.
    pub fn version(&self) -> Option<u64> {
        match self {
            SkillDecision::Selected { version, .. } => Some(*version),
            SkillDecision::Halted { version, .. } => Some(*version),
            SkillDecision::None { .. } => None,
        }
    }
}

/// The router (issue #153): register the skills, present it with what
/// the routing sees, and receive the decision.
///
/// The registry is walked in priority order — the lower `priority`
/// first, ties by name for determinism. The first skill any of whose
/// conditions holds is the match; when another skill of the same
/// priority matches too, the match is ambiguous and rejected
/// (`None { reason: Some("ambiguous") }`) — the router guesses never.
/// A match whose stop rule fires on this input is [`SkillDecision::Halted`].
pub fn select_skill(skills: &[SkillDefinition], input: &SkillInput) -> SkillDecision {
    if skills.is_empty() {
        return SkillDecision::None { reason: None };
    }
    let mut ordered: Vec<&SkillDefinition> = skills.iter().collect();
    ordered.sort_by(|left, right| {
        (left.priority, left.name.as_str()).cmp(&(right.priority, right.name.as_str()))
    });
    let matches: Vec<&&SkillDefinition> = ordered
        .iter()
        .filter(|skill| {
            skill
                .selection
                .iter()
                .any(|condition| condition.matches(input))
        })
        .collect();
    let Some(matched) = matches.first() else {
        return SkillDecision::None { reason: None };
    };
    if matches.len() > 1 && matches[1].priority == matched.priority {
        return SkillDecision::None {
            reason: Some("ambiguous".into()),
        };
    }
    if let Some(rule) = matched.stop_rules.iter().find(|rule| rule.fires(input)) {
        return SkillDecision::Halted {
            name: matched.name.clone(),
            version: matched.version,
            rule: rule.reason(),
        };
    }
    SkillDecision::Selected {
        name: matched.name.clone(),
        version: matched.version,
        description: matched.description.clone(),
        condition: matched
            .selection
            .iter()
            .position(|condition| condition.matches(input))
            .unwrap_or(0),
        stop_rules: matched.stop_rules.iter().map(StopRule::reason).collect(),
    }
}

// -------------------------------------------------------------- registry

/// The registry-level checks the file side folds into its load (issue
/// #153): every skill name and every principle id must be unique, so a
/// duplicate file never silently shadows its twin.
pub fn registry_errors(skills: &[SkillDefinition], principles: &[Principle]) -> Vec<String> {
    let mut errors = Vec::new();
    let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
    for name in duplicate_names(&names) {
        errors.push(format!("duplicate skill name {name:?}"));
    }
    let ids: Vec<&str> = principles
        .iter()
        .map(|principle| principle.id.as_str())
        .collect();
    for id in duplicate_names(&ids) {
        errors.push(format!("duplicate principle id {id:?}"));
    }
    errors
}

/// The names appearing more than once, each once.
fn duplicate_names(names: &[&str]) -> Vec<String> {
    let mut duplicates = Vec::new();
    for (index, name) in names.iter().enumerate() {
        if names[..index].contains(name) && !duplicates.iter().any(|one| one == name) {
            duplicates.push((*name).to_string());
        }
    }
    duplicates
}

// -------------------------------------------------------------- injection

/// The startup injection (issue #153): the selected skill's note and
/// the principle registry ride the agent's context envelope. A `Halted`
/// decision injects nothing — the agent halts without the skill; a
/// `None` decision injects the principles alone. The principles ride
/// whenever the startup loaded any.
pub fn inject(envelope: &mut ContextEnvelope, decision: &SkillDecision, principles: &[Principle]) {
    if let SkillDecision::Selected {
        name,
        version,
        description,
        condition,
        stop_rules,
    } = decision
    {
        envelope.skill = Some(SkillNote {
            name: name.clone(),
            version: *version,
            description: description.clone(),
            condition: *condition,
            stop_rules: stop_rules.clone(),
        });
    }
    if !principles.is_empty() {
        envelope.principles = principles
            .iter()
            .map(|principle| PrincipleNote {
                id: principle.id.clone(),
                version: principle.version,
                statement: principle.statement.clone(),
            })
            .collect();
    }
}

// ----------------------------------------------------------------- spans

/// `skill_decision` (issue #153): what the router decided at a dispatch
/// — the outcome (`selected`, `halted`, `none`), the skill and the
/// version that were active at the decision (a later redefinition never
/// rewrites this), the matched condition, the firing stop rule and the
/// reject reason. Built like the context spans ([`crate::runner`]'s
/// constructors): same source, same stage, same attribution shape.
pub fn skill_decision_span(
    item: &ItemRef,
    run: u64,
    attempt: usize,
    decision: &SkillDecision,
    ts: &str,
    factory_version: &str,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("outcome".into(), json!(decision.outcome()));
    attrs.insert("skill".into(), json!(decision.skill_name()));
    if let Some(version) = decision.version() {
        attrs.insert("version".into(), json!(version));
    }
    match decision {
        SkillDecision::Selected {
            condition,
            stop_rules,
            ..
        } => {
            attrs.insert("condition".into(), json!(condition));
            attrs.insert("stop_rules".into(), json!(stop_rules));
        }
        SkillDecision::Halted { rule, .. } => {
            attrs.insert("rule".into(), json!(rule));
        }
        SkillDecision::None { reason } => {
            if let Some(reason) = reason {
                attrs.insert("reason".into(), json!(reason));
            }
        }
    }
    let mut span = Span::new(
        span_id(
            RUNNER_SOURCE,
            &format!("skill_decision:{item}:{run}:{attempt}"),
        ),
        ts.to_string(),
        Some(item.clone()),
        Some(run),
        Stage::Build,
        SKILL_DECISION_KIND,
        RUNNER_SOURCE,
        factory_version,
        attrs,
    );
    span.origin_ticket = Some(item.to_string());
    span
}

/// Whether a name is a lowercase slug: non-empty lowercase ASCII,
/// digits and dashes, no leading or trailing dash.
fn valid_slug(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}
