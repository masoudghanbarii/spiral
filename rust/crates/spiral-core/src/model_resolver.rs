//! spiral_core::model_resolver — model/profile resolution with multi-level
//! fallback chain (issue #323).
//!
//! The resolver takes a model identifier string and resolves it to a
//! human-readable profile name through a three-level fallback chain:
//!
//! 1. **Exact match**: the identifier matches a known profile exactly.
//! 2. **Active profile**: fall back to the currently active profile.
//! 3. **Raw identifier**: use the identifier string as-is.
//!
//! This ensures that model strings recorded on spans or runs are always
//! resolvable to a display name, even when profiles are renamed, retired,
//! or when a run used a model that was never registered as a named profile.
//!
//! Pure: takes data and returns data — no I/O, no clock, no spawning
//! (ADR-0001 D2).

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// The fallback level used when resolving a model identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionLevel {
    /// The identifier matched a known profile exactly.
    ExactMatch,
    /// The identifier did not match; fell back to the active profile.
    ActiveProfile,
    /// The identifier did not match and no active profile is set;
    /// using the raw identifier string.
    RawIdentifier,
}

/// A resolved model: the display name and which fallback level was used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModel {
    /// The display name (human-readable profile name or raw identifier).
    pub display_name: String,
    /// The raw identifier string that was resolved.
    pub raw_identifier: String,
    /// Which fallback level was used to resolve the identifier.
    pub level: ResolutionLevel,
}

/// The model/profile resolver with multi-level fallback chain.
///
/// Holds the set of known profiles (from the factory definition) and the
/// currently active profile identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProfileResolver {
    /// The set of known profile identifiers.
    known_profiles: HashSet<String>,
    /// The currently active profile identifier, if any.
    active_profile: Option<String>,
}

impl ModelProfileResolver {
    /// Create a new resolver with the given known profiles and active profile.
    ///
    /// # Arguments
    ///
    /// * `known_profiles` - An iterable of profile identifiers (e.g., from factory.models.chain).
    /// * `active_profile` - The currently active profile identifier, or `None`.
    pub fn new<I, S>(known_profiles: I, active_profile: Option<S>) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            known_profiles: known_profiles
                .into_iter()
                .map(|p| p.into())
                .collect(),
            active_profile: active_profile.map(|p| p.into()),
        }
    }

    /// Resolve a model identifier through the fallback chain.
    ///
    /// The resolution order:
    ///
    /// 1. **Exact match**: If the identifier matches a known profile,
    ///    return it with `ResolutionLevel::ExactMatch`.
    ///
    /// 2. **Active profile**: If the identifier does not match but an
    ///    active profile is set, return the active profile with
    ///    `ResolutionLevel::ActiveProfile`.
    ///
    /// 3. **Raw identifier**: If neither of the above applies, return the
    ///    raw identifier string with `ResolutionLevel::RawIdentifier`.
    ///
    /// # Pitfalls handled
    ///
    /// - **Pitfall 1**: Never returns an empty or null display name for
    ///   any non-empty input.
    /// - **Pitfall 2**: Non-empty router-style strings that don't match
    ///   are treated as distinct cases and fall through to the next level,
    ///   not short-circuited by truthiness.
    /// - **Pitfall 3**: The full three-level chain is attempted in order.
    ///
    /// # Arguments
    ///
    /// * `identifier` - The model identifier string to resolve.
    ///
    /// # Returns
    ///
    /// A [`ResolvedModel`] containing the display name, raw identifier,
    /// and the resolution level used.
    pub fn resolve(&self, identifier: &str) -> ResolvedModel {
        // Handle empty identifier: return empty display name with RawIdentifier
        if identifier.is_empty() {
            return ResolvedModel {
                display_name: String::new(),
                raw_identifier: String::new(),
                level: ResolutionLevel::RawIdentifier,
            };
        }

        // Level 1: Exact match
        if self.known_profiles.contains(identifier) {
            return ResolvedModel {
                display_name: identifier.to_string(),
                raw_identifier: identifier.to_string(),
                level: ResolutionLevel::ExactMatch,
            };
        }

        // Level 2: Active profile fallback
        if let Some(ref active) = self.active_profile {
            return ResolvedModel {
                display_name: active.clone(),
                raw_identifier: identifier.to_string(),
                level: ResolutionLevel::ActiveProfile,
            };
        }

        // Level 3: Raw identifier as last resort
        ResolvedModel {
            display_name: identifier.to_string(),
            raw_identifier: identifier.to_string(),
            level: ResolutionLevel::RawIdentifier,
        }
    }

    /// Check if an identifier matches any known profile.
    pub fn is_known(&self, identifier: &str) -> bool {
        self.known_profiles.contains(identifier)
    }

    /// Get the currently active profile, if any.
    pub fn active_profile(&self) -> Option<&str> {
        self.active_profile.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_match_returns_exact_match_level() {
        let resolver = ModelProfileResolver::new(vec!["gpt-4", "claude-3"], Some("gpt-4"));
        let resolved = resolver.resolve("gpt-4");

        assert_eq!(resolved.display_name, "gpt-4");
        assert_eq!(resolved.raw_identifier, "gpt-4");
        assert_eq!(resolved.level, ResolutionLevel::ExactMatch);
    }

    #[test]
    fn unknown_identifier_with_active_profile_falls_back_to_active() {
        let resolver = ModelProfileResolver::new(vec!["gpt-4", "claude-3"], Some("gpt-4"));
        let resolved = resolver.resolve("unknown-model");

        assert_eq!(resolved.display_name, "gpt-4");
        assert_eq!(resolved.raw_identifier, "unknown-model");
        assert_eq!(resolved.level, ResolutionLevel::ActiveProfile);
    }

    #[test]
    fn unknown_identifier_without_active_profile_uses_raw_string() {
        let resolver = ModelProfileResolver::new(vec!["gpt-4", "claude-3"], None);
        let resolved = resolver.resolve("unknown-model");

        assert_eq!(resolved.display_name, "unknown-model");
        assert_eq!(resolved.raw_identifier, "unknown-model");
        assert_eq!(resolved.level, ResolutionLevel::RawIdentifier);
    }

    #[test]
    fn empty_identifier_returns_empty_display() {
        let resolver = ModelProfileResolver::new(vec!["gpt-4"], Some("gpt-4"));
        let resolved = resolver.resolve("");

        assert_eq!(resolved.display_name, "");
        assert_eq!(resolved.raw_identifier, "");
        assert_eq!(resolved.level, ResolutionLevel::RawIdentifier);
    }

    #[test]
    fn router_style_string_falls_through_to_active_profile() {
        // Pitfall 2: a router string is truthy but doesn't match any profile.
        let resolver = ModelProfileResolver::new(vec!["gpt-4"], Some("gpt-4"));
        let resolved = resolver.resolve("router:openai/gpt-4");

        assert_eq!(resolved.display_name, "gpt-4");
        assert_eq!(resolved.raw_identifier, "router:openai/gpt-4");
        assert_eq!(resolved.level, ResolutionLevel::ActiveProfile);
    }

    #[test]
    fn three_level_chain_exercised_in_order() {
        // Pitfall 3: verify the full three-level chain is attempted in order.
        let resolver = ModelProfileResolver::new(vec!["known"], Some("active"));

        // Level 1: exact match
        let r1 = resolver.resolve("known");
        assert_eq!(r1.level, ResolutionLevel::ExactMatch);

        // Level 2: active profile fallback
        let r2 = resolver.resolve("unknown");
        assert_eq!(r2.level, ResolutionLevel::ActiveProfile);

        // Level 3: raw identifier
        let resolver_no_active = ModelProfileResolver::new(vec!["known"], None);
        let r3 = resolver_no_active.resolve("unknown");
        assert_eq!(r3.level, ResolutionLevel::RawIdentifier);
    }

    #[test]
    fn never_returns_empty_display_for_non_empty_input() {
        // Pitfall 1: resolver must never return empty display for non-empty input.
        let resolver: ModelProfileResolver = ModelProfileResolver::new(Vec::<String>::new(), None::<String>);
        let resolved = resolver.resolve("some-model");

        assert!(!resolved.display_name.is_empty());
        assert_eq!(resolved.display_name, "some-model");
    }
}