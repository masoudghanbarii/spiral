//! spiral_core::connectors - what Spiral can connect to, and what is
//! connected (issue #3997).
//!
//!   - `catalog.txt`: every connector by name. A name alone promises nothing.
//!   - `manifests/*.toml`: the connectors that exist. A manifest names the
//!     scopes a person grants, in plain words, and the blocks it adds to the
//!     factory line: the canvas's palette, the checks and the published
//!     schema take them from here. It holds no secret and no way to one.
//!   - [`grants`]: whether a step may use a connector, and what it lacks.
//!   - [`sheet`]: what the Connect sheet says at each step.
//!   - [`page`]: the Connectors page, as the rows it shows.
//!
//! Pure, as every module here (ADR-0001 D2): no files, no clock.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use crate::factory_line::blocks::Group as Shelf;

pub mod grants;
pub mod page;
pub mod sheet;

/// The catalog's entry of this name.
pub fn entry(name: &str) -> Option<&'static Entry> {
    let entries = catalog().iter().flat_map(|group| &group.entries);
    entries.into_iter().find(|entry| entry.name == name)
}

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
    /// The service's own words for it, asked for at sign-in.
    #[serde(default)]
    pub asks: Vec<String>,
}

/// How a browser signs a person in to a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Flow {
    /// The person types a short code on the service's page.
    Device,
    /// The browser comes back to this machine.
    Pkce,
    /// Only with a key the person made.
    None,
    /// Something on this computer: the person allows it, and no key exists.
    Local,
}

/// How a key is shown to the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Header {
    #[default]
    Bearer,
    /// With the account's name.
    Basic,
    /// The bare key, when a person made it.
    Plain,
    /// The key stays here and signs what goes out.
    Signed,
}

/// How to reach a service and prove who asks. Addresses, never a key.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    pub flow: Flow,
    /// The service's own host, where a company may run its own. Empty when
    /// every company has one.
    pub host: Option<String>,
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub token: String,
    /// Where in the answer the key stands.
    #[serde(default)]
    pub within: String,
    /// The name of the scopes' field.
    pub scopes: Option<String>,
    #[serde(default)]
    pub api: String,
    /// What to ask to see whether a key works. Empty where nobody knows what
    /// an address answers.
    #[serde(default)]
    pub check: String,
    /// The check's words, for a service that takes questions.
    pub query: Option<String>,
    /// Where in the check's answer the account's name stands.
    #[serde(default)]
    pub account: String,
    /// Where a person makes a key.
    #[serde(default)]
    pub page: String,
    #[serde(default)]
    pub header: Header,
}

impl Auth {
    /// An address of the service, at the host a connection names.
    pub fn at(&self, address: &str, host: Option<&str>) -> String {
        let host = host.or(self.host.as_deref()).unwrap_or("");
        address.replace("{host}", host)
    }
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
    /// The connector whose sign-in this one uses.
    pub via: Option<String>,
    pub scopes: Vec<Scope>,
    pub auth: Option<Auth>,
    /// The scopes each block needs here.
    #[serde(default)]
    pub needs: BTreeMap<String, Vec<String>>,
    /// The blocks only this connector has.
    #[serde(default)]
    pub blocks: Vec<BlockSpec>,
}

impl Manifest {
    pub fn auth(&self) -> Option<&Auth> {
        let via = || manifest(self.via.as_deref()?)?.auth.as_ref();
        self.auth.as_ref().or_else(via)
    }

    pub fn scope(&self, id: &str) -> Option<&Scope> {
        self.scopes.iter().find(|scope| scope.id == id)
    }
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

const MANIFESTS: [&str; 17] = [
    include_str!("manifests/github.toml"),
    include_str!("manifests/github-actions.toml"),
    include_str!("manifests/github-issues.toml"),
    include_str!("manifests/gitlab.toml"),
    include_str!("manifests/gitlab-ci.toml"),
    include_str!("manifests/gitlab-issues.toml"),
    include_str!("manifests/slack.toml"),
    include_str!("manifests/jira.toml"),
    include_str!("manifests/linear.toml"),
    include_str!("manifests/shell.toml"),
    include_str!("manifests/local-tests.toml"),
    include_str!("manifests/docker.toml"),
    include_str!("manifests/folders.toml"),
    include_str!("manifests/local-git.toml"),
    include_str!("manifests/mcp.toml"),
    include_str!("manifests/rest.toml"),
    include_str!("manifests/webhook-out.toml"),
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
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reach {
    /// Every project.
    #[default]
    Shared,
    /// These projects.
    Projects(Vec<String>),
}

/// A connector that is connected: what was granted, never the key itself.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Connection {
    pub reach: Reach,
    /// The ids of the granted scopes.
    pub scopes: Vec<String>,
    /// The key ran out or was taken back.
    pub expired: bool,
    /// Who is signed in there.
    pub account: String,
    /// A host of the company's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// A person made the key, not the sign-in.
    pub by_hand: bool,
    /// When the key ends, in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<u64>,
    /// When it last worked.
    pub checked: u64,
}

/// The connections by their connector's id.
pub type Connections = BTreeMap<String, Connection>;

#[cfg(test)]
mod tests;
