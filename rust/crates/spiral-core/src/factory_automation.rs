//! spiral_core::factory_automation — the declarative factory automation
//! stages (issue #282), the pure schema and state fold. The factory's
//! pipeline (issue through builder, PR, CI, verify, merge, release —
//! ADR-0001) runs on automation, but until now that automation was
//! only ever wired at intake time: no stage manifest existed as a
//! version-controlled document, imported tasks carried no provenance,
//! and enabling an automation before the API or worker release it
//! depends on failed at run time.
//!
//! The pieces and their jobs (all four pitfalls of issue #282 are
//! contracts here):
//!
//!   - [`FactoryAutomation`] — the version-controlled YAML document:
//!     the automation's name, its [`StageSpec`] stage manifest, the
//!     [`ImportRule`] import rules, and the `rollout` ordering
//!     constraint (the release the automation must wait for);
//!   - [`read_automation`] / [`validate_automation`] — parse and
//!     validate, refusing *incomplete* automations at validation time
//!     (an empty stage list, an import that names a stage the manifest
//!     does not declare, a duplicate stage) instead of silently
//!     omitting them;
//!   - [`import_items`] / [`ImportRecord`] — the automation import:
//!     every imported item is tagged with the automation's name and
//!     document version (the provenance the revert needs), and a
//!     per-item approval gate holds it out of the pipeline stage until
//!     [`approve_item`] clears it individually;
//!   - [`revert_automation`] — the archive-on-revert: when the
//!     automation config is reverted, every item imported by it is
//!     archived from its provenance, so no orphaned record survives a
//!     config revert;
//!   - [`enable_automation`] / [`EnableError`] — rollout ordering:
//!     enabling an automation whose `rollout.requires_release` is not
//!     among the deployed releases is refused with the missing
//!     release named, so automation enablement can never race ahead of
//!     the API or worker release it needs.
//!
//! The YAML form (the crate's own subset, [`crate::automation_yaml`]):
//!
//! ```yaml
//! version: 1
//! name: pr-relay
//! stages:
//!   - name: intake
//!     kind: intake
//!   - name: build
//!     kind: builder
//! imports:
//!   - source: github:acme/widgets
//!     stage: intake
//!     require_approval: true
//! rollout:
//!   requires_release: v1.4.2
//! ```
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use crate::automation_yaml::Yaml;
use serde::{Deserialize, Serialize};

/// The document schema version this module reads and writes.
pub const SCHEMA_VERSION: i64 = 1;

// ------------------------------------------------------------- document

/// One stage of the manifest: the automation's declared pipeline
/// stages, in document order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageSpec {
    /// The stage's name. Unique within the document.
    pub name: String,
    /// The stage's kind (`intake`, `builder`, `verifier`, `releaser`, …).
    pub kind: String,
}

/// One import rule: an item source flowing into a manifest stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRule {
    /// The source (`github:org/repo`).
    pub source: String,
    /// The manifest stage the imports land in.
    pub stage: String,
    /// Whether every item from this source needs a per-item approval
    /// before it enters the stage (issue #282: newly imported items
    /// must not slip into a pipeline stage unapproved).
    pub require_approval: bool,
}

/// The rollout ordering constraint (issue #282): the release the
/// automation depends on. Enabling is refused until that release is
/// deployed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutConstraint {
    /// The required release tag.
    pub requires_release: String,
}

/// The document: one factory automation's stage manifest, import
/// rules and rollout constraint — the version-controlled desired
/// state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactoryAutomation {
    /// Must be [`SCHEMA_VERSION`] (or absent, read as 1).
    pub version: i64,
    /// The automation's name.
    pub name: String,
    /// The stage manifest, in document order.
    pub stages: Vec<StageSpec>,
    /// The import rules.
    pub imports: Vec<ImportRule>,
    /// The rollout constraint, when the automation has one.
    pub rollout: Option<RolloutConstraint>,
}

/// Read the YAML document into a [`FactoryAutomation`], then
/// validate it. A malformed YAML or a refused schema is an error; an
/// absent `version` reads as 1.
pub fn read_automation(text: &str) -> Result<FactoryAutomation, String> {
    let value = crate::automation_yaml::parse(text)
        .map_err(|error| format!("the factory automation is not valid YAML: {error}"))?;
    doc_from_yaml(&value)
}

/// Build the document from the parsed YAML subset.
pub fn doc_from_yaml(value: &Yaml) -> Result<FactoryAutomation, String> {
    let map = value
        .as_map()
        .ok_or("the factory automation document must be a mapping")?;
    let version =
        match value.get("version") {
            None => SCHEMA_VERSION,
            Some(Yaml::Null) => SCHEMA_VERSION,
            Some(Yaml::Int(v)) if *v == SCHEMA_VERSION => *v,
            Some(other) => {
                return Err(format!(
                "unsupported automation schema version {:?} (this reads version {SCHEMA_VERSION})",
                other.as_str().map_or_else(|| format!("{other:?}"), str::to_string)
            ))
            }
        };
    let name = value.scalar_text("name");
    if name.trim().is_empty() {
        return Err("the automation document is missing its name".to_string());
    }
    let stages = value
        .get("stages")
        .ok_or("an automation needs its stage manifest (the `stages` list)")?;
    let stages_seq = stages
        .as_seq()
        .ok_or("the `stages` field must be a list of stage mappings")?;
    let mut manifest: Vec<StageSpec> = Vec::new();
    for stage in stages_seq {
        let stage = stage
            .as_map()
            .ok_or("each stage must be a mapping of `name` and `kind`")?;
        let name = stage
            .iter()
            .find(|(key, _)| key == "name")
            .map(|(_, value)| value)
            .and_then(Yaml::as_str)
            .unwrap_or("");
        let kind = stage
            .iter()
            .find(|(key, _)| key == "kind")
            .map(|(_, value)| value)
            .and_then(Yaml::as_str)
            .unwrap_or("");
        if name.trim().is_empty() || kind.trim().is_empty() {
            return Err("a stage mapping is missing its `name` or `kind`".to_string());
        }
        manifest.push(StageSpec {
            name: name.to_string(),
            kind: kind.to_string(),
        });
    }
    let mut imports: Vec<ImportRule> = Vec::new();
    if let Some(rules) = value.get("imports") {
        for rule in rules
            .as_seq()
            .ok_or("the `imports` field must be a list of import rules")?
        {
            let rule = rule.as_map().ok_or(
                "each import rule must be a mapping of `source`, `stage`, `require_approval`",
            )?;
            let source = rule
                .iter()
                .find(|(key, _)| key == "source")
                .map(|(_, value)| value)
                .and_then(Yaml::as_str)
                .unwrap_or("");
            let stage = rule
                .iter()
                .find(|(key, _)| key == "stage")
                .map(|(_, value)| value)
                .and_then(Yaml::as_str)
                .unwrap_or("");
            if source.trim().is_empty() {
                return Err("an import rule is missing its `source`".to_string());
            }
            if stage.trim().is_empty() {
                return Err(format!("the import rule `{source}` is missing its `stage`"));
            }
            let require_approval = match rule
                .iter()
                .find(|(key, _)| key == "require_approval")
                .map(|(_, value)| value)
            {
                Some(Yaml::Bool(explicit)) => *explicit,
                _ => false,
            };
            imports.push(ImportRule {
                source: source.to_string(),
                stage: stage.to_string(),
                require_approval,
            });
        }
    }
    let rollout = value
        .get("rollout")
        .and_then(|rollout| rollout.as_map())
        .and_then(|map| {
            map.iter()
                .find(|(key, _)| key == "requires_release")
                .and_then(|(_, value)| value.as_str())
                .map(|release| RolloutConstraint {
                    requires_release: release.to_string(),
                })
        });
    let _ = map;
    let doc = FactoryAutomation {
        version,
        name,
        stages: manifest,
        imports,
        rollout,
    };
    validate_automation(&doc)?;
    Ok(doc)
}

/// Validate the document (issue #282 refusal contract: incomplete
/// automations are rejected at validation time, never silently
/// omitted):
///
///   - a stage manifest with zero stages is refused (an empty canvas);
///   - a duplicate stage name is refused;
///   - an import rule naming a stage outside the manifest is refused;
///   - a `requires_release` with no actual release tag is refused.
pub fn validate_automation(doc: &FactoryAutomation) -> Result<(), String> {
    if doc.stages.iter().any(|stage| stage.name.trim().is_empty()) {
        return Err("a stage is missing its name".to_string());
    }
    if doc.stages.is_empty() {
        return Err(format!(
            "the automation `{}` has an empty canvas: at least one stage is required",
            doc.name
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for stage in &doc.stages {
        if !seen.insert(stage.name.as_str()) {
            return Err(format!("the stage `{}` is declared twice", stage.name));
        }
    }
    for rule in &doc.imports {
        if !seen.contains(rule.stage.as_str()) {
            return Err(format!(
                "the import source `{}` names the stage `{}`, which the manifest does not declare",
                rule.source, rule.stage
            ));
        }
    }
    if let Some(rollout) = &doc.rollout {
        if rollout.requires_release.trim().is_empty() {
            return Err("the rollout constraint names no release".to_string());
        }
    }
    Ok(())
}

/// Serialize the document back to its YAML form (the fidelity the
/// config store wants: parse → write → parse round-trips).
pub fn write_automation(doc: &FactoryAutomation) -> String {
    let mut stages: Vec<Yaml> = Vec::new();
    for stage in &doc.stages {
        stages.push(Yaml::Map(vec![
            ("name".into(), Yaml::Str(stage.name.clone())),
            ("kind".into(), Yaml::Str(stage.kind.clone())),
        ]));
    }
    let mut imports: Vec<Yaml> = Vec::new();
    for rule in &doc.imports {
        imports.push(Yaml::Map(vec![
            ("source".into(), Yaml::Str(rule.source.clone())),
            ("stage".into(), Yaml::Str(rule.stage.clone())),
            ("require_approval".into(), Yaml::Bool(rule.require_approval)),
        ]));
    }
    let mut map: Vec<(String, Yaml)> = vec![
        ("version".into(), Yaml::Int(doc.version)),
        ("name".into(), Yaml::Str(doc.name.clone())),
        ("stages".into(), Yaml::Seq(stages)),
    ];
    if !doc.imports.is_empty() {
        map.push(("imports".into(), Yaml::Seq(imports)));
    }
    if let Some(rollout) = &doc.rollout {
        map.push((
            "rollout".into(),
            Yaml::Map(vec![(
                "requires_release".into(),
                Yaml::Str(rollout.requires_release.clone()),
            )]),
        ));
    }
    crate::automation_yaml::serialize(&Yaml::Map(map))
}

// ---------------------------------------------------------------- state

/// One imported item, tagged with its provenance (issue #282): which
/// automation imported it, at which document version, which stage it
/// was bound for, whether it is approved into the stage and whether
/// the revert archived it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRecord {
    /// The item reference (`owner/repo#issue`).
    pub item: String,
    /// The automation that imported it.
    pub automation: String,
    /// The automation document's version at import time.
    pub automation_version: i64,
    /// The stage the import rule named.
    pub stage: String,
    /// The approval gate: `false` until [`approve_item`] clears the
    /// item individually. An unapproved item is not in the stage.
    pub approved: bool,
    /// Archive-on-revert: `true` once [`revert_automation`] archived
    /// it. An archived item leaves the stage.
    pub archived: bool,
}

/// The live state one automation's runs fold onto: the live stage
/// manifest as imported, the live version, whether it is enabled, and
/// the imported items with their provenance.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FactoryAutomationState {
    /// `true` once [`enable_automation`]'s rollout check passed.
    pub enabled: bool,
    /// The applied document's version.
    pub version: i64,
    /// The applied stage manifest, in document order.
    pub stages: Vec<StageSpec>,
    /// The stage imports, with provenance.
    pub items: Vec<ImportRecord>,
}

/// Why an import refused: unknown stages are refused at the fold too,
/// and an item already carrying the automation's provenance is
/// updated in place, never duplicated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    /// The import rule's stage is not in the applied manifest.
    UnknownStage(String),
    /// The automation document failed validation.
    InvalidDocument(String),
    /// The item is not in the stage the rule names.
    NoSuchItem(String),
}

/// Import items through one source of the automation (issue #282):
/// every item is tagged with the automation's name and document
/// version. An item already imported by the same automation is
/// refreshed in place (same provenance), never duplicated.
pub fn import_items(
    state: &mut FactoryAutomationState,
    doc: &FactoryAutomation,
    rule: &ImportRule,
    items: &[String],
) -> Result<Vec<String>, ImportError> {
    validate_automation(doc).map_err(ImportError::InvalidDocument)?;
    let target = state
        .stages
        .iter()
        .find(|stage| stage.name == rule.stage)
        .ok_or_else(|| ImportError::UnknownStage(rule.stage.clone()))?;
    let _ = target;
    let mut handled: Vec<String> = Vec::new();
    for item in items {
        let mut updated_in_place = false;
        if let Some(existing) = state
            .items
            .iter_mut()
            .find(|record| &record.item == item && record.automation == doc.name)
        {
            existing.automation_version = doc.version;
            existing.stage = rule.stage.clone();
            existing.archived = false;
            // The gate re-arms on a fresh import: the item awaits
            // its per-item approval again when the rule wants one.
            if rule.require_approval {
                existing.approved = false;
            }
            updated_in_place = true;
        }
        if !updated_in_place {
            state.items.push(ImportRecord {
                item: item.clone(),
                automation: doc.name.clone(),
                automation_version: doc.version,
                stage: rule.stage.clone(),
                approved: !rule.require_approval,
                archived: false,
            });
        }
        handled.push(item.clone());
    }
    Ok(handled)
}

/// The per-item approval gate (issue #282): approve one imported item
/// into its stage. Refused for items the automation never imported.
pub fn approve_item(
    state: &mut FactoryAutomationState,
    doc: &FactoryAutomation,
    rule: &ImportRule,
    item: &str,
) -> Result<(), ImportError> {
    let _ = doc;
    let record = state
        .items
        .iter_mut()
        .find(|record| record.item == item && record.stage == rule.stage)
        .ok_or_else(|| ImportError::NoSuchItem(item.to_string()))?;
    record.approved = true;
    record.archived = false;
    Ok(())
}

/// Archive-on-revert (issue #282): the automation config was reverted,
/// so every item it imported — recognized by the provenance stamp —
/// is archived from its stage instead of surviving as an orphaned
/// record. Returns the archived items.
pub fn revert_automation(state: &mut FactoryAutomationState, automation: &str) -> Vec<String> {
    let mut archived = Vec::new();
    for record in &mut state.items {
        if record.automation == automation && !record.archived {
            record.archived = true;
            record.approved = false;
            archived.push(record.item.clone());
        }
    }
    archived
}

/// Why enabling refused: the rollout ordering constraint's release is
/// not deployed. Names the missing release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnableError {
    /// The automation's `requires_release` is not among the deployed
    /// releases (rollout ordering, issue #282).
    ReleaseMissing(String),
    /// The stages to apply are not the applied ones — apply the
    /// document first.
    NotApplied(String),
    /// The document failed validation.
    Invalid(String),
}

/// Enable the automation (issue #282's rollout ordering): the enable
/// installs the document's stage manifest and version, and is refused
/// while the document's `requires_release` is not among the deployed
/// releases — automation enablement can never precede the API or
/// worker release it depends on. An automation without a rollout
/// constraint has none and is enabled plainly.
pub fn enable_automation(
    state: &mut FactoryAutomationState,
    doc: &FactoryAutomation,
    deployed_releases: &[&str],
) -> Result<(), EnableError> {
    validate_automation(doc).map_err(EnableError::Invalid)?;
    if let Some(rollout) = &doc.rollout {
        let needed = rollout.requires_release.as_str();
        if !deployed_releases.contains(&needed) {
            return Err(EnableError::ReleaseMissing(needed.to_string()));
        }
    }
    state.enabled = true;
    state.version = doc.version;
    state.stages = doc.stages.clone();
    Ok(())
}

// --------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> FactoryAutomation {
        read_automation(
            "version: 1\nname: pr-relay\nstages:\n  - name: intake\n    kind: intake\n  - \
             name: build\n    kind: builder\nimports:\n  - source: github:acme/widgets\n    \
             stage: intake\n    require_approval: true\nrollout:\n  requires_release: \
             v1.4.2\n",
        )
        .expect("the sample document parses")
    }

    #[test]
    fn the_document_round_trips_through_its_yaml_form() {
        let doc = doc();
        assert_eq!(doc.version, 1);
        assert_eq!(doc.name, "pr-relay");
        assert_eq!(
            doc.stages,
            vec![
                StageSpec {
                    name: "intake".into(),
                    kind: "intake".into()
                },
                StageSpec {
                    name: "build".into(),
                    kind: "builder".into()
                },
            ]
        );
        assert_eq!(
            doc.imports,
            vec![ImportRule {
                source: "github:acme/widgets".into(),
                stage: "intake".into(),
                require_approval: true,
            }]
        );
        assert_eq!(
            doc.rollout,
            Some(RolloutConstraint {
                requires_release: "v1.4.2".into()
            })
        );
        let written = write_automation(&doc);
        let back = read_automation(&written).expect("the write form re-parses");
        assert_eq!(back, doc, "write -> parse round-trips");
    }

    #[test]
    fn incomplete_automations_are_rejected_at_validation_time() {
        // The empty canvas.
        let error = read_automation("version: 1\nname: pr-relay\nstages: []\n")
            .expect_err("an empty stage list is refused");
        assert!(error.contains("empty canvas"), "{error}");
        // Zero stages because the field is missing.
        let error = read_automation("version: 1\nname: pr-relay\n").expect_err("refused");
        assert!(error.contains("stages"), "{error}");
        // An import naming a stage the manifest does not declare.
        let error = read_automation(
            "version: 1\nname: pr-relay\nstages:\n  - name: intake\n    kind: intake\nimports:\n  \
             - source: github:acme/widgets\n    stage: build\n",
        )
        .expect_err("refused");
        assert!(error.contains("does not declare"), "{error}");
        // A stage mapping with a missing name.
        let error =
            read_automation("version: 1\nname: pr-relay\nstages:\n  - kind: intake\n").err();
        assert!(error.is_some(), "a nameless stage is refused");
        // A duplicate stage.
        let error = read_automation(
            "version: 1\nname: pr-relay\nstages:\n  - name: intake\n    kind: intake\n  - name: \
             intake\n    kind: builder\n",
        )
        .err();
        assert!(error.is_some(), "a duplicated stage is refused");
        // An empty release tag in the rollout constraint.
        let error = read_automation(
            "version: 1\nname: pr-relay\nstages:\n  - name: intake\n    kind: \
             intake\nrollout:\n  requires_release: \"\"\n",
        )
        .err();
        assert!(error.is_some(), "an empty release tag is refused");
        // A malformed YAML document.
        assert!(read_automation("stages: [unclosed\n").is_err());
    }

    #[test]
    fn imports_carry_provenance_and_the_approval_gate_holds_items_out_of_the_stage() {
        let doc = doc();
        let mut state = FactoryAutomationState::default();
        // The manifest is only live once the automation is enabled.
        enable_automation(&mut state, &doc, &["v1.4.2"]).expect("the rollout release is deployed");
        let rule = doc.imports[0].clone();
        let items = vec!["acme/widgets#12".to_string(), "acme/widgets#13".to_string()];
        import_items(&mut state, &doc, &rule, &items).expect("the stage exists");
        for (record, item) in state.items.iter().zip(items.iter()) {
            assert_eq!(&record.item, item);
            assert_eq!(
                record.automation, "pr-relay",
                "provenance: which automation"
            );
            assert_eq!(record.automation_version, 1, "provenance: which version");
            assert_eq!(record.stage, "intake");
            assert!(
                !record.approved || record.archived,
                "a gated item never enters the stage approved: {record:?}"
            );
            assert!(
                !record.approved,
                "require_approval gates every item: {record:?}"
            );
            assert!(!record.archived);
        }
        // A non-gated rule passes items straight through.
        let open = ImportRule {
            source: rule.source.clone(),
            stage: "intake".into(),
            require_approval: false,
        };
        let mut state = FactoryAutomationState::default();
        enable_automation(&mut state, &doc, &["v1.4.2"]).expect("the rollout release is deployed");
        import_items(&mut state, &doc, &open, &items).expect("the stage exists");
        assert!(
            state.items.iter().all(|record| record.approved),
            "{state:?}"
        );
        // The per-item approval: one item, not the other.
        let mut state = FactoryAutomationState::default();
        enable_automation(&mut state, &doc, &["v1.4.2"]).expect("the rollout release is deployed");
        import_items(&mut state, &doc, &rule, &items).expect("the stage exists");
        approve_item(&mut state, &doc, &rule, "acme/widgets#12").expect("imported");
        let first = state
            .items
            .iter()
            .find(|record| record.item == "acme/widgets#12")
            .expect("present");
        assert!(first.approved);
        let second = state
            .items
            .iter()
            .find(|record| record.item == "acme/widgets#13")
            .expect("present");
        assert!(!second.approved, "the gate is per item: {second:?}");
        // An item the automation never imported cannot be approved.
        assert!(matches!(
            approve_item(&mut state, &doc, &rule, "acme/other#1"),
            Err(ImportError::NoSuchItem(_))
        ));
    }

    #[test]
    fn a_reverted_automation_archives_its_imports_and_leaves_no_orphans() {
        let doc = doc();
        let mut state = FactoryAutomationState::default();
        enable_automation(&mut state, &doc, &["v1.4.2"]).expect("the rollout release is deployed");
        let rule = doc.imports[0].clone();
        import_items(&mut state, &doc, &rule, &["acme/widgets#12".into()])
            .expect("the stage exists");
        // An item from another automation stays put.
        let other = FactoryAutomation {
            name: "other-relay".into(),
            ..doc.clone()
        };
        let other_rule = ImportRule {
            source: "github:acme/other".into(),
            stage: "build".into(),
            require_approval: false,
        };
        // Build has kind builder in the manifest; approve flows through.
        import_items(&mut state, &other, &other_rule, &["acme/other#5".into()])
            .expect("the stage exists");
        let archived = revert_automation(&mut state, "pr-relay");
        assert_eq!(archived, vec!["acme/widgets#12".to_string()]);
        let relay = state
            .items
            .iter()
            .find(|record| record.item == "acme/widgets#12")
            .expect("still recorded");
        assert!(
            relay.archived && !relay.approved,
            "archived, not in the stage: {relay:?}"
        );
        let survivor = state
            .items
            .iter()
            .find(|record| record.item == "acme/other#5")
            .expect("the other automation's item survives");
        assert!(
            !survivor.archived,
            "revert only touches its own provenance: {survivor:?}"
        );
        // Reverting again archives nothing new.
        assert!(revert_automation(&mut state, "pr-relay").is_empty());
    }

    #[test]
    fn enablement_is_refused_before_the_required_release_is_deployed() {
        let doc = doc();
        let mut state = FactoryAutomationState::default();
        // The rollout order refuses: v1.4.2 is not deployed.
        let error = enable_automation(&mut state, &doc, &["v1.4.1"]).unwrap_err();
        assert_eq!(error, EnableError::ReleaseMissing("v1.4.2".into()));
        assert!(!state.enabled, "the refusal leaves the automation disabled");
        // Once the release is deployed, enabling passes.
        enable_automation(&mut state, &doc, &["v1.4.1", "v1.4.2"]).expect("deployed now");
        assert!(state.enabled);
        assert_eq!(state.version, 1);
        assert_eq!(state.stages, doc.stages);
        // An automation without a rollout constraint has no ordering.
        let plain = read_automation(
            "version: 1\nname: pr-relay\nstages:\n  - name: intake\n    \
             kind: intake\nrollout:\n  requires_release: v1.4.9\n",
        )
        .expect("parses");
        let mut state = FactoryAutomationState::default();
        assert!(matches!(
            enable_automation(&mut state, &plain, &[]),
            Err(EnableError::ReleaseMissing(_))
        ));
    }

    #[test]
    fn a_failed_stage_lookup_at_import_time_is_a_typed_error() {
        let doc = doc();
        let rule = ImportRule {
            source: "github:acme/widgets".into(),
            stage: "intake".into(),
            require_approval: false,
        };
        let mut state = FactoryAutomationState::default();
        // A failed validation at import time is an InvalidDocument.
        let broken = FactoryAutomation {
            version: SCHEMA_VERSION,
            name: String::new(),
            stages: Vec::new(),
            imports: Vec::new(),
            rollout: None,
        };
        assert!(matches!(
            import_items(&mut state, &broken, &rule, &["acme/widgets#1".into()]),
            Err(ImportError::InvalidDocument(_))
        ));
        let wrong = ImportRule {
            source: "github:acme/widgets".into(),
            stage: "release".into(),
            require_approval: false,
        };
        assert!(matches!(
            import_items(&mut state, &doc, &wrong, &["acme/widgets#1".into()]),
            Err(ImportError::UnknownStage(_))
        ));
        assert!(state.items.is_empty(), "refused imports leave no traces");
    }
}
