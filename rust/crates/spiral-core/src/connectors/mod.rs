//! spiral_core::connectors - what Spiral can connect to, and what is
//! connected (issue #3997).
//!
//!   - `catalog.txt`: every connector by name. A name alone promises nothing.
//!   - `manifests/*.toml`: the connectors that exist. A manifest names the
//!     scopes a person grants, in plain words, and the blocks it adds to the
//!     factory line: the canvas's palette, the checks and the published
//!     schema take them from here. It holds no secret and no way to one.
//!   - [`page`]: the Connectors page, as the rows it shows.
//!
//! Pure, as every module here (ADR-0001 D2): no files, no clock.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::Deserialize;

use crate::factory_line::blocks::Group as Shelf;

pub mod page;

/// What a scope lets Spiral do. Seeing a message is not touching the code:
/// the two are granted apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Use {
    /// Learn that there is work.
    Intake,
    /// Do the work.
    Work,
}

/// One permission a person grants.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    /// What `secrets: [scope:<id>]` names in the factory file.
    pub id: String,
    /// "Pull requests · write"
    pub name: String,
    /// "PR write", for a row.
    pub short: String,
    pub about: String,
    #[serde(rename = "use")]
    pub used: Use,
}

/// A connector that exists.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    /// Its name in the catalog.
    pub name: String,
    /// The word a line names it by as the home of its code.
    pub code: Option<String>,
    /// The word a line names it by as the place its issues come from.
    pub issues: Option<String>,
    pub scopes: Vec<Scope>,
    /// The blocks only this connector has.
    #[serde(default)]
    pub blocks: Vec<BlockSpec>,
}

/// A block a connector adds to the factory line. It does its work and the
/// line goes on: where a run goes is for Spiral's own blocks to say.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockSpec {
    pub id: String,
    pub title: String,
    /// The palette's word for it, where that is not the title.
    pub palette: Option<String>,
    pub about: String,
    pub group: Shelf,
    pub fields: Vec<FieldSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldSpec {
    pub name: String,
    /// The words it takes. Without them it takes any text.
    pub words: Option<Vec<String>>,
    #[serde(default)]
    pub required: bool,
}

const MANIFESTS: [&str; 9] = [
    include_str!("manifests/github.toml"),
    include_str!("manifests/github-actions.toml"),
    include_str!("manifests/github-issues.toml"),
    include_str!("manifests/gitlab.toml"),
    include_str!("manifests/gitlab-ci.toml"),
    include_str!("manifests/gitlab-issues.toml"),
    include_str!("manifests/slack.toml"),
    include_str!("manifests/jira.toml"),
    include_str!("manifests/linear.toml"),
];

/// Every connector that exists. The blocks and words keep this order.
pub fn manifests() -> &'static [Manifest] {
    // One that does not read is left out; a test reads every one.
    static ALL: LazyLock<Vec<Manifest>> = LazyLock::new(|| {
        let read = MANIFESTS
            .iter()
            .filter_map(|text| toml::from_str(text).ok());
        read.collect()
    });
    &ALL
}

pub fn manifest(id: &str) -> Option<&'static Manifest> {
    manifests().iter().find(|manifest| manifest.id == id)
}

/// One name of the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub name: &'static str,
    pub about: &'static str,
    /// Other names a search finds it by.
    pub also: &'static str,
}

impl Entry {
    pub fn manifest(&self) -> Option<&'static Manifest> {
        manifests().iter().find(|known| known.name == self.name)
    }
}

/// The catalog's names under one heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// In capitals, as the page prints it.
    pub title: &'static str,
    pub entries: Vec<Entry>,
}

/// The whole catalog, in the page's order.
pub fn catalog() -> &'static [Group] {
    static ALL: LazyLock<Vec<Group>> = LazyLock::new(|| {
        let mut groups: Vec<Group> = Vec::new();
        for line in include_str!("catalog.txt").lines() {
            if let Some(title) = line.strip_prefix('[') {
                groups.push(Group {
                    title: title.trim_end_matches(']'),
                    entries: Vec::new(),
                });
            } else if let (Some((name, rest)), Some(group)) =
                (line.split_once(" | "), groups.last_mut())
            {
                let (about, also) = rest.split_once(" | ").unwrap_or((rest, ""));
                group.entries.push(Entry { name, about, also });
            }
        }
        groups
    });
    &ALL
}

/// Who may use a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// Every project.
    Shared,
    /// These projects.
    Projects(Vec<String>),
}

/// A connector that is connected: what was granted, never the key itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    pub reach: Reach,
    /// The ids of the granted scopes.
    pub scopes: Vec<String>,
    /// The key ran out or was taken back.
    pub expired: bool,
}

/// The connections by their connector's id.
pub type Connections = BTreeMap<String, Connection>;

#[cfg(test)]
mod tests;
