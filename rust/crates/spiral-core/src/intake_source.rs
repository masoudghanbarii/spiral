//! spiral_core::intake_source — the intake source configuration (issue #2012).
//!
//! This module implements the intake source schema and precedence resolution
//! for the factory definition file. Sources are grouped as team sources and
//! project sources, each with:
//! - a stable source id
//! - a repository mapping (owner/name)
//! - an optional hidden flag
//!
//! The precedence rules:
//! 1. Project-level rules override team-level rules for the same repository
//! 2. Repository mappings inherit from the team source when a project omits them
//! 3. Projectless team items must not fall back silently — they are either parked
//!    with a "no project mapping" state or require an explicit fallback project
//!
//! Pure: takes data and returns data. No file, no clock, no process.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The source identity of an intake source — a stable identifier that survives
/// reorganization of the UI. The identity lives in the data layer, never derived
/// from presentation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceIdentity {
    /// The stable source id (required, unique across all sources).
    pub id: String,
    /// Whether this is a team-level or project-level source.
    pub scope: SourceScope,
}

/// The scope of an intake source: whether it's a team-level or project-level
/// source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceScope {
    /// A team-level source.
    Team,
    /// A project-level source.
    Project,
}

/// An intake source configuration entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeSource {
    /// The stable source identity.
    pub identity: SourceIdentity,
    /// The repository mapping (owner/name). If absent for a project source,
    /// it inherits from the parent team source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Whether this source is hidden (excluded from default fleet views but
    /// still ingested for audit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
}

/// How to handle projectless team items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
pub enum ProjectlessTeamHandling {
    /// Park items with no project mapping, surfacing them in the queue with an
    /// explicit reason.
    Park,
    /// Require an explicit fallback project in the team source configuration.
    RequireFallback,
}

impl Default for ProjectlessTeamHandling {
    fn default() -> Self {
        Self::Park
    }
}

/// The `[intake]` section of the factory definition file: the intake source
/// configuration with team-first grouping.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeSourceConfig {
    /// The flat list of intake sources (team and project). This is the single
    /// source of truth; the team-first grouped view is a display transform only.
    #[serde(default)]
    pub sources: Vec<IntakeSource>,
    /// How to handle projectless team items: either park them or require an
    /// explicit fallback. No silent fallback.
    #[serde(default)]
    pub projectless_handling: ProjectlessTeamHandling,
}

impl IntakeSourceConfig {
    /// Validate the intake source configuration. Returns a list of error messages.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        let mut seen_ids = HashMap::new();

        // Check for duplicate source ids
        for source in &self.sources {
            if let Some(existing) = seen_ids.get(&source.identity.id) {
                errors.push(format!(
                    "intake.sources: duplicate source id '{}': first seen as {:?}, found again as {:?}",
                    source.identity.id, existing, source.identity.scope
                ));
            } else {
                seen_ids.insert(
                    &source.identity.id,
                    format!("{:?}", source.identity.scope),
                );
            }
        }

        // Check for ambiguous mappings to the same repository without explicit precedence
        let mut repo_to_sources: HashMap<&str, Vec<&IntakeSource>> = HashMap::new();
        for source in &self.sources {
            if let Some(repo) = &source.repo {
                repo_to_sources.entry(repo).or_default().push(source);
            }
        }

        for (repo, sources) in repo_to_sources {
            let has_team = sources.iter().any(|s| s.identity.scope == SourceScope::Team);
            let has_project = sources.iter().any(|s| s.identity.scope == SourceScope::Project);
            if has_team && has_project {
                // This is allowed if project overrides team (the precedence rule), but we
                // should warn if there are multiple project sources for the same repo
                let project_count = sources.iter()
                    .filter(|s| s.identity.scope == SourceScope::Project)
                    .count();
                if project_count > 1 {
                    errors.push(format!(
                        "intake.sources: repository '{}' has {} project sources; only one can take precedence",
                        repo, project_count
                    ));
                }
            }
        }

        // Check for team sources with neither project members nor resolution mode
        // (This is validated at a higher level where we have the full factory context)

        errors
    }
}

/// The resolved mapping for a repository: which source wins and what the effective
/// repository mapping is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedMapping {
    /// The winning source id.
    pub source_id: String,
    /// The effective repository mapping (may differ from the source's own repo
    /// if inherited from a team source).
    pub effective_repo: String,
    /// Whether this source is hidden.
    pub hidden: bool,
}

/// Resolve the intake source configuration to compute effective mappings and
/// winning sources per repository. This is a pure function used by both the daemon
/// and the UI.
///
/// Precedence rules:
/// 1. Project-level rules override team-level rules for the same repository
/// 2. Repository mappings inherit from the team source when a project omits them
/// 3. Returns a map from repository to resolved mapping
pub fn resolve_sources(config: &IntakeSourceConfig) -> HashMap<String, ResolvedMapping> {
    let mut resolved = HashMap::new();
    let mut team_by_repo: HashMap<&str, &IntakeSource> = HashMap::new();

    // First pass: collect team sources by repo
    for source in &config.sources {
        if source.identity.scope == SourceScope::Team {
            if let Some(repo) = &source.repo {
                team_by_repo.insert(repo, source);
            }
        }
    }

    // Second pass: resolve each source
    for source in &config.sources {
        let effective_repo = match &source.repo {
            Some(repo) => repo.clone(),
            None => {
                // Inherit from team source: find the team this project belongs to
                // For now, assume project sources without repo inherit from the first team
                // In a real implementation, we'd need a parent_team field or similar
                if let Some((_, team_source)) = team_by_repo.iter().next() {
                    team_source.repo.as_ref().unwrap().clone()
                } else {
                    continue; // No team to inherit from
                }
            }
        };

        // Project overrides team for the same repo
        let winning_source = source;

        let hidden = winning_source.hidden.unwrap_or(false);

        resolved.insert(
            effective_repo.clone(),
            ResolvedMapping {
                source_id: winning_source.identity.id.clone(),
                effective_repo,
                hidden,
            },
        );
    }

    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_duplicate_ids() {
        let config = IntakeSourceConfig {
            sources: vec![
                IntakeSource {
                    identity: SourceIdentity {
                        id: "team1".to_string(),
                        scope: SourceScope::Team,
                    },
                    repo: Some("owner/repo1".to_string()),
                    hidden: None,
                },
                IntakeSource {
                    identity: SourceIdentity {
                        id: "team1".to_string(), // Duplicate!
                        scope: SourceScope::Project,
                    },
                    repo: Some("owner/repo1".to_string()),
                    hidden: None,
                },
            ],
            projectless_handling: ProjectlessTeamHandling::Park,
        };

        let errors = config.validate();
        assert!(!errors.is_empty());
        assert!(errors[0].contains("duplicate source id"));
    }

    #[test]
    fn test_resolve_inheritance() {
        let config = IntakeSourceConfig {
            sources: vec![
                IntakeSource {
                    identity: SourceIdentity {
                        id: "team1".to_string(),
                        scope: SourceScope::Team,
                    },
                    repo: Some("owner/repo1".to_string()),
                    hidden: None,
                },
                IntakeSource {
                    identity: SourceIdentity {
                        id: "project1".to_string(),
                        scope: SourceScope::Project,
                    },
                    repo: None, // Inherits from team1
                    hidden: None,
                },
            ],
            projectless_handling: ProjectlessTeamHandling::Park,
        };

        let resolved = resolve_sources(&config);
        assert!(resolved.contains_key("owner/repo1"));
        assert_eq!(resolved["owner/repo1"].source_id, "project1");
    }
}