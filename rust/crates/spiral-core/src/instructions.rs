//! The shared instruction layer (issue #5239): versioned sections the
//! factory declares in `[instructions]`, composed whole into every builder
//! prompt. Absent is nothing composed and nothing enforced.

use serde::{Deserialize, Serialize};

/// The most the composed block may hold when the table names no budget.
const DEFAULT_BUDGET_CHARS: usize = 4_000;
/// No budget may take more of the prompt than this.
const MAX_BUDGET_CHARS: usize = 20_000;
/// The browser rule's identifier and version, as the stamp names it.
const BROWSER_RULE: (&str, &str) = ("browser-mock-keychain", "1");
const BROWSER_RULE_BODY: &str = "When you launch a headless Chrome or Chromium with HOME set to a \
temporary directory, pass --use-mock-keychain, so the host raises no credential dialog. A launch \
with your own profile does not need it.";
const HEADING: &str = "## Shared operating instructions";

/// One section of guidance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Section {
    pub id: String,
    pub version: String,
    pub body: String,
}

/// The `[instructions]` table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instructions {
    /// The most characters the composed block may hold. Over it the
    /// definition is refused: nothing is ever trimmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_chars: Option<usize>,
    /// Refuse a headless browser under a temporary HOME that lacks
    /// `--use-mock-keychain`, and say so in the prompt.
    #[serde(default)]
    pub temp_home_browser_mock_keychain: bool,
    /// The sections, composed in this order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub section: Vec<Section>,
}

impl Instructions {
    pub fn is_absent(&self) -> bool {
        *self == Instructions::default()
    }

    /// The sections composed, the policy last, where it is always read.
    fn parts(&self) -> impl Iterator<Item = (&str, &str, &str)> {
        let policy = self.temp_home_browser_mock_keychain.then_some((
            BROWSER_RULE.0,
            BROWSER_RULE.1,
            BROWSER_RULE_BODY,
        ));
        let sections = self
            .section
            .iter()
            .map(|one| (one.id.as_str(), one.version.as_str(), one.body.trim()));
        sections.chain(policy)
    }

    /// The block a prompt carries, `None` when nothing is declared.
    pub fn block(&self) -> Option<String> {
        let mut out = String::from(HEADING);
        for (id, version, body) in self.parts() {
            out.push_str(&format!("\n\n### {id} (version {version})\n\n{body}"));
        }
        (out.len() > HEADING.len()).then_some(out)
    }

    /// What a run's span records: `id@version`, comma-separated.
    pub fn stamp(&self) -> Option<String> {
        let parts: Vec<String> = self
            .parts()
            .map(|(id, version, _)| format!("{id}@{version}"))
            .collect();
        (!parts.is_empty()).then(|| parts.join(","))
    }

    /// Why the table cannot be used.
    pub fn problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut seen = vec![BROWSER_RULE.0];
        for one in &self.section {
            if one.id.trim().is_empty()
                || one.version.trim().is_empty()
                || one.body.trim().is_empty()
            {
                problems.push(format!(
                    "factory.toml: [[instructions.section]] `{}` needs an id, a version and a body",
                    one.id
                ));
            }
            if seen.contains(&one.id.as_str()) {
                problems.push(format!(
                    "factory.toml: [[instructions.section]] id `{}` is taken",
                    one.id
                ));
            }
            seen.push(&one.id);
        }
        let budget = self.budget_chars.unwrap_or(DEFAULT_BUDGET_CHARS);
        if budget > MAX_BUDGET_CHARS {
            problems.push(format!(
                "factory.toml: [instructions] budget_chars is {budget}, at most {MAX_BUDGET_CHARS}"
            ));
        }
        let used = self.block().map_or(0, |block| block.chars().count());
        if used > budget {
            problems.push(format!(
                "factory.toml: [instructions] compose to {used} characters, over the budget of \
                 {budget}: shorten a section or raise budget_chars"
            ));
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Result<Instructions, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    #[test]
    fn nothing_declared_composes_nothing() {
        let none = Instructions::default();
        assert_eq!((none.block(), none.stamp()), (None, None));
        assert!(none.problems().is_empty());
    }

    #[test]
    fn sections_keep_their_order_and_the_policy_is_last() -> Result<(), String> {
        let set = parsed(
            "temp_home_browser_mock_keychain = true\n\
             [[section]]\nid = \"one\"\nversion = \"3\"\nbody = \"first\"\n",
        )?;
        assert_eq!(
            set.stamp().as_deref(),
            Some("one@3,browser-mock-keychain@1")
        );
        let block = set.block().ok_or("no block")?;
        assert!(block.find("first") < block.find("--use-mock-keychain"));
        assert!(block.ends_with("does not need it."));
        Ok(())
    }

    #[test]
    fn over_budget_and_repeated_ids_are_refused() -> Result<(), String> {
        let set = parsed(
            "budget_chars = 20\n\
             [[section]]\nid = \"a\"\nversion = \"1\"\nbody = \"a long enough body\"\n\
             [[section]]\nid = \"a\"\nversion = \"1\"\nbody = \"again\"\n",
        )?;
        let problems = set.problems().join("\n");
        assert!(problems.contains("id `a` is taken"), "{problems}");
        assert!(problems.contains("over the budget of 20"), "{problems}");
        assert!(set.block().is_some_and(|block| block.contains("again")));
        Ok(())
    }
}
