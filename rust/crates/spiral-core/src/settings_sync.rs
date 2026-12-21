//! spiral_core::settings_sync — the live-settings reconcile of issue
//! #196.
//!
//! A reapplication of the factory definition must never silently reset
//! what operators tuned at runtime. This module is the pure contract
//! both edges share:
//!
//!   - [`LiveSettings`], the live workspace settings snapshot —
//!     concurrency, review thresholds and fleet membership — read from
//!     (and written back to) the settings store;
//!   - [`sync`], the one decision: a setting the definition **declares**
//!     is written, a setting it does not declare is **preserved**
//!     byte-identically — the preserve-list is implicit and total, the
//!     only fields apply can ever touch are the ones the file names;
//!   - [`seed_definition_from_live`], the first-load direction: a
//!     definition lacking the new fields takes the live values, so the
//!     round-trip between the runtime and the file begins with the file
//!     agreeing with what is already running (no value regresses);
//!   - [`SyncReport`], what happened per field, the dry-run's own
//!     words.
//!
//! Pure: takes data and returns data — no I/O, no clock (ADR-0001 D2).

use crate::factory::{Factory, ReviewThresholds};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The live workspace settings (issue #196): the runtime truth the sync
/// reads and writes back. Every field optional, so an older store
/// parses as the empty snapshot and a pre-#196 workflow never breaks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveSettings {
    /// The concurrency the runtime holds: at most this many runs at
    /// once. `None` when the runtime has none recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_simultaneous_runs: Option<u64>,
    /// The approvals threshold the review gate runs at. `None` when
    /// undeclared at runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_merge_approvals: Option<u64>,
    /// The rejections threshold that parks a review. `None` when
    /// undeclared at runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_park_rejections: Option<u64>,
    /// The live fleet memberships (fleet name → principals). A fleet
    /// the definition never names is preserved whole — the operators'
    /// tuned memberships are not the definition's to clobber.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fleets: BTreeMap<String, Vec<String>>,
}

impl LiveSettings {
    /// Whether the snapshot is entirely empty (the pre-#196 store).
    pub fn is_empty(&self) -> bool {
        self.max_simultaneous_runs.is_none()
            && self.review_merge_approvals.is_none()
            && self.review_park_rejections.is_none()
            && self.fleets.is_empty()
    }
}

/// The field the definition's `max_simultaneous_runs` declares, or
/// `None` when it does not.
fn declared_max_runs(definition: &Factory) -> Option<u64> {
    definition.max_simultaneous_runs
}

/// The review thresholds the definition declares, as the live
/// fields they would write.
fn declared_thresholds(definition: &Factory) -> (Option<u64>, Option<u64>) {
    match &definition.review_thresholds {
        Some(thresholds) => (thresholds.merge_approvals, thresholds.park_rejections),
        None => (None, None),
    }
}

/// One reconciled setting, the report's word per field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SettingAction {
    /// The definition declared the setting; apply writes the declared
    /// value over the live one (`from` names the prior live value when
    /// one existed).
    Written {
        key: String,
        declared_to: u64,
        from: Option<u64>,
    },
    /// The definition did not declare the setting; apply leaves the
    /// live value byte-identical. This is the preserve-list in action.
    Preserved { key: String, live: Option<u64> },
}

/// What the sync decided, one entry per known setting (the dry-run's
/// diff).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SyncReport {
    pub actions: Vec<SettingAction>,
    /// The fleets apply rewrites (the definition declared their
    /// members).
    pub fleets_written: Vec<String>,
    /// The fleets apply preserves whole (undeclared membership).
    pub fleets_preserved: Vec<String>,
}

/// The sync's result: the new live settings and what happened.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SyncResult {
    pub live: LiveSettings,
    pub report: SyncReport,
}

/// Reconcile the live settings against the definition (issue #196):
/// every field the definition declares is written over the live value,
/// every field it does not declare is preserved exactly. Declared here
/// means "the definition carries the field" — an absent field is never
/// an implicit zero or an implicit takeover.
pub fn sync(definition: &Factory, live: &LiveSettings) -> SyncResult {
    let mut next = live.clone();
    let mut actions = Vec::new();

    match declared_max_runs(definition) {
        Some(declared) if Some(declared) != live.max_simultaneous_runs => {
            actions.push(SettingAction::Written {
                key: "max_simultaneous_runs".into(),
                declared_to: declared,
                from: live.max_simultaneous_runs,
            });
            next.max_simultaneous_runs = Some(declared);
        }
        Some(_) => {
            // Declared and already equal: no write, the value is where
            // it was.
            actions.push(SettingAction::Preserved {
                key: "max_simultaneous_runs".into(),
                live: live.max_simultaneous_runs,
            });
        }
        None => actions.push(SettingAction::Preserved {
            key: "max_simultaneous_runs".into(),
            live: live.max_simultaneous_runs,
        }),
    }

    let (declared_merge, declared_park) = declared_thresholds(definition);
    for (key, declared, live_value) in [
        (
            "review_merge_approvals",
            declared_merge,
            live.review_merge_approvals,
        ),
        (
            "review_park_rejections",
            declared_park,
            live.review_park_rejections,
        ),
    ] {
        match declared {
            Some(value) if Some(value) != live_value => {
                actions.push(SettingAction::Written {
                    key: key.into(),
                    declared_to: value,
                    from: live_value,
                });
                if key == "review_merge_approvals" {
                    next.review_merge_approvals = Some(value);
                } else {
                    next.review_park_rejections = Some(value);
                }
            }
            _ => actions.push(SettingAction::Preserved {
                key: key.into(),
                live: live_value,
            }),
        }
    }

    // The fleets: membership the definition declares (a named fleet
    // with a non-empty members list) is written; an empty-members
    // declaration is the wildcard — it restricts nothing and rewrites
    // nothing — and a fleet the definition never names is preserved
    // whole.
    let mut fleets_written = Vec::new();
    let mut fleets_preserved = Vec::new();
    for fleet in &definition.runner_fleets {
        if fleet.members.is_empty() {
            fleets_preserved.push(fleet.name.clone());
            continue;
        }
        if live.fleets.get(&fleet.name) != Some(&fleet.members) {
            fleets_written.push(fleet.name.clone());
        } else {
            fleets_preserved.push(fleet.name.clone());
        }
        next.fleets
            .insert(fleet.name.clone(), fleet.members.clone());
    }
    for name in live.fleets.keys() {
        if !definition.runner_fleets.iter().any(|f| &f.name == name)
            && !fleets_preserved.contains(name)
        {
            fleets_preserved.push(name.clone());
        }
    }

    SyncResult {
        live: next,
        report: SyncReport {
            actions,
            fleets_written,
            fleets_preserved,
        },
    }
}

/// Seed the definition's new fields from the live settings (issue #196
/// handoff step 2): a first load of a definition lacking
/// `max_simultaneous_runs` or the review thresholds takes the live
/// values, so the round-trip opens with the file agreeing with the
/// runtime and nothing a value regresses from. Returns the seeded field
/// names in file order; fields the definition already declares are left
/// untouched (the declaration wins from the moment it exists).
pub fn seed_definition_from_live(definition: &mut Factory, live: &LiveSettings) -> Vec<String> {
    let mut seeded = Vec::new();
    if definition.max_simultaneous_runs.is_none() {
        if let Some(value) = live.max_simultaneous_runs {
            definition.max_simultaneous_runs = Some(value);
            seeded.push("max_simultaneous_runs".to_string());
        }
    }
    if definition.review_thresholds.is_none()
        && (live.review_merge_approvals.is_some() || live.review_park_rejections.is_some())
    {
        definition.review_thresholds = Some(ReviewThresholds {
            merge_approvals: live.review_merge_approvals,
            park_rejections: live.review_park_rejections,
        });
        seeded.push("review_thresholds".to_string());
    }
    seeded
}

/// The settings store text for a [`LiveSettings`] snapshot: the
/// deterministic TOML the CLI writes — the same text
/// `parse_settings_text` reads, so the round-trip is honest. Preserved
/// fields keep their bytes because the caller re-renders the whole
/// snapshot only from untouched-or-written values; the CLI's file edit
/// (`spiral factory sync --write`) is the byte-level path.
pub fn settings_toml(settings: &LiveSettings) -> String {
    let mut out = String::new();
    if let Some(value) = settings.max_simultaneous_runs {
        out.push_str(&format!("max_simultaneous_runs = {value}\n"));
    }
    if settings.review_merge_approvals.is_some() || settings.review_park_rejections.is_some() {
        out.push_str("[review_thresholds]\n");
        if let Some(value) = settings.review_merge_approvals {
            out.push_str(&format!("merge_approvals = {value}\n"));
        }
        if let Some(value) = settings.review_park_rejections {
            out.push_str(&format!("park_rejections = {value}\n"));
        }
    }
    for (name, members) in &settings.fleets {
        out.push_str(&format!("[[fleet]]\nname = \"{name}\"\n"));
        let list = members
            .iter()
            .map(|member| format!("\"{member}\""))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!("members = [{list}]\n"));
    }
    out
}

/// The CLI's settings store text as a [`LiveSettings`] snapshot; an
/// error message names the offending key (the same words TOML uses).
pub fn parse_settings_text(text: &str) -> Result<LiveSettings, String> {
    let mut settings = LiveSettings::default();
    let mut section = String::new();
    let mut fleet_row: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(name) = trimmed.strip_prefix("[[") {
            let name = name.trim_end_matches("]]").trim();
            fleet_row = (name == "fleet").then(String::new);
            section = format!("[] {name}");
            continue;
        }
        if let Some(name) = trimmed.strip_prefix('[') {
            section = name.trim_end_matches(']').trim().to_string();
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            return Err(format!("not a key = value line: {trimmed:?}"));
        };
        let key = key.trim();
        let scalar = value.trim().trim_matches('"').trim();
        let count = |text: &str| {
            text.parse::<u64>()
                .map_err(|_| format!("{key} {text:?} is not a count"))
        };
        match (section.as_str(), key) {
            ("", "max_simultaneous_runs") => {
                settings.max_simultaneous_runs = Some(count(scalar)?);
            }
            ("review_thresholds", "merge_approvals") => {
                settings.review_merge_approvals = Some(count(scalar)?);
            }
            ("review_thresholds", "park_rejections") => {
                settings.review_park_rejections = Some(count(scalar)?);
            }
            ("[] fleet", "name") => {
                fleet_row = Some(scalar.to_string());
                settings.fleets.entry(scalar.to_string()).or_default();
            }
            ("[] fleet", "members") => {
                let inner = scalar.trim_start_matches('[').trim_end_matches(']');
                let members = if inner.trim().is_empty() {
                    Vec::new()
                } else {
                    inner
                        .split(',')
                        .map(|member| member.trim().trim_matches('"').to_string())
                        .collect()
                };
                settings
                    .fleets
                    .insert(fleet_row.clone().unwrap_or_default(), members);
            }
            _ => {}
        }
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::{ReviewThresholds, RunnerFleet};

    /// A definition declaring only the concurrency (pitfall b's shape,
    /// issue #196): no `[review_thresholds]`, one named fleet with
    /// members, one wildcard fleet.
    fn concurrency_only_definition() -> Factory {
        let mut factory = crate::factory::Factory::parse(
            "schema = 1\ntrusted_authors = [\"a\"]\nmax_simultaneous_runs = 4\n\
             [modes]\nverify = \"on\"\nrelease = \"shadow\"\nrollback = \"shadow\"\n\
             improve = \"shadow\"\nintake = \"off\"\n\
             [promotion]\nafter = 5\n\
             [budgets]\nretries_per_item = 3\nrun_minutes = 60\nruns_per_hour = 10\n\
             [models]\nchain = [\"m1\"]\n\
             [release]\nquiet_minutes = 60\n[watch]\nminutes = 10\n\
             [improve]\nmax_open = 3\ntrial_items = 10\nmin_count = 1\nwindow_items = 30\n\
             every_hours = 24\n\
             [frozen]\npaths = []\n\
             [[target]]\nrepo = \"octo/solo\"\ndefault_branch = \"main\"\n\
             release = \"tag\"\ncd = false\n",
        )
        .expect("the concurrency-only test factory parses");
        factory.runner_fleets = vec![
            RunnerFleet {
                max_concurrent: None,
                name: "core".into(),
                members: vec!["a@spiral.dev".into()],
                subscription: false,
            },
            RunnerFleet {
                max_concurrent: None,
                name: "open".into(),
                members: Vec::new(),
                subscription: false,
            },
        ];
        factory
    }

    /// A live snapshot with everything set — concurrency, both
    /// thresholds and a fleet the definition never names.
    fn live_snapshot() -> LiveSettings {
        LiveSettings {
            max_simultaneous_runs: Some(2),
            review_merge_approvals: Some(1),
            review_park_rejections: Some(2),
            fleets: BTreeMap::from([
                ("core".to_string(), vec!["before@spiral.dev".to_string()]),
                ("ops".to_string(), vec!["ops@spiral.dev".to_string()]),
            ]),
        }
    }

    /// Pitfall b (issue #196): apply WITHOUT declared thresholds leaves
    /// the live review thresholds byte-identical — undeclared means
    /// preserved, never an implicit takeover.
    #[test]
    fn apply_without_declared_thresholds_preserves_the_live_thresholds() {
        let definition = concurrency_only_definition();
        let live = live_snapshot();
        let result = sync(&definition, &live);

        // The live result keeps the thresholds exactly as they were.
        assert_eq!(result.live.review_merge_approvals, Some(1));
        assert_eq!(result.live.review_park_rejections, Some(2));

        // The report names the preserve posture, and the canonical text
        // rendered from the unchanged settings keeps the threshold
        // lines byte-for-byte — the write path's contract.
        let live_text = settings_toml(&live);
        let next_text = settings_toml(&result.live);
        let contains = |text: &str| -> bool {
            text.contains("[review_thresholds]")
                && text.contains("merge_approvals = 1")
                && text.contains("park_rejections = 2")
        };
        assert!(contains(&live_text), "the before text: {live_text:?}");
        assert!(contains(&next_text), "the after text: {next_text:?}");

        // The concurrency the definition declared IS written (from the
        // live 2 to the declared 4); the thresholds report `preserved`.
        assert!(result.report.actions.iter().any(|action| matches!(
            action,
            SettingAction::Written { key, declared_to: 4, from: Some(2), .. }
                if key == "max_simultaneous_runs"
        )));
        assert!(result.report.actions.iter().all(|action| match action {
            SettingAction::Written { key, .. } => key == "max_simultaneous_runs",
            SettingAction::Preserved { key, .. } => key.starts_with("review_"),
        }));
        assert_eq!(result.live.max_simultaneous_runs, Some(4));

        // The fleet the definition never names is preserved whole; the
        // named fleet's membership is rewritten.
        assert!(result.report.fleets_written.contains(&"core".to_string()));
        assert!(result.report.fleets_preserved.contains(&"ops".to_string()));
        assert_eq!(
            result.live.fleets.get("ops"),
            Some(&vec!["ops@spiral.dev".to_string()])
        );
        // The wildcard fleet (empty members) restricts nothing and
        // rewrites nothing.
        assert!(result.report.fleets_preserved.contains(&"open".to_string()));
        assert!(!result.live.fleets.contains_key("open"));
    }

    /// The canonical text round-trips: `parse(settings_toml(x)) = x`,
    /// so the file the CLI writes reads back as the same snapshot.
    #[test]
    fn the_canonical_settings_text_round_trips() {
        let live = live_snapshot();
        let text = settings_toml(&live);
        let parsed = parse_settings_text(&text).expect("the canonical text parses");
        assert_eq!(parsed, live);

        // The empty snapshot renders empty text and parses empty.
        assert_eq!(settings_toml(&LiveSettings::default()), "");
        let empty = parse_settings_text("").expect("empty parses");
        assert!(empty.is_empty());
    }

    /// The seed direction (first load): live values materialize into
    /// the fields the definition lacks; declared fields stay put.
    #[test]
    fn seeding_takes_the_live_values_into_the_fields_the_definition_lacks() {
        let mut definition = concurrency_only_definition();
        definition.max_simultaneous_runs = None;
        definition.review_thresholds = None;
        let live = live_snapshot();
        let seeded = seed_definition_from_live(&mut definition, &live);
        assert_eq!(
            seeded,
            vec![
                "max_simultaneous_runs".to_string(),
                "review_thresholds".to_string()
            ]
        );
        assert_eq!(definition.max_simultaneous_runs, Some(2));
        assert_eq!(
            definition.review_thresholds,
            Some(ReviewThresholds {
                merge_approvals: Some(1),
                park_rejections: Some(2),
            })
        );

        // A definition already declaring both takes nothing.
        let mut declared = concurrency_only_definition();
        declared.review_thresholds = Some(ReviewThresholds {
            merge_approvals: Some(3),
            park_rejections: None,
        });
        let seeded = seed_definition_from_live(&mut declared, &live);
        assert!(seeded.is_empty(), "declared fields are never reseeded");
        assert_eq!(
            declared.review_thresholds,
            Some(ReviewThresholds {
                merge_approvals: Some(3),
                park_rejections: None,
            })
        );
    }

    /// A no-op sync (everything already equal, nothing declared absent)
    /// writes nothing — the CLI's `moved` predicate reads the same
    /// report this pure contract produces.
    #[test]
    fn a_fully_equal_sync_writes_nothing() {
        let mut definition = concurrency_only_definition();
        definition.max_simultaneous_runs = Some(2);
        definition.runner_fleets = vec![RunnerFleet {
            max_concurrent: None,
            name: "core".into(),
            members: vec!["a@spiral.dev".into()],
            subscription: false,
        }];
        let live = LiveSettings {
            max_simultaneous_runs: Some(2),
            review_merge_approvals: Some(1),
            review_park_rejections: None,
            fleets: BTreeMap::from([("core".to_string(), vec!["a@spiral.dev".to_string()])]),
        };
        let result = sync(&definition, &live);
        let moved = result
            .report
            .actions
            .iter()
            .any(|action| matches!(action, SettingAction::Written { .. }))
            || !result.report.fleets_written.is_empty();
        assert!(!moved, "no action writes: {result:?}");
    }
}
