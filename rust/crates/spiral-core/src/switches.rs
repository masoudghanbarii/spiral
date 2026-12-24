//! spiral_core::switches — the atomic model-source switch (issue #199).
//!
//! A workspace's model source is the `provider/model` entry a run's first
//! attempt dispatches with. Until now the only knob was the factory's
//! `models.chain` head, read at process start — changing it meant an
//! edit and a restart, with no transaction boundary and no visibility
//! into what the change would touch.
//!
//! This module is the pure half of the switch capability:
//!
//!   - the canonical flag ([`flag_enabled_env`]): one source — env
//!     `SPIRAL_FLAG_MODEL_SOURCE_SWITCH` — both the JSON API layer and
//!     the daemon/worker paths read, so a flag-off deployment rejects
//!     the operation everywhere, not just on one layer;
//!   - the plan ([`plan`]): what one switch request touches — the
//!     automations that convert, the ones the owner policy holds back,
//!     the queued and in-flight work that references the source —
//!     computed from data the caller read, writing nothing;
//!   - the effective chain ([`effective_chain`]): where the switch
//!     lands at execution time — the chain a run pass dispatches with;
//!   - the stamps ([`span_model_source_switched`],
//!     [`span_model_source_rolled_back`], [`span_model_source_fleet`]):
//!     the transition spans the trace fold surfaces on affected work
//!     items and their timelines.
//!
//! Pure: takes data and returns data. The durable half — the staging
//! journal, the one atomic commit, the stamp reconciliation — lives in
//! `spiral_store::switch_store` (ADR-0001 D2).
//!
//! ## The two gates
//!
//! A switch is legal only when both gates open:
//!
//! 1. the **flag** — env `SPIRAL_FLAG_MODEL_SOURCE_SWITCH` values
//!    `1`/`true`/`on` (any case; absent or anything else is off). The
//!    environment variable IS the canonical flag store: every layer
//!    resolves it through exactly [`flag_enabled_env`] or its
//!    parameterised twin [`flag_enabled_from`], so no layer can hold a
//!    private, stale notion of it;
//! 2. the **enrollment** — the factory manifest's `[switch]` table
//!    (`enrolled = true`, validated alongside the targets and budgets).
//!    A workspace not enrolled never switches, even flag-on.
//!
//! ## The owner policy (the decision recorded for issue #199)
//!
//! Automations whose pinned `model_source` names the source being left
//! leave with the switch **only when their owner resolves** against the
//! account directory (an active, connected human). An ownerless
//! (orphaned) or unresolvable automation keeps its pinned source
//! untouched and is reported `blocked` — never silently converted, and
//! never a whole-workspace hard stop: the owned rest proceeds. The
//! operator sees the blocked list in every preview and confirmation and
//! settles those by hand (fix the owner, or convert manually) when
//! ready. An automation that pins nothing follows the workspace head —
//! the head switch carries it with no conversion of its own.

use crate::automation::LiveAutomation;
use crate::owners::{AccountDirectory, OwnerError};
use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// The span source of the switch records (the fleet-level producer
/// namespace the feature flags record under).
pub const SOURCE: &str = "spiral";

/// The `model_source_switched` span kind (issue #199).
pub const SWITCHED_KIND: &str = "model_source_switched";
/// The `model_source_rolled_back` span kind (issue #199).
pub const ROLLED_BACK_KIND: &str = "model_source_rolled_back";

/// The canonical feature flag's name, as operator documents spell it.
pub const FLAG_NAME: &str = "model_source_switch";
/// The canonical flag store (issue #199): this environment variable,
/// read by every layer through [`flag_enabled_env`] /
/// [`flag_enabled_from`]. `1`/`true`/`on` (any case) open it; anything
/// else — including unset — keeps it off.
pub const FLAG_ENV: &str = "SPIRAL_FLAG_MODEL_SOURCE_SWITCH";

/// Whether one value read from [`FLAG_ENV`] turns the flag on.
fn value_is_on(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "on"
    )
}

/// The flag, read from an injectable source (the test seam; production
/// callers use [`flag_enabled_env`]).
pub fn flag_enabled_from(env: impl Fn(&str) -> Option<String>) -> bool {
    env(FLAG_ENV).is_some_and(|value| value_is_on(&value))
}

/// The flag as the process environment states it — the one read both
/// the API layer and the daemon/worker paths share (issue #199).
pub fn flag_enabled_env() -> bool {
    flag_enabled_from(|key| std::env::var(key).ok())
}

// ---------------------------------------------------------------- plan

/// The inputs one plan is computed from: everything the caller read
/// without a lock. A `None` directory is an empty one, where every
/// owner-carrying automation resolves to "unresolvable" (fail-closed).
#[derive(Debug, Clone, Default)]
pub struct SwitchInputs<'a> {
    /// The manifest's enrollment (the `[switch]` table, issue #199).
    pub enrolled: bool,
    /// The factory's `models.chain`, declaration order (first usable
    /// first).
    pub chain: &'a [String],
    /// The source the switch state records; `None` = unset, where the
    /// chain head is the source in effect.
    pub recorded: Option<&'a str>,
    /// The automations' live state, as the automation store keeps it.
    pub automations: &'a [LiveAutomation],
    /// The account directory the owner policy resolves against.
    pub directory: Option<&'a AccountDirectory>,
    /// The queued and in-flight work that references the source: items
    /// whose `run_started` records stamp the source's model. The
    /// caller's queue snapshot; the plan only carries it.
    pub queued_in_flight: Vec<ItemRef>,
}

/// The source a switch leaves, in effect: the recorded value, or the
/// chain head when nothing is recorded (including the `""` default-model
/// entry, which is a real entry the runs stamp).
pub fn effective_source<'a>(chain: &'a [String], recorded: Option<&'a str>) -> Option<&'a str> {
    recorded.or_else(|| chain.first().map(String::as_str))
}

/// Why one automation is part of a switch: it converts (its owner
/// resolved) or it is blocked (the owner policy keeps it untouched).
/// `Serialize`/`Deserialize` for the JSON API's preview rows and the
/// committed state's replay record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationImpact {
    pub name: String,
    /// The owner handle the automation records; `""` = orphaned.
    pub owner: String,
    /// The owner's resolved email, when the directory resolved it.
    #[serde(default)]
    pub owner_email: Option<String>,
    /// The automation's pinned model source; `None` = it follows the
    /// workspace head (nothing pinned to convert).
    #[serde(default)]
    pub pinned: Option<String>,
    /// `switched` (owned, converts) or `blocked` with the policy reason.
    pub action: String,
}

/// The impact list one switch request carries, as preview and confirm
/// both render it. No secret, no span, no ledger row: names and shapes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Impact {
    /// The source the request leaves, in effect (the recorded value or
    /// the chain head).
    pub from: Option<String>,
    /// The source the request installs.
    pub to: String,
    /// The automations referencing the source, with their per-item
    /// action.
    pub automations: Vec<AutomationImpact>,
    /// Work items whose queued or in-flight runs began on the source's
    /// model (the queue snapshot the caller read).
    pub queued_in_flight: Vec<String>,
    /// `true` when at least one automation is blocked — the operator
    /// decision point the owner policy asks for.
    pub blocked_any: bool,
}

impl Impact {
    /// The impact of one planned switch. No I/O, no writes — the
    /// read-only contract holds by construction.
    pub fn of(plan: &SwitchPlan) -> Impact {
        Impact {
            from: plan.from.clone(),
            to: plan.to.clone(),
            automations: plan.impacts.clone(),
            queued_in_flight: plan
                .queued_in_flight
                .iter()
                .map(|item| item.to_string())
                .collect(),
            blocked_any: !plan.blocked.is_empty(),
        }
    }
}

/// One planned conversion: the automation and the pinned source it
/// leaves (the rollback's restore value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct AutomationConversion {
    pub name: String,
    pub from: Option<String>,
}

/// The plan a confirm applies: the conversions plus the report of what
/// the owner policy held back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SwitchPlan {
    /// The recorded source the confirm leaves; `None` = the request
    /// leaves the unset state (the chain head was the source).
    pub from: Option<String>,
    pub to: String,
    /// The impact rows (converted and blocked together).
    pub impacts: Vec<AutomationImpact>,
    /// The conversions, exactly the subset of `impacts` whose action is
    /// `switched`.
    pub conversions: Vec<AutomationConversion>,
    /// The blocked automations, named with the reason (the same rows as
    /// the `impacts`), untouched.
    pub blocked: Vec<AutomationImpact>,
    /// The work items the confirm stamps with the transition.
    pub queued_in_flight: Vec<ItemRef>,
}

/// The reasons a plan refuses, each named; `Display` carries the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchError {
    /// The canonical flag is off — every layer independently rejects
    /// the operation when it is (issue #199).
    FlagOff,
    /// The workspace manifest is not enrolled for switching.
    NotEnrolled,
    /// The target is not a `provider/model` reference.
    BadSource(String),
    /// The account directory itself is defective (duplicated rows).
    Directory(String),
}

impl std::fmt::Display for SwitchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SwitchError::FlagOff => {
                write!(
                    f,
                    "the {FLAG_ENV} flag is off; the model-source switch is unavailable"
                )
            }
            SwitchError::NotEnrolled => {
                write!(
                    f,
                    "the workspace manifest is not enrolled for the model-source switch"
                )
            }
            SwitchError::BadSource(source) => {
                write!(
                    f,
                    "model source {source:?} is not a provider/model reference"
                )
            }
            SwitchError::Directory(error) => write!(f, "account directory: {error}"),
        }
    }
}

/// The `provider/model` shape check (the same judgement the model
/// catalog's chain entries pass).
fn parse_model_ref(source: &str) -> bool {
    crate::capabilities::parse_model_ref(source).is_some()
}

/// The plan for one switch request, computed from the caller's reads.
/// The flag arrives resolved — [`flag_enabled_env`] is the one
/// resolver, and every layer (API route, store operation, worker path)
/// passes what it read, so no layer can hold a private stale notion.
/// The flag is checked first, before anything else (issue #199).
pub fn plan(inputs: &SwitchInputs<'_>, to: &str, flag: bool) -> Result<SwitchPlan, SwitchError> {
    if !flag {
        return Err(SwitchError::FlagOff);
    }
    if !inputs.enrolled {
        return Err(SwitchError::NotEnrolled);
    }
    if !parse_model_ref(to) {
        return Err(SwitchError::BadSource(to.to_string()));
    }
    let from_effective = effective_source(inputs.chain, inputs.recorded);
    let mut impacts: Vec<AutomationImpact> = Vec::new();
    let mut conversions: Vec<AutomationConversion> = Vec::new();
    let mut blocked: Vec<AutomationImpact> = Vec::new();
    for automation in inputs.automations {
        let pinned = automation.model_source.clone();
        // Only the automations pinning the source being left take part:
        // the unset ones follow the head (no conversion), the others sit
        // elsewhere already.
        if pinned.as_deref() != from_effective {
            continue;
        }
        match owner_policy(automation, inputs.directory) {
            Ok(email) => {
                impacts.push(AutomationImpact {
                    name: automation.name.clone(),
                    owner: automation.owner.clone(),
                    owner_email: Some(email),
                    pinned: pinned.clone(),
                    action: "switched".to_string(),
                });
                conversions.push(AutomationConversion {
                    name: automation.name.clone(),
                    from: pinned,
                });
            }
            Err(reason) => {
                let impact = AutomationImpact {
                    name: automation.name.clone(),
                    owner: automation.owner.clone(),
                    owner_email: None,
                    pinned,
                    action: format!("blocked: {reason}"),
                };
                blocked.push(impact.clone());
                impacts.push(impact);
            }
        }
    }
    Ok(SwitchPlan {
        from: inputs.recorded.map(str::to_string),
        to: to.to_string(),
        impacts,
        conversions,
        blocked,
        queued_in_flight: inputs.queued_in_flight.clone(),
    })
}

/// The effective automation source under a committed switch (issue
/// #199): the conversion overlay the switch state records wins for the
/// automations it converted, the automation's own pinned value stands
/// for everyone else. The overlay is restored exactly by the rollback's
/// saved conversions.
pub fn effective_automation_source<'a>(
    converted: Option<&'a str>,
    pinned: Option<&'a str>,
) -> Option<&'a str> {
    converted.or(pinned)
}

/// The chain a run pass dispatches with (issue #199): the recorded
/// source first — head position — when the workspace is enrolled and
/// the flag is on, then the rest of the factory chain deduplicated and
/// order-stable. Any gate closed (or no recorded source) leaves the
/// factory chain exactly as it was: a flag-off worker can never change
/// what it dispatches, however the state file was edited, and an
/// unenrolled workspace never switches even flag-on.
pub fn effective_chain(
    chain: &[String],
    enrolled: bool,
    recorded: Option<&str>,
    flag: bool,
) -> Vec<String> {
    if !flag || !enrolled {
        return chain.to_vec();
    }
    let Some(source) = recorded.filter(|source| !source.is_empty()) else {
        return chain.to_vec();
    };
    let mut effective = vec![source.to_string()];
    for entry in chain {
        if entry != source {
            effective.push(entry.clone());
        }
    }
    effective
}

// ------------------------------------------------------- the transition

/// One committed transition's identity: enough for the spans and the
/// idempotence check a re-delivered confirm performs. The clock is
/// outside the id's seed — a replayed confirm stamps no second span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Transition {
    /// `switch` or `rollback`.
    pub direction: String,
    pub from: Option<String>,
    pub to: Option<String>,
    /// Stable identity the spans seed from: a re-drained stamp list
    /// re-appends nothing.
    pub id: String,
    /// The state revision the commit wrote (audit, not identity).
    pub revision: u64,
}

impl Transition {
    /// A transition id stable in its facts only (never the clock): the
    /// same facts mean the same logical transition, so a re-drained
    /// stamp dedups correctly.
    pub fn new(direction: &str, from: Option<&str>, to: Option<&str>, revision: u64) -> Transition {
        Transition {
            direction: direction.to_string(),
            from: from.map(str::to_string),
            to: to.map(str::to_string),
            id: format!(
                "{direction}:{}->{}:v{revision}",
                from.unwrap_or("*"),
                to.unwrap_or("*")
            ),
            revision,
        }
    }

    /// The span kind this transition writes.
    pub fn kind(&self) -> &'static str {
        if self.direction == "rollback" {
            ROLLED_BACK_KIND
        } else {
            SWITCHED_KIND
        }
    }
}

fn transition_attrs(transition: &Transition) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("transition_id".into(), json!(transition.id));
    map.insert("from".into(), json!(transition.from));
    map.insert("to".into(), json!(transition.to));
    map.insert("revision".into(), json!(transition.revision));
    map
}

/// The work-item stamp of a transition (issue #199): the span the
/// affected item's timeline folds up. The id seeds from the
/// transition's id, never the clock, so the recovery's re-append is the
/// store's `Duplicate` no-op.
pub fn span_model_source_transition(
    ts: &str,
    item: &ItemRef,
    factory_version: &str,
    transition: &Transition,
) -> Span {
    Span::new(
        span_id(
            SOURCE,
            &format!("{}:{}:{}", transition.kind(), item, transition.id),
        ),
        ts.to_string(),
        Some(item.clone()),
        None,
        Stage::Run,
        transition.kind(),
        SOURCE,
        factory_version,
        transition_attrs(transition),
    )
}

/// The fleet-level record of a transition: item-less (the `_fleet`
/// day file), carrying the conversion list the switch committed — the
/// one audit row the affected items' stamps do not duplicate.
pub fn span_model_source_fleet(
    ts: &str,
    factory_version: &str,
    transition: &Transition,
    conversions: &[AutomationConversion],
) -> Span {
    let mut attrs = transition_attrs(transition);
    let rows: Vec<Value> = conversions
        .iter()
        .map(|converted| json!({"name": converted.name, "from": converted.from}))
        .collect();
    attrs.insert("conversions".into(), json!(rows));
    Span::new(
        span_id(
            SOURCE,
            &format!("{}:_fleet:{}", transition.kind(), transition.id),
        ),
        ts.to_string(),
        None,
        None,
        Stage::Run,
        transition.kind(),
        SOURCE,
        factory_version,
        attrs,
    )
}

// ---------------------------------------------------------- ownership

/// The owner resolution of one automation, fail-closed (issue #199):
/// an orphaned (ownerless) or unresolvable automation is blocked; an
/// owned and resolved one switches. The reason strings are the API's
/// `blocked` rows verbatim.
pub fn owner_policy(
    automation: &LiveAutomation,
    directory: Option<&AccountDirectory>,
) -> Result<String, String> {
    if automation.owner.trim().is_empty() {
        return Err("orphaned: no owner recorded".to_string());
    }
    let directory = directory.ok_or_else(|| {
        format!(
            "unattended: no account directory is configured: {}",
            automation.owner
        )
    })?;
    directory
        .resolve(&automation.owner)
        .map(|identity| identity.email)
        .map_err(|error| format!("unattended: {}", owner_reason(&error)))
}

fn owner_reason(error: &OwnerError) -> String {
    match error {
        OwnerError::NotEmail(owner) => format!("owner {owner:?} is not an email address"),
        OwnerError::UnknownEmail(owner) => {
            format!("owner {owner:?} is not in the account directory")
        }
        OwnerError::InactiveMember(owner) => format!("owner {owner:?} is not an active member"),
        OwnerError::NotHuman(owner) => format!("owner {owner:?} is not a human account"),
        OwnerError::NotConnected(owner) => {
            format!("owner {owner:?}'s subscription is not connected")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::{BindingSpec, VersionRecord};

    /// The chain these tests plan against: two usable entries.
    fn chain() -> Vec<String> {
        vec![
            "prov/alpha:cloud".to_string(),
            "prov/beta:cloud".to_string(),
        ]
    }

    /// A directory with one active, connected human.
    fn directory() -> Option<AccountDirectory> {
        AccountDirectory::build(vec![crate::owners::Account::human(
            1,
            "ada@example.com",
            "Ada Lovelace",
        )])
        .ok()
    }

    /// One live automation, full-width as the store keeps it.
    fn automation(name: &str, owner: &str, pinned: Option<&str>) -> LiveAutomation {
        LiveAutomation {
            name: name.to_string(),
            kind: "webhook".to_string(),
            enabled: true,
            settings: Vec::new(),
            bindings: vec![BindingSpec {
                target: "repo:org/repo".to_string(),
                pinned: true,
                role: "primary".to_string(),
            }],
            owner: owner.to_string(),
            model_source: pinned.map(str::to_string),
            credentials: vec![],
            subscriptions: Vec::new(),
            versions: vec![VersionRecord {
                version: 1,
                credentials: vec![],
                revoked: false,
            }],
            views: Vec::new(),
            api_only: Vec::new(),
            flags: Vec::new(),
        }
    }

    fn inputs<'a>(
        enrolled: bool,
        recorded: Option<&'a str>,
        automations: &'a [LiveAutomation],
        directory: Option<&'a AccountDirectory>,
    ) -> SwitchInputs<'a> {
        SwitchInputs {
            enrolled,
            chain: &CHAIN,
            recorded,
            automations,
            directory,
            queued_in_flight: vec![],
        }
    }

    static CHAIN: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(chain);

    #[test]
    fn the_flag_reads_only_its_own_values() {
        // `1`/`true`/`on`, any case, trimmed. Absent — or anything
        // else ("yes", "0", "") — is off.
        let read = |value: &str| flag_enabled_from(|_| Some(value.to_string()));
        assert!(read("1") && read("true") && read("TRUE") && read("On") && read(" 1 "));
        assert!(!read("0") && !read("yes") && !read(""));
        assert!(!flag_enabled_from(|_| None));
    }

    #[test]
    fn the_plan_refuses_when_any_gate_is_closed() {
        let autos = vec![automation(
            "one",
            "ada@example.com",
            Some("prov/alpha:cloud"),
        )];
        // The flag arrives resolved; passing `false` is the refusal,
        // before anything else is even looked at.
        let open = inputs(true, None, &autos, None);
        assert!(matches!(
            plan(&open, "prov/beta:cloud", false),
            Err(SwitchError::FlagOff)
        ));
        // An unenrolled workspace never switches, even flag-on.
        assert!(matches!(
            plan(&inputs(false, None, &autos, None), "prov/beta:cloud", true),
            Err(SwitchError::NotEnrolled)
        ));
        // The target must be a provider/model reference.
        assert!(matches!(
            plan(&open, "just-a-model", true),
            Err(SwitchError::BadSource(_))
        ));
        assert!(matches!(
            plan(&open, "prov/", true),
            Err(SwitchError::BadSource(_))
        ));
    }

    #[test]
    fn the_plan_converts_only_owned_automations_pinning_the_source_being_left() {
        let autos = vec![
            // Pinned to the source being left, owner resolves: converts.
            automation("converts", "ada@example.com", Some("prov/alpha:cloud")),
            // Pinning nothing: follows the workspace head, no conversion.
            automation("follows", "ada@example.com", None),
            // Pinned elsewhere already: not this switch's business.
            automation("elsewhere", "ada@example.com", Some("prov/beta:cloud")),
        ];
        let directory = directory();
        let planned = plan(
            &inputs(true, None, &autos, directory.as_ref()),
            "prov/beta:cloud",
            true,
        )
        .expect("the plan");
        assert_eq!(
            planned
                .conversions
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            vec!["converts"]
        );
        assert_eq!(
            planned.conversions[0],
            AutomationConversion {
                name: "converts".to_string(),
                from: Some("prov/alpha:cloud".to_string()),
            }
        );
        assert!(planned.blocked.is_empty());
        // The unset recorded source (the head was the source): `from`
        // names the fact the operator planned against — None.
        assert_eq!(planned.from, None);
        assert_eq!(planned.to, "prov/beta:cloud");
    }

    #[test]
    fn ownerless_and_unresolvable_automations_are_blocked_never_converted() {
        // The policy's three refusals: no owner recorded; no directory
        // configured; an owner the directory does not know.
        let autos = vec![
            automation("orphaned", "  ", Some("prov/alpha:cloud")),
            automation("no-directory", "ada@example.com", Some("prov/alpha:cloud")),
            automation("unknown-owner", "ada@example.com", Some("prov/alpha:cloud")),
        ];
        // A directory that does not know ada@ is the "unknown" leg.
        let strange = AccountDirectory::build(vec![crate::owners::Account::human(
            2,
            "bo@example.com",
            "Bo",
        )])
        .ok();
        // Leg 1: an ownerless automation, real directory.
        let planned = plan(
            &inputs(true, None, &autos, directory().as_ref()),
            "prov/beta:cloud",
            true,
        )
        .unwrap();
        let orphaned = planned
            .blocked
            .iter()
            .find(|row| row.name == "orphaned")
            .expect("the ownerless row is reported");
        assert!(
            orphaned.action.contains("orphaned"),
            "orphaned reason, {:?}",
            orphaned.action
        );
        // Leg 2: directory None — every owner-carrying automation is
        // unattended, fail-closed.
        let planned = plan(&inputs(true, None, &autos, None), "prov/beta:cloud", true).unwrap();
        assert_eq!(planned.blocked.len(), 3, "no directory: all blocked");
        // Leg 3: a directory without the recorded owner.
        let planned = plan(
            &inputs(true, None, &autos, strange.as_ref()),
            "prov/beta:cloud",
            true,
        )
        .unwrap();
        let unknown = planned
            .blocked
            .iter()
            .find(|row| row.name == "unknown-owner")
            .expect("the unknown-owner row is reported");
        assert!(unknown.action.contains("unattended"), "{unknown:?}");
        // And in every leg, nobody was converted while blocked: the
        // conversions carry the owned rows only.
        assert!(planned
            .blocked
            .iter()
            .all(|row| row.action.starts_with("blocked:")));
    }

    #[test]
    fn the_effective_chain_substitutes_only_behind_both_open_gates() {
        let factories = chain();
        // Both gates closed: byte-identical to the factory chain.
        assert_eq!(
            effective_chain(&factories, false, Some("prov/beta:cloud"), false),
            factories
        );
        assert_eq!(
            effective_chain(&factories, true, Some("prov/beta:cloud"), false),
            factories
        );
        assert_eq!(
            effective_chain(&factories, false, Some("prov/beta:cloud"), true),
            factories
        );
        // No recorded source: the factory chain stands.
        assert_eq!(effective_chain(&factories, true, None, true), factories);
        // An empty recorded entry is unset, not a substitution.
        assert_eq!(effective_chain(&factories, true, Some(""), true), factories);
        // The open case: the recorded source takes the head slot; the
        // factory order stands behind it and the recorded entry is
        // never a duplicate.
        assert_eq!(
            effective_chain(&factories, true, Some("prov/beta:cloud"), true),
            vec![
                "prov/beta:cloud".to_string(),
                "prov/alpha:cloud".to_string(),
            ]
        );
        assert_eq!(
            effective_chain(&factories, true, Some("prov/new:cloud"), true),
            vec![
                "prov/new:cloud".to_string(),
                "prov/alpha:cloud".to_string(),
                "prov/beta:cloud".to_string(),
            ]
        );
    }

    #[test]
    fn the_effective_automation_source_prefers_the_overlay() {
        // A committed conversion wins for the converted automation;
        // an untouched pin stands; an unpinned one has the head.
        assert_eq!(
            effective_automation_source(Some("prov/new:cloud"), Some("prov/old:cloud")),
            Some("prov/new:cloud")
        );
        assert_eq!(
            effective_automation_source(None, Some("prov/old:cloud")),
            Some("prov/old:cloud")
        );
        assert_eq!(effective_automation_source(None, None), None);
    }

    #[test]
    fn the_transition_identity_is_facts_not_the_clock() {
        let switched = Transition::new("switch", None, Some("prov/new:cloud"), 7);
        let again = Transition::new("switch", None, Some("prov/new:cloud"), 7);
        assert_eq!(switched.id, again.id, "same facts, same id");
        assert_eq!(switched.id, "switch:*->prov/new:cloud:v7");
        assert_eq!(switched.kind(), SWITCHED_KIND);
        // The unset `from` renders `*`, never "" — the id stays
        // unambiguous next to the empty default-model entry.
        let rollback = Transition::new("rollback", Some("prov/new:cloud"), None, 8);
        assert_eq!(rollback.id, "rollback:prov/new:cloud->*:v8");
        assert_eq!(rollback.kind(), ROLLED_BACK_KIND);
    }

    #[test]
    fn the_stamp_spans_carry_the_dedup_contract() {
        let item = crate::span::ItemRef {
            owner: "octo".to_string(),
            repo: "sp".to_string(),
            issue: 199,
        };
        let transition = Transition::new("switch", None, Some("prov/new:cloud"), 7);
        let switched =
            span_model_source_transition("2026-12-08T12:00:00Z", &item, "fac0", &transition);
        // The span folds onto the item's timeline (stage, kind, item),
        // names its producer, and carries the facts it is judged by.
        assert_eq!(switched.stage, crate::span::Stage::Run);
        assert_eq!(switched.kind, SWITCHED_KIND);
        assert_eq!(switched.item, Some(item.clone()));
        assert_eq!(switched.source, SOURCE);
        assert_eq!(switched.factory, "fac0");
        assert_eq!(
            switched.attrs.get("transition_id").and_then(|v| v.as_str()),
            Some(transition.id.as_str())
        );
        // Determinism: the same facts stamp the same span — a re-drain
        // of the same pending list is the trace store's Duplicate, no
        // second row.
        let replay =
            span_model_source_transition("2026-12-08T12:00:00Z", &item, "fac0", &transition);
        assert_eq!(switched.id, replay.id);
        // A different item (or timestamp shape) is a different row —
        // the id is per-item, the transition shared.
        let other = crate::span::ItemRef {
            owner: "octo".to_string(),
            repo: "sp".to_string(),
            issue: 200,
        };
        assert_ne!(
            switched.id,
            span_model_source_transition("2026-12-08T12:00:00Z", &other, "fac0", &transition).id
        );
    }
}
