//! spiral_store::health — the per-repo health URLs the post-release
//! watch probes (ADR-0001 D7, issue #34). The `$SPIRAL_HOME/local.toml`
//! file holds a `[health]` table mapping `owner/repo` to the URL every
//! watch probe of that target calls:
//!
//! ```toml
//! [health]
//! "octo/sp" = "http://sp.internal:8080/healthz"
//! ```
//!
//! The URL is local configuration, not telemetry: it never lands in a
//! span (issue #34) — the watch records `attrs.repo`, `attrs.tag` and
//! the probe result only. A missing or unparsable `local.toml` is an
//! empty map: nothing is watched, and nothing fails.

use spiral_core::watch::health_urls;
use std::collections::HashMap;
use std::path::Path;

/// The `[health]` table of the home's `local.toml`: `owner/repo` → the
/// health URL the target's watch probes. A file that cannot be read or
/// parsed is an empty map — watching off, never a crash (issue #34).
pub fn health_urls_from_home(home: &Path) -> HashMap<String, String> {
    match std::fs::read_to_string(home.join("local.toml")) {
        Ok(text) => health_urls(&text),
        Err(_) => HashMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A home with a `local.toml` carrying the `[health]` table.
    #[test]
    fn reads_the_health_table_of_the_homes_local_toml() {
        let dir = std::env::temp_dir().join(format!(
            "spiral-health-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp home");
        std::fs::write(
            dir.join("local.toml"),
            "opencode_path = \"opencode\"\n\n[health]\n\"octo/sp\" = \"http://sp:8080/healthz\"\n",
        )
        .expect("local.toml");
        let urls = health_urls_from_home(&dir);
        assert_eq!(
            urls.get("octo/sp").map(String::as_str),
            Some("http://sp:8080/healthz")
        );
    }

    /// A home without a `local.toml` is an empty config.
    #[test]
    fn a_home_without_local_toml_is_an_empty_config() {
        let dir = std::env::temp_dir().join("spiral-health-missing");
        assert!(health_urls_from_home(&dir).is_empty());
    }
}
