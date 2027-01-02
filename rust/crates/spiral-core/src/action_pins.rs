//! spiral_core::action_pins - immutable `uses:` pinning audit for CI
//! workflows (issue #753).
//!
//! Mirrors `scripts/check_workflow_pins.py` in pure Rust so `cargo test
//! --workspace` (which `scripts/ci.sh` runs on every pull request) enforces
//! it directly: a full 40-hex commit SHA always passes; branch-like refs
//! (`@main`, `@master`, `@latest`, ...) always fail, even if baselined;
//! mutable tags pass only when explicitly listed in the baseline and mapped
//! to a full commit SHA in the audit report; and stale baseline entries fail
//! so the baseline cannot rot.
//!
//! Pure functions over text: reading `.github/workflows` belongs to the
//! caller (tests or CI), keeping `spiral-core` free of filesystem I/O
//! (ADR-0001 D2).

use std::collections::{BTreeMap, BTreeSet};

/// Ref names that name a moving branch or floating alias, never a commit.
pub const BRANCH_LIKE_REFS: [&str; 5] = ["main", "master", "latest", "head", "default"];

/// True when `value` is exactly 40 lowercase hex characters (a full commit SHA).
#[must_use]
pub fn is_full_commit_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// True when `uses_ref` pins a remote action to a full 40-hex commit SHA.
#[must_use]
pub fn is_pinned_uses(uses_ref: &str) -> bool {
    uses_ref
        .rsplit_once('@')
        .is_some_and(|(action, sha)| !action.is_empty() && is_full_commit_sha(sha))
}

/// True when the part after `@` names a moving branch or floating alias.
#[must_use]
pub fn is_branch_like_uses(uses_ref: &str) -> bool {
    uses_ref
        .rsplit_once('@')
        .is_some_and(|(_, name)| BRANCH_LIKE_REFS.contains(&name.to_ascii_lowercase().as_str()))
}

/// The action reference on a workflow line (`uses: ...`, `- uses: ...`, or a
/// flow mapping `{ uses: ... }`), quotes stripped; `None` when the line has
/// no `uses:` key (comments included).
#[must_use]
pub fn parse_uses_ref(line: &str) -> Option<String> {
    for (idx, _) in line.match_indices("uses:") {
        let before = line[..idx].trim_end();
        let at_key = before.is_empty()
            || before.ends_with('{')
            || before.ends_with(',')
            || before
                .strip_suffix('-')
                .is_some_and(|head| head.is_empty() || head.ends_with(' '));
        if !at_key {
            continue;
        }
        let rest = line[idx + "uses:".len()..].trim_start();
        let end = rest
            .find(|c: char| c.is_whitespace() || c == ',' || c == '}')
            .unwrap_or(rest.len());
        let token = &rest[..end];
        if token.is_empty() {
            continue;
        }
        let unquoted = token
            .strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            .or_else(|| token.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')))
            .unwrap_or(token);
        return Some(unquoted.to_string());
    }
    None
}

/// The baseline set parsed from `workflow_pin_baseline.txt` text (blank
/// lines and `#` comments ignored).
#[must_use]
pub fn parse_baseline(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// The `ref -> resolved SHA` table from `docs/audit/workflow-pins.md`.
fn audit_sha_map(audit_text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in audit_text.lines() {
        let line = line.trim();
        if !line.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if cells.len() < 4 {
            continue;
        }
        let key = cells[1].trim_matches('`').trim();
        let sha = cells[2].trim_matches('`').trim();
        if key.contains('@') {
            map.insert(key.to_string(), sha.to_string());
        }
    }
    map
}

/// Audit `(file name, YAML text)` workflow files against `baseline` and the
/// pin audit report text. Returns a list of human-readable violations; an
/// empty vector means every `uses:` is pinned, local, or explicitly
/// baselined with an audited SHA resolution, and the baseline has no stale
/// entries. Branch-like refs fail regardless of the baseline.
#[must_use]
pub fn audit_workflows(
    workflows: &[(String, String)],
    baseline: &BTreeSet<String>,
    audit_text: &str,
) -> Vec<String> {
    let audit_shas = audit_sha_map(audit_text);
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut violations = Vec::new();

    for (name, content) in workflows {
        for (index, line) in content.lines().enumerate() {
            let line_no = index + 1;
            let Some(uses_ref) = parse_uses_ref(line) else {
                continue;
            };
            // Local composite actions live in this repository and ship with
            // the reviewed checkout, not an upstream tag.
            if uses_ref.starts_with("./") {
                continue;
            }
            used.insert(uses_ref.clone());
            let Some((_, ref_name)) = uses_ref.rsplit_once('@') else {
                violations.push(format!(
                    "{name}:{line_no}: `{uses_ref}` has no `@ref`; pin it to a full commit SHA"
                ));
                continue;
            };
            if is_full_commit_sha(ref_name) {
                continue;
            }
            if is_branch_like_uses(&uses_ref) {
                violations.push(format!(
                    "{name}:{line_no}: `{uses_ref}` uses a mutable branch-like ref; pin to a full commit SHA"
                ));
                continue;
            }
            if !baseline.contains(&uses_ref) {
                violations.push(format!(
                    "{name}:{line_no}: `{uses_ref}` is a mutable ref and is not pinned to a full commit SHA"
                ));
                continue;
            }
            match audit_shas.get(&uses_ref) {
                Some(sha) if is_full_commit_sha(sha) => {}
                _ => violations.push(format!(
                    "{name}:{line_no}: baselined `{uses_ref}` has no full commit SHA resolution in the pin audit report"
                )),
            }
        }
    }

    for entry in baseline {
        if !used.contains(entry) {
            violations.push(format!(
                "stale baseline entry `{entry}`: no workflow uses it (remove it from the baseline)"
            ));
        }
    }

    violations
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "3d3c42e5aac5ba805825da76410c181273ba90b1";

    #[test]
    fn full_sha_rule_accepts_only_40_hex() {
        assert!(is_full_commit_sha(SHA));
        assert!(!is_full_commit_sha("3d3c42e"));
        assert!(!is_full_commit_sha(&"g".repeat(40)));
        assert!(!is_full_commit_sha(&"A".repeat(40)));
        assert!(is_pinned_uses(&format!("actions/checkout@{SHA}")));
        assert!(!is_pinned_uses("actions/checkout@v7"));
        assert!(!is_pinned_uses("actions/checkout@main"));
        assert!(!is_pinned_uses("actions/checkout"));
    }

    #[test]
    fn parses_block_flow_and_quoted_uses_lines() {
        assert_eq!(
            parse_uses_ref("      - uses: actions/checkout@v7").as_deref(),
            Some("actions/checkout@v7")
        );
        assert_eq!(
            parse_uses_ref("  uses: 'owner/repo@deadbeef' # comment").as_deref(),
            Some("owner/repo@deadbeef")
        );
        assert_eq!(
            parse_uses_ref("  - { uses: \"owner/repo@v1\", with: {} }").as_deref(),
            Some("owner/repo@v1")
        );
        assert_eq!(parse_uses_ref("      # uses: owner/repo@main"), None);
        assert_eq!(parse_uses_ref("run: echo uses:hi"), None);
    }

    #[test]
    fn audit_blocks_mutable_refs_and_allows_full_shas() {
        let baseline = BTreeSet::new();
        let audit = "";
        let files = vec![(
            "bad.yml".to_string(),
            "steps:\n  - uses: actions/checkout@main\n  - uses: actions/checkout@v7\n  - uses: actions/checkout\n"
                .to_string(),
        )];
        let violations = audit_workflows(&files, &baseline, audit);
        assert_eq!(violations.len(), 3, "{violations:?}");

        let good = vec![(
            "good.yml".to_string(),
            format!(
                "steps:\n  - uses: actions/checkout@{SHA}\n  - uses: ./.github/actions/local\n"
            ),
        )];
        assert!(audit_workflows(&good, &baseline, audit).is_empty());
    }

    #[test]
    fn branch_like_fails_even_in_baseline_and_baseline_must_not_rot() {
        let mut baseline = BTreeSet::new();
        baseline.insert("actions/checkout@main".to_string());
        baseline.insert("actions/checkout@v7".to_string());
        baseline.insert("actions/cache@v6".to_string());
        let files = vec![(
            "ci.yml".to_string(),
            "steps:\n  - uses: actions/checkout@main\n  - uses: actions/checkout@v7\n".to_string(),
        )];
        let audit = format!("| Ref | Resolved commit SHA | Used in |\n| `actions/checkout@v7` | `{SHA}` | ci.yml |\n");
        let violations = audit_workflows(&files, &baseline, &audit);
        // `@main` branch-like despite baseline, `@cache` stale baseline entry.
        assert_eq!(violations.len(), 2, "{violations:?}");

        // A baselined tag without an audited full SHA is a violation too.
        let bare_audit = "| `actions/checkout@v7` | `unknown` | ci.yml |";
        let files2 = vec![(
            "ci.yml".to_string(),
            "  - uses: actions/checkout@v7\n".into(),
        )];
        let mut only_v7 = BTreeSet::new();
        only_v7.insert("actions/checkout@v7".to_string());
        assert_eq!(audit_workflows(&files2, &only_v7, bare_audit).len(), 1);
        assert!(audit_workflows(&files2, &only_v7, &audit).is_empty());
    }
}
