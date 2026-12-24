//! spiral-core::profiles — collision-safe LLM profile names and the
//! fallback-chain mapping over them (issue #308).
//!
//! A profile carries a model identifier, a base URL and an API key
//! reference under a name. Names are derived from model identifiers, and
//! two derivations can land on the same name — onboarding a second model
//! whose derived name matches an existing profile must never silently
//! overwrite the first one: the new profile resolves to a unique
//! suffixed name instead.
//!
//! This module is the pure half of the feature (ADR-0001 D2): name
//! resolution, the 64-character ceiling and the chain-entry mapping.
//! Persistence lives in `spiral_store::profile_store`.

/// Resolved profile names never exceed this many characters.
pub const NAME_LIMIT: usize = 64;

/// Resolve a desired profile name against the names already taken.
///
/// `existing` are the names in the store; `exclude`, when given, is the
/// name of the profile currently being edited — a re-edit never
/// suffixes against itself, so a profile keeps its own name. When the
/// desired name collides, a numeric suffix (`-2`, `-3`, …) makes it
/// unique; the base is trimmed as needed so the resolved name never
/// exceeds [`NAME_LIMIT`] characters.
#[must_use]
pub fn resolve_name(desired: &str, existing: &[String], exclude: Option<&str>) -> String {
    let taken = |name: &str| match exclude {
        Some(mine) if name == mine => false,
        _ => existing.iter().any(|held| held == name),
    };
    if !taken(desired) {
        return desired.to_string();
    }
    // The suffix starts at 2: a desired name that matches an existing
    // profile's name (`-1` would be indistinguishable from no suffix).
    let mut suffix = 2;
    loop {
        let tail = format!("-{suffix}");
        // Trim the base so base + tail fits the limit.
        let budget = NAME_LIMIT.saturating_sub(tail.chars().count());
        let mut base: String = desired.chars().take(budget).collect();
        // Keep the trim from splitting a multi-byte character: walk the
        // base back to its last character boundary.
        while !base.is_char_boundary(base.len()) {
            base.pop();
        }
        let candidate = format!("{base}{tail}");
        if !taken(&candidate) {
            return candidate;
        }
        suffix += 1;
    }
}

/// A profile's model identifier as a fallback-chain entry:
/// `provider/model`. The identifier is already in that shape, so the
/// mapping is the identifier itself; a profile with an empty identifier
/// contributes no entry.
#[must_use]
pub fn chain_entry(model: &str) -> Option<String> {
    let trimmed = model.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// A fallback chain mapped over profiles: every profile whose name the
/// chain references, in chain order, as `provider/model` chain entries.
///
/// This is the daemon's integration with the profile store (issue #308):
/// the chain names profiles by their resolved names, and the run walks
/// the entries the profiles resolve to. A name the chain references
/// without a matching profile keeps the chain text as its own entry —
/// the fallback chain stays exactly as configured when no profile
/// matches. An empty model identifier contributes no entry.
#[must_use]
pub fn chain_for(chain: &[String], profiles: &[Profile]) -> Vec<String> {
    let mut entries = Vec::new();
    for wanted in chain {
        let matched = profiles.iter().find(|profile| &profile.name == wanted);
        match matched.and_then(|profile| chain_entry(&profile.model)) {
            Some(entry) => entries.push(entry),
            None => entries.push(wanted.clone()),
        }
    }
    entries
}

/// One LLM profile's pure shape: what a profile *is*, without where it
/// lives. Persistence lives in `spiral_store::profile_store`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// The profile's resolved name — unique in the store.
    pub name: String,
    /// The model identifier (`provider/model`), the chain-entry shape.
    pub model: String,
    /// The provider's base URL.
    pub base_url: String,
    /// Where the API key lives (a reference, never the key itself).
    pub api_key_ref: String,
}

impl Profile {
    /// A profile carrying everything the issue names.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        model: impl Into<String>,
        base_url: impl Into<String>,
        api_key_ref: impl Into<String>,
    ) -> Profile {
        Profile {
            name: name.into(),
            model: model.into(),
            base_url: base_url.into(),
            api_key_ref: api_key_ref.into(),
        }
    }

    /// The chain entry this profile contributes to the fallback chain.
    #[must_use]
    pub fn chain_entry(&self) -> Option<String> {
        chain_entry(&self.model)
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    // ------------------------------------------------- collision suffixing

    #[test]
    fn a_colliding_desired_name_resolves_to_a_suffixed_name() {
        let taken = names(&["glm"]);
        assert_eq!(resolve_name("glm", &taken, None), "glm-2");
        // The next free suffix follows the taken ones.
        let taken = names(&["glm", "glm-2"]);
        assert_eq!(resolve_name("glm", &taken, None), "glm-3");
        // A free desired name is taken as-is.
        assert_eq!(resolve_name("fresh", &taken, None), "fresh");
    }

    #[test]
    fn the_regression_two_profiles_one_derived_name() {
        // Issue #308's pitfall, end to end at the pure layer: onboarding
        // a second model whose derived name collides with the first
        // profile must not touch the first — it resolves to its own
        // suffixed name, and the first's base URL and API key reference
        // are exactly what they were.
        let first = Profile::new(
            "glm",
            "ollama-cloud/glm-5.3",
            "https://glm.example/v1",
            "env:GLM_API_KEY",
        );
        let second_model = Profile::new(
            "glm",
            "ollama-cloud/glm-5.3-flash",
            "https://glm-flash.example/v1",
            "env:GLM_FLASH_API_KEY",
        );

        // The second profile's name resolves against the first's name.
        let taken = names(&[first.name.as_str()]);
        let resolved = resolve_name(&second_model.name, &taken, None);
        assert_eq!(resolved, "glm-2");
        let second = Profile::new(
            resolved,
            second_model.model,
            second_model.base_url,
            second_model.api_key_ref,
        );

        // The first profile is untouched: same name, base URL, key.
        assert_eq!(first.name, "glm");
        assert_eq!(first.base_url, "https://glm.example/v1");
        assert_eq!(first.api_key_ref, "env:GLM_API_KEY");
        // And the two are distinct entries in one store.
        assert_ne!(first.name, second.name);
        assert_ne!(first.model, second.model);
    }

    // ------------------------------------------------------ the 64 ceiling

    #[test]
    fn the_regression_exactly_64_chars_stays_within_the_limit_when_suffixed() {
        // The issue's pitfall: a derived name at the ceiling, suffixed,
        // would exceed 64 characters — the base is trimmed first.
        let desired = "z".repeat(NAME_LIMIT);
        assert_eq!(desired.chars().count(), NAME_LIMIT);
        let taken = names(&[desired.as_str()]);
        let resolved = resolve_name(&desired, &taken, None);
        assert!(
            resolved.chars().count() <= NAME_LIMIT,
            "resolved name {:?} is {} chars, over the limit",
            resolved,
            resolved.chars().count()
        );
        // The base was trimmed to make room for the suffix.
        assert!(resolved.starts_with(&"z".repeat(NAME_LIMIT - 2)));
        assert!(resolved.ends_with("-2"));
        assert_eq!(resolved.chars().count(), NAME_LIMIT);
        // And the resolved name is unique among the taken names.
        assert!(!taken.iter().any(|held| held == &resolved));
    }

    #[test]
    fn a_suffixed_name_never_exceeds_the_limit_for_any_base_length() {
        for len in [60usize, 61, 62, 63, 64, 65, 80, 200] {
            let desired: String = (0..len)
                .map(|i| char::from(b'a' + (i % 26) as u8))
                .collect();
            let taken = names(&[desired.as_str()]);
            let resolved = resolve_name(&desired, &taken, None);
            assert!(
                resolved.chars().count() <= NAME_LIMIT,
                "base of {len} chars resolved to {} chars",
                resolved.chars().count()
            );
            assert!(resolved != desired);
        }
    }

    #[test]
    fn long_unbroken_bases_stay_valid_utf8_when_trimmed() {
        // A base of multi-byte characters: the trim never splits one.
        let desired = "模".repeat(40);
        let taken = names(&[desired.as_str()]);
        let resolved = resolve_name(&desired, &taken, None);
        assert!(resolved.chars().count() <= NAME_LIMIT);
        assert!(resolved
            .chars()
            .all(|c| c == '模' || c == '-' || c.is_ascii_digit()));
    }

    // ------------------------------------------------------------- re-edit

    #[test]
    fn the_regression_re_editing_keeps_the_profiles_own_name() {
        // The issue's pitfall: the profile being edited is excluded from
        // the collision set, so re-editing never suffixes against itself.
        let profile = Profile::new(
            "glm",
            "ollama-cloud/glm-5.3",
            "https://glm.example/v1",
            "env:GLM_API_KEY",
        );
        let others = names(&["other"]);
        // The profile's own name is the desired name, and it is the one
        // being edited: excluded.
        let resolved = resolve_name(&profile.name, &others, Some(&profile.name));
        assert_eq!(resolved, "glm");
        // Without the exclusion the same input would collide and suffix.
        let collided = resolve_name(&profile.name, &["glm".into(), "other".into()], None);
        assert_eq!(collided, "glm-2");
    }

    #[test]
    fn exclusion_matches_the_name_not_the_position() {
        // The exclude is a name: when the desired name *is* the excluded
        // one, it is free again — a re-edit keeps its own name. Another
        // profile holding the desired name still forces a suffix.
        let taken = names(&["glm", "glm-2"]);
        assert_eq!(resolve_name("glm", &taken, Some("glm")), "glm");
        assert_eq!(resolve_name("glm-2", &taken, Some("glm-2")), "glm-2");
        // Excluding a name nobody holds changes nothing.
        assert_eq!(resolve_name("glm", &taken, Some("other")), "glm-3");
    }

    // ---------------------------------------------------- chain integration

    #[test]
    fn chain_entries_carry_profiles_models_in_chain_order() {
        let profiles = vec![
            Profile::new(
                "glm",
                "ollama-cloud/glm-5.3",
                "https://glm.example/v1",
                "env:K",
            ),
            Profile::new(
                "flash",
                "ollama-cloud/glm-5.3-flash",
                "https://f.example/v1",
                "env:K2",
            ),
        ];
        // The chain references profiles by their resolved names.
        let chain = names(&["glm", "flash", "glm"]);
        let mapped = chain_for(&chain, &profiles);
        assert_eq!(
            mapped,
            names(&[
                "ollama-cloud/glm-5.3",
                "ollama-cloud/glm-5.3-flash",
                "ollama-cloud/glm-5.3",
            ])
        );
    }

    #[test]
    fn a_chain_entry_without_a_matching_profile_is_kept_as_is() {
        // The no-profiles behavior is unchanged: an unresolvable entry
        // stays the chain text itself.
        let profiles = vec![Profile::new("glm", "ollama-cloud/glm-5.3", "u", "k")];
        let chain = names(&["glm", "some-other/model", ""]);
        let mapped = chain_for(&chain, &profiles);
        assert_eq!(
            mapped,
            names(&["ollama-cloud/glm-5.3", "some-other/model", ""])
        );
    }

    #[test]
    fn an_empty_chain_and_no_profiles_map_trivially() {
        assert!(chain_for(&[], &[]).is_empty());
        // With no profiles, every entry maps to itself.
        let chain = names(&["a/b", ""]);
        assert_eq!(chain_for(&chain, &[]), chain);
    }

    #[test]
    fn a_profiles_chain_entry_is_its_model_identifier() {
        let profile = Profile::new("glm", "ollama-cloud/glm-5.3", "u", "k");
        assert_eq!(
            profile.chain_entry().as_deref(),
            Some("ollama-cloud/glm-5.3")
        );
        assert_eq!(chain_entry(""), None);
        assert_eq!(chain_entry("  "), None);
        assert_eq!(chain_entry(" p/m ").as_deref(), Some("p/m"));
    }
}
