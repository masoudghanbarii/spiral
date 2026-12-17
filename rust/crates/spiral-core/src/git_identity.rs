//! spiral_core::git_identity — the run's git commit identity (issue
//! #291): who the worktree's commits carry as their author and as
//! their committer, resolved once per run and written into the
//! worktree's local git config before the agent spawns.
//!
//! The gap it closes: a run's commits are authored by whatever the
//! builder machine's ambient global git config holds — an identity the
//! factory never names and the runner never sees. The resolution
//! spells where the identity comes from, in a fixed precedence:
//!
//!   1. the factory definition (`[identity]` table, refined by the
//!      target's own `identity` override — the factory layer decides
//!      as a whole; the target's named fields fill the definition's);
//!   2. the app's settings store (`settings.json`'s `identity` entry);
//!   3. the fallback: `ambient_global` (the machine's own git config,
//!      the pre-#291 shape) or `error` (the run is refused).
//!
//! The resolved source rides the run's `run_started` span
//! (`identity_source`), so a misattributed commit can always be
//! traced back to what configured it.
//!
//! The four identity fields ([`GitIdentity`]) are the one shared wire
//! contract: the settings store ([`crate::app::Settings`]) and the
//! daemon's runner both deserialize through this same struct — never
//! a copy that can drift.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2). The worktree config write lives in spiral-exec (the
//! agent runner's edge), the settings file read in spiral-cli.

use serde::{Deserialize, Serialize};

use crate::owners::is_email;

/// The four identity fields, one struct (issue #291): the author pair
/// and the committer pair, spelled out. The settings store's `identity`
/// entry and the daemon's runner configuration deserialize through
/// this same struct — the wire contract the "shared struct" rule pins
/// (the settings layer and the daemon can never see different field
/// names or shapes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitIdentity {
    /// The author name every run commit carries, e.g. `Ada Lovelace`.
    #[serde(default)]
    pub author_name: String,
    /// The author email, e.g. `ada@example.com`.
    #[serde(default)]
    pub author_email: String,
    /// The committer name. Empty means the author pair is the
    /// committer pair too.
    #[serde(default)]
    pub committer_name: String,
    /// The committer email. Empty means the author pair is the
    /// committer pair too.
    #[serde(default)]
    pub committer_email: String,
}

impl GitIdentity {
    /// Whether the four fields form a usable identity: both names
    /// non-empty and both addresses in email form (the committer pair
    /// defaults to the author pair when left empty — a settings entry
    /// that spells only the author still resolves).
    pub fn is_complete(&self) -> bool {
        self.validation_errors().is_empty()
    }

    /// What makes the four fields not a usable identity, one message
    /// per defect. Empty means usable.
    pub fn validation_errors(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.author_name.trim().is_empty() {
            errors.push("author_name is empty".to_string());
        }
        if !self.author_email.trim().is_empty() && !is_email(self.author_email.trim()) {
            errors.push(format!(
                "author_email {:?} is not an email address (form person@example.com)",
                self.author_email
            ));
        }
        if self.author_email.trim().is_empty() {
            errors.push("author_email is empty".to_string());
        }
        // The committer pair defaults to the author pair when both are
        // empty; half a pair is a mistake, not a default.
        let committer_named =
            !self.committer_name.trim().is_empty() || !self.committer_email.trim().is_empty();
        if committer_named {
            if self.committer_name.trim().is_empty() {
                errors.push("committer_name is empty".to_string());
            }
            if !self.committer_email.trim().is_empty() && !is_email(self.committer_email.trim()) {
                errors.push(format!(
                    "committer_email {:?} is not an email address (form person@example.com)",
                    self.committer_email
                ));
            }
            if self.committer_email.trim().is_empty() {
                errors.push("committer_email is empty".to_string());
            }
        }
        errors
    }

    /// The usable identity with the committer pair defaulted to the
    /// author pair where empty: `None` when the fields are not usable
    /// ([`GitIdentity::validation_errors`]).
    pub fn resolved(&self) -> Option<GitIdentity> {
        if !self.is_complete() {
            return None;
        }
        let mut identity = self.clone();
        identity.author_name = identity.author_name.trim().to_string();
        identity.author_email = identity.author_email.trim().to_string();
        if identity.committer_name.trim().is_empty() && identity.committer_email.trim().is_empty() {
            identity.committer_name = identity.author_name.clone();
            identity.committer_email = identity.author_email.clone();
        } else {
            identity.committer_name = identity.committer_name.trim().to_string();
            identity.committer_email = identity.committer_email.trim().to_string();
        }
        Some(identity)
    }

    /// Whether the committer pair differs from the author pair: the
    /// only shape the worktree-local config cannot spell alone (the
    /// config's `user.name`/`user.email` name the author; a distinct
    /// committer rides the builder child's `GIT_COMMITTER_*` env).
    pub fn committer_differs(&self) -> bool {
        self.committer_name != self.author_name || self.committer_email != self.author_email
    }
}

/// What a run does when no source resolves a usable identity (issue
/// #291): `ambient_global` keeps the machine's own git config (the
/// pre-#291 shape, the default), `error` refuses the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityFallback {
    /// The identity falls through to whatever the builder machine's
    /// global git config names — the run runs exactly as before a
    /// resolution existed.
    #[default]
    AmbientGlobal,
    /// The run is refused: a run whose identity the configuration
    /// demanded and could not resolve never startles a human with an
    /// unattributed commit.
    Error,
}

impl IdentityFallback {
    /// The fallback's name as the span and the errors spell it.
    pub fn as_str(&self) -> &'static str {
        match self {
            IdentityFallback::AmbientGlobal => "ambient_global",
            IdentityFallback::Error => "error",
        }
    }

    /// The fallback by name (the factory TOML's spelling).
    pub fn parse(word: &str) -> Option<IdentityFallback> {
        match word {
            "ambient_global" => Some(IdentityFallback::AmbientGlobal),
            "error" => Some(IdentityFallback::Error),
            _ => None,
        }
    }
}

/// The factory's `[identity]` table (issue #291) — the definition-wide
/// identity, and the shape of a target's own `identity` override.
/// Every field is optional: a table naming nothing usable falls to the
/// configured fallback (the next source is the factory layer's
/// decision, and the settings are never substituted for a factory
/// block that is present but incomplete).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityConfig {
    /// The author name the run's commits carry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_name: Option<String>,
    /// The author email.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_email: Option<String>,
    /// The committer name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committer_name: Option<String>,
    /// The committer email.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committer_email: Option<String>,
    /// What happens when no source resolves a usable identity.
    /// `ambient_global` by default.
    #[serde(default)]
    pub fallback: IdentityFallback,
}

impl IdentityConfig {
    /// The usable four fields these options spell, or `None`: every
    /// field present, non-empty and in email form where an email.
    fn complete_identity(&self) -> Option<GitIdentity> {
        let identity = GitIdentity {
            author_name: self.author_name.clone()?,
            author_email: self.author_email.clone()?,
            committer_name: self.committer_name.clone()?,
            committer_email: self.committer_email.clone()?,
        };
        identity.is_complete().then_some(identity)
    }

    /// Whether any field is set at all: a present table the resolution
    /// treats as authoritative (the settings are never substituted
    /// under it), even when this table spells nothing usable.
    pub fn names_anything(&self) -> bool {
        self.author_name.is_some()
            || self.author_email.is_some()
            || self.committer_name.is_some()
            || self.committer_email.is_some()
            || self.fallback != IdentityFallback::default()
    }

    /// The configuration defects, one message per defect, each
    /// prefixed with where the table lives (the errors the factory
    /// check and the daemon's startup validation report). Empty means
    /// the table is well-formed.
    pub fn validation_errors(&self, at: &str) -> Vec<String> {
        let mut errors = Vec::new();
        for (field, value) in [
            ("author_name", &self.author_name),
            ("committer_name", &self.committer_name),
        ] {
            if let Some(name) = value {
                if name.trim().is_empty() {
                    errors.push(format!("factory.toml: {at} identity {field} is empty"));
                }
            }
        }
        for (field, value) in [
            ("author_email", &self.author_email),
            ("committer_email", &self.committer_email),
        ] {
            if let Some(email) = value {
                if !email.trim().is_empty() && !is_email(email.trim()) {
                    errors.push(format!(
                        "factory.toml: {at} identity {field} {email:?} is not an \
                         email address (form person@example.com)"
                    ));
                }
            }
        }
        // The committer pair is named together or not at all.
        if self.committer_name.is_some() != self.committer_email.is_some() {
            errors.push(format!(
                "factory.toml: {at} identity names one of the committer fields — \
                 committer_name and committer_email are set together"
            ));
        }
        // The `error` fallback is a demand for a complete, valid
        // identity: the run refuses on anything less, so the table's
        // incompleteness must be caught as a config error, never
        // discovered as a surprise refusal at run time.
        if self.fallback == IdentityFallback::Error {
            let missing: Vec<&str> = [
                ("author_name", self.author_name.is_none()),
                ("author_email", self.author_email.is_none()),
                ("committer_name", self.committer_name.is_none()),
                ("committer_email", self.committer_email.is_none()),
            ]
            .iter()
            .filter(|(_, missing)| *missing)
            .map(|(field, _)| *field)
            .collect();
            if !missing.is_empty() {
                errors.push(format!(
                    "factory.toml: {at} identity fallback = \"error\" requires all \
                     four fields; missing: {}",
                    missing.join(", ")
                ));
            }
        }
        errors
    }
}

/// Where the applied identity came from (the run's `identity_source`
/// span attribute, issue #291): the factory definition or the app's
/// settings store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentitySource {
    /// The factory's `[identity]` table (definition-wide or the
    /// target's own override — both are the factory layer).
    Factory,
    /// The settings store's `identity` entry — only read when the
    /// factory names no `[identity]` table at all.
    Settings,
}

impl IdentitySource {
    /// The source's name as the span attribute spells it.
    pub fn as_str(&self) -> &'static str {
        match self {
            IdentitySource::Factory => "factory",
            IdentitySource::Settings => "settings",
        }
    }
}

/// What the resolution decided for one run (issue #291): a usable
/// identity and where it came from, or the fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// A usable identity resolved; the run writes it and stamps its
    /// source on the span.
    Applied {
        /// The identity to write into the worktree's local git config.
        identity: GitIdentity,
        /// Where the identity came from.
        source: IdentitySource,
    },
    /// No factory table, no usable settings entry, and the fallback is
    /// `ambient_global`: the machine's own git config decides (the
    /// pre-#291 shape, exactly).
    AmbientGlobal,
    /// The configuration demanded an identity it could not resolve
    /// (a `fallback = "error"` table with nothing usable behind it):
    /// the run is refused.
    Refused {
        /// Why the run was refused, the denial's detail.
        reason: String,
    },
}

/// The factory layer's identity for one run: the target's own fields
/// (a per-repo override) fill the definition-wide table's; either
/// table present makes the factory layer the run's authority. `None`
/// when the definition spells no identity at all.
fn factory_layer(
    factory_wide: Option<&IdentityConfig>,
    target_override: Option<&IdentityConfig>,
) -> Option<IdentityConfig> {
    let mut merged = match factory_wide {
        Some(table) if table.names_anything() => table.clone(),
        _ => IdentityConfig {
            author_name: None,
            author_email: None,
            committer_name: None,
            committer_email: None,
            fallback: IdentityFallback::default(),
        },
    };
    let named = merged.names_anything();
    if let Some(override_table) = target_override {
        if override_table.names_anything() {
            if let Some(name) = &override_table.author_name {
                merged.author_name = Some(name.clone());
            }
            if let Some(email) = &override_table.author_email {
                merged.author_email = Some(email.clone());
            }
            if let Some(name) = &override_table.committer_name {
                merged.committer_name = Some(name.clone());
            }
            if let Some(email) = &override_table.committer_email {
                merged.committer_email = Some(email.clone());
            }
            if override_table.fallback != IdentityFallback::default() {
                merged.fallback = override_table.fallback;
            }
            return Some(merged);
        }
    }
    if named {
        Some(merged)
    } else {
        None
    }
}

/// The run's identity resolution (issue #291), the fixed precedence:
///
///   1. the factory layer — the definition's `[identity]` table with
///      the target's own `identity` fields filling it. A present
///      factory table is authoritative: when it spells nothing usable,
///      its fallback decides (the settings are never substituted under
///      a factory block the operator wrote);
///   2. the app settings store's `identity` entry — only when the
///      definition names no identity block at all;
///   3. the configured fallback — `ambient_global` (the pre-#291
///      shape) or `error` (the run is refused).
#[must_use]
pub fn resolve(
    factory_wide: Option<&IdentityConfig>,
    target_override: Option<&IdentityConfig>,
    settings: Option<&GitIdentity>,
) -> Resolution {
    match factory_layer(factory_wide, target_override) {
        Some(table) => match table.complete_identity() {
            Some(identity) => Resolution::Applied {
                identity,
                source: IdentitySource::Factory,
            },
            None if table.fallback == IdentityFallback::Error => Resolution::Refused {
                reason: format!(
                    "the factory's identity configuration is invalid and demands \
                     fallback = \"error\" ({}): no run can start on an unattributed \
                     commit",
                    table.validation_errors("the [identity] table").join("; ")
                ),
            },
            None => Resolution::AmbientGlobal,
        },
        // No factory block: the settings store's turn.
        None => match settings.and_then(GitIdentity::resolved) {
            Some(identity) => Resolution::Applied {
                identity,
                source: IdentitySource::Settings,
            },
            None => Resolution::AmbientGlobal,
        },
    }
}

/// The daemon-startup identity validation (issue #291, step 5): what
/// makes the runner's identity wiring invalid, one message per defect.
/// A non-empty answer blocks queueing — the daemon unwires the runner
/// and reports the defects, never starts a line whose configured
/// identity is demanded error and cannot resolve.
///
/// Checked: every block's own well-formedness (the factory-wide table
/// and each target's override) and the line-level resolution (the
/// factory-wide table against the settings entry) — a definition whose
/// identity resolves to `Refused` never queues a run.
pub fn startup_errors(
    factory_wide: Option<&IdentityConfig>,
    target_overrides: &[(&str, &IdentityConfig)],
    settings: Option<&GitIdentity>,
) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(table) = factory_wide {
        errors.extend(table.validation_errors("the [identity] table"));
    }
    for (repo, table) in target_overrides {
        errors.extend(table.validation_errors(&format!("target {repo}'s identity override")));
    }
    match resolve(factory_wide, None, settings) {
        Resolution::Refused { reason } => {
            errors.push(format!(
                "the runner's identity resolution refuses runs: {reason}"
            ));
        }
        _ => {}
    }
    errors
}

/// The daemon-startup gate's blocking answer (issue #291, step 5): the
/// reason queueing is blocked, when it is. Only the demand blocks — a
/// line whose own resolution is [`Resolution::Refused`] (a `fallback =
/// "error"` identity the configuration cannot produce). The per-block
/// defects without the demand never block queueing: the run-time
/// resolver degrades them per each block's own fallback and [`startup_errors`]
/// names them on stderr.
pub fn startup_block_reason(
    factory_wide: Option<&IdentityConfig>,
    settings: Option<&GitIdentity>,
) -> Option<String> {
    match resolve(factory_wide, None, settings) {
        Resolution::Refused { reason } => Some(reason),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn four(author_email: &str) -> GitIdentity {
        GitIdentity {
            author_name: "Ada Lovelace".to_string(),
            author_email: author_email.to_string(),
            committer_name: "Ada Lovelace".to_string(),
            committer_email: author_email.to_string(),
        }
    }

    fn table(author_email: &str) -> IdentityConfig {
        IdentityConfig {
            author_name: Some("Ada Lovelace".to_string()),
            author_email: Some(author_email.to_string()),
            committer_name: Some("Ada Lovelace".to_string()),
            committer_email: Some(author_email.to_string()),
            fallback: IdentityFallback::AmbientGlobal,
        }
    }

    #[test]
    fn complete_identity_resolves_with_the_fields_named() {
        let identity = four("ada@example.com");
        assert_eq!(identity.validation_errors(), Vec::<String>::new());
        assert_eq!(identity.resolved(), Some(identity.clone()));
        assert!(!identity.committer_differs());
    }

    #[test]
    fn empty_and_malformed_fields_are_named_one_per_defect() {
        let identity = GitIdentity {
            author_name: String::new(),
            author_email: "not-an-email".to_string(),
            committer_name: "Someone".to_string(),
            committer_email: String::new(),
        };
        let errors = identity.validation_errors();
        assert_eq!(errors.len(), 3, "one message per defect: {errors:?}");
        assert!(errors[0].contains("author_name"), "{errors:?}");
        assert!(errors[1].contains("author_email"), "{errors:?}");
        assert!(errors[2].contains("committer_email"), "{errors:?}");
        assert!(identity.resolved().is_none());
    }

    #[test]
    fn the_committer_pair_defaults_to_the_author_pair() {
        let identity = GitIdentity {
            author_name: "Ada Lovelace".to_string(),
            author_email: "ada@example.com".to_string(),
            committer_name: String::new(),
            committer_email: String::new(),
        };
        let resolved = identity
            .resolved()
            .expect("the author-only spelling is usable");
        assert_eq!(resolved.committer_name, identity.author_name);
        assert_eq!(resolved.committer_email, identity.author_email);
        assert!(!resolved.committer_differs());
    }

    #[test]
    fn a_distinct_committer_pair_is_the_env_variant() {
        let identity = GitIdentity {
            author_name: "Ada Lovelace".to_string(),
            author_email: "ada@example.com".to_string(),
            committer_name: "Spiral".to_string(),
            committer_email: "spiral@example.com".to_string(),
        };
        assert!(identity.committer_differs());
    }

    #[test]
    fn the_factory_table_wins_over_the_settings_entry() {
        let identity = table("factory@example.com");
        let resolution = resolve(Some(&identity), None, Some(&four("settings@example.com")));
        match resolution {
            Resolution::Applied { identity, source } => {
                assert_eq!(identity.author_email, "factory@example.com");
                assert_eq!(source, IdentitySource::Factory);
            }
            other => panic!("expected Applied, got {other:?}"),
        }
    }

    #[test]
    fn the_target_override_fills_the_definition_wide_table() {
        let mut target = table("target@example.com");
        target.author_name = None;
        let resolution = resolve(Some(&table("factory@example.com")), Some(&target), None);
        match resolution {
            Resolution::Applied { identity, source } => {
                // The target's fields fill the definition's: the
                // target's email, the definition's name.
                assert_eq!(identity.author_email, "target@example.com");
                assert_eq!(identity.author_name, "Ada Lovelace");
                assert_eq!(source, IdentitySource::Factory);
            }
            other => panic!("expected Applied, got {other:?}"),
        }
    }

    #[test]
    fn the_settings_entry_resolves_when_the_factory_names_no_identity() {
        let resolution = resolve(None, None, Some(&four("settings@example.com")));
        match resolution {
            Resolution::Applied { identity, source } => {
                assert_eq!(identity.author_email, "settings@example.com");
                assert_eq!(source, IdentitySource::Settings);
            }
            other => panic!("expected Applied, got {other:?}"),
        }
    }

    #[test]
    fn no_block_and_no_usable_settings_is_ambient_global() {
        assert_eq!(resolve(None, None, None), Resolution::AmbientGlobal);
        let half = GitIdentity {
            author_name: "Ada Lovelace".to_string(),
            author_email: String::new(),
            committer_name: String::new(),
            committer_email: String::new(),
        };
        assert_eq!(resolve(None, None, Some(&half)), Resolution::AmbientGlobal);
    }

    #[test]
    fn a_present_but_incomplete_factory_table_never_falls_through_to_the_settings() {
        // The factory layer named a table; the settings are never
        // substituted under the operator's own words. Ambient global
        // (the table's fallback) decides.
        let partial = IdentityConfig {
            author_name: Some("Ada Lovelace".to_string()),
            author_email: None,
            committer_name: None,
            committer_email: None,
            fallback: IdentityFallback::AmbientGlobal,
        };
        assert_eq!(
            resolve(Some(&partial), None, Some(&four("settings@example.com")),),
            Resolution::AmbientGlobal
        );
    }

    #[test]
    fn a_partial_error_table_refuses_the_run() {
        let partial = IdentityConfig {
            author_name: Some("Ada Lovelace".to_string()),
            author_email: None,
            committer_name: None,
            committer_email: None,
            fallback: IdentityFallback::Error,
        };
        match resolve(Some(&partial), None, None) {
            Resolution::Refused { reason } => {
                assert!(reason.contains("fallback = \"error\""), "{reason}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn a_complete_error_table_resolves_never_refuses() {
        let mut table = table("ada@example.com");
        table.fallback = IdentityFallback::Error;
        match resolve(Some(&table), None, None) {
            Resolution::Applied { source, .. } => {
                assert_eq!(source, IdentitySource::Factory);
            }
            other => panic!("expected Applied, got {other:?}"),
        }
    }

    #[test]
    fn validation_names_the_error_fallbacks_missing_fields() {
        let mut table = table("ada@example.com");
        table.committer_email = None;
        table.committer_name = None;
        // The demand: the run refuses on anything less than all four.
        table.fallback = IdentityFallback::Error;
        let errors = table.validation_errors("the [identity] table");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("fallback = \"error\" requires all four fields"));
        assert!(
            errors[0].contains("committer_name, committer_email"),
            "{errors:?}"
        );
    }

    #[test]
    fn validation_rejects_a_half_committer_pair_and_bad_emails() {
        let mut table = table("ada@example.com");
        // The half pair: the committer's name named, its email gone.
        table.committer_email = None;
        // The bad author email rides the same table.
        table.author_email = Some("nope".to_string());
        let errors = table.validation_errors("target masoudghanbarii/spiral's identity override");
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("not an email"), "{errors:?}");
        assert!(errors[1].contains("set together"), "{errors:?}");
    }

    #[test]
    fn startup_errors_report_every_defective_block_and_a_refusing_line() {
        let mut target = table("ada@example.com");
        target.author_email = Some("nope".to_string());
        // The half pair: the committer's email gone, the name kept —
        // the factory-wide table's own defect.
        let mut wide = table("ada@example.com");
        wide.committer_email = None;
        let errors = startup_errors(Some(&wide), &[("a/b", &target)], None);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("the [identity] table"), "{errors:?}");
        assert!(
            errors[1].contains("target a/b's identity override"),
            "{errors:?}"
        );
    }

    #[test]
    fn startup_validation_refuses_a_line_whose_resolution_is_refused() {
        let partial = IdentityConfig {
            author_name: Some("Ada Lovelace".to_string()),
            author_email: None,
            committer_name: None,
            committer_email: None,
            fallback: IdentityFallback::Error,
        };
        let errors = startup_errors(Some(&partial), &[], Some(&four("settings@example.com")));
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("requires all four fields"), "{errors:?}");
        assert!(errors[1].contains("refuses runs"), "{errors:?}");
    }

    #[test]
    fn startup_gate_blocks_only_a_refusing_line_and_names_the_demand() {
        // The demand blocks: an `error` fallback the configuration
        // cannot satisfy.
        let partial = IdentityConfig {
            author_name: Some("Ada Lovelace".to_string()),
            author_email: None,
            committer_name: None,
            committer_email: None,
            fallback: IdentityFallback::Error,
        };
        let blocked = startup_block_reason(Some(&partial), None);
        assert!(blocked.is_some(), "the demanded identity is unmeetable");
        // A defective block without the demand never blocks queueing:
        // the run-time resolver degrades it per its fallback.
        let mut ambient = table("ada@example.com");
        ambient.committer_name = Some("Half".to_string());
        assert_eq!(
            startup_block_reason(Some(&ambient), None),
            None,
            "an ambient-fallback defect rides on; the runs decide per run"
        );
    }

    #[test]
    fn the_settings_file_deserializes_through_the_shared_struct() {
        // The wire contract (issue #291, pitfall 3): the settings file
        // the desktop writes deserializes through
        // `spiral_core::app::Settings`, whose `identity` entry is the
        // very `GitIdentity` struct the daemon's runner configuration
        // carries — never a drifted copy with its own field names.
        let text = r#"{
            "onboarding_done": true,
            "identity": {
                "author_name": "Ada Lovelace",
                "author_email": "ada@example.com",
                "committer_name": "Spiral",
                "committer_email": "spiral@example.com"
            }
        }"#;
        let settings: crate::app::Settings =
            serde_json::from_str(text).expect("the settings file parses");
        let identity = settings.identity.expect("the entry rides");
        assert_eq!(identity.author_name, "Ada Lovelace");
        assert_eq!(identity.committer_email, "spiral@example.com");
        assert!(identity.committer_differs());
        // An old settings file (written before #291) carries no entry.
        let old: crate::app::Settings =
            serde_json::from_str(r#"{"onboarding_done": true}"#).expect("the old file parses");
        assert_eq!(old.identity, None);
    }

    #[test]
    fn the_fallback_spell_round_trips() {
        assert_eq!(
            IdentityFallback::parse("ambient_global"),
            Some(IdentityFallback::AmbientGlobal)
        );
        assert_eq!(
            IdentityFallback::parse("error"),
            Some(IdentityFallback::Error)
        );
        assert_eq!(IdentityFallback::parse("other"), None);
        assert_eq!(IdentityFallback::default().as_str(), "ambient_global");
    }
}
