//! The blocks a step can be: Spiral's own, and what the connectors' manifests
//! add. One table: the palette lists it, the checks read its fields, and the
//! JSON Schema is derived from it.

use std::sync::LazyLock;

use crate::connectors::{self, BlockSpec, Manifest};
use crate::credential_scopes::is_credential_env_name;

/// Where the palette files a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    Agents,
    Integrations,
    Flow,
    Gates,
    Artifacts,
    More,
}

impl Group {
    pub const ALL: [Group; 6] = [
        Group::Agents,
        Group::Integrations,
        Group::Flow,
        Group::Gates,
        Group::Artifacts,
        Group::More,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Group::Agents => "Agents",
            Group::Integrations => "Integrations",
            Group::Flow => "Flow",
            Group::Gates => "Gates",
            Group::Artifacts => "Artifacts",
            Group::More => "More",
        }
    }
}

/// What a field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Free words.
    Text,
    /// One of these words.
    OneOf(&'static [&'static str]),
    /// A connector that can do this, by the word its manifest gives.
    From(Role),
    /// A whole number from 1 to this.
    Count(i64),
    /// `30s`, `10m`, `2h` or `1d`.
    Span,
    /// Another step's id, only named.
    Step,
    /// The step the run goes to; `done` ends the line.
    Goes,
    /// The steps the run goes to, side by side.
    AllGo,
    /// What an earlier step made: `draft-pr`.
    Made,
    /// A list of step ids and facts.
    Needs,
    /// A question about evidence: `review-draft.verdict == approved`.
    When,
    /// What a step recorded: `review-draft.verdict`.
    Recorded,
    /// `value: step` for each way out.
    Cases,
    /// `all`, `any`, or how many.
    Join,
    /// `scope:` references, never a value.
    Scopes,
    /// `rounds` with `tokens` or `minutes`.
    Limits,
}

/// What a connector may stand for in a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The home of the code.
    Code,
    /// Where issues come from.
    Issues,
}

impl Role {
    /// The words of the connectors that have this role.
    pub fn words(self) -> &'static [&'static str] {
        static CODE: LazyLock<Vec<&str>> = LazyLock::new(|| words(|one| &one.code));
        static ISSUES: LazyLock<Vec<&str>> = LazyLock::new(|| words(|one| &one.issues));
        match self {
            Role::Code => &CODE,
            Role::Issues => &ISSUES,
        }
    }
}

fn words(word: fn(&Manifest) -> &Option<String>) -> Vec<&'static str> {
    let words = connectors::manifests().iter().map(word);
    words.filter_map(Option::as_deref).collect()
}

impl Kind {
    /// The words a field takes, when it takes only some.
    pub fn words(self) -> Option<&'static [&'static str]> {
        match self {
            Kind::OneOf(words) => Some(words),
            Kind::From(role) => Some(role.words()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    pub name: &'static str,
    pub kind: Kind,
    pub required: bool,
}

const fn field(name: &'static str, kind: Kind) -> Field {
    Field {
        name,
        kind,
        required: false,
    }
}

const fn needed(name: &'static str, kind: Kind) -> Field {
    Field {
        name,
        kind,
        required: true,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block {
    pub id: &'static str,
    /// The words on the canvas.
    pub title: &'static str,
    /// The palette's words, where they are not the title.
    pub palette: Option<&'static str>,
    /// One line on what the block does.
    pub about: &'static str,
    pub group: Group,
    pub fields: &'static [Field],
    /// What later steps may name with `on`.
    pub makes: Option<&'static str>,
}

impl Block {
    /// The block's own field, or one every step has.
    pub fn field(&self, name: &str) -> Option<&'static Field> {
        self.fields
            .iter()
            .chain(COMMON)
            .find(|field| field.name == name)
    }

    /// Whether the block names its own way on, so the next step in the file
    /// does not follow it by itself.
    pub fn routes(&self) -> bool {
        self.fields
            .iter()
            .any(|field| field.required && is_route(field.kind))
    }

    /// Whether the block stands beside the line until something fails.
    pub fn stands_aside(&self) -> bool {
        self.id == "flow.error-handler"
    }
}

/// Whether a field of this kind sends the run to the steps it names.
pub fn is_route(kind: Kind) -> bool {
    matches!(kind, Kind::Goes | Kind::AllGo | Kind::Cases)
}

/// The code homes a block may work in; the same block for each.
const CODE: Kind = Kind::From(Role::Code);
const PRODUCTS: Kind = Kind::OneOf(&["draft-pr", "docs", "release-notes"]);

/// Fields every step may carry.
pub const COMMON: &[Field] = &[
    field("title", Kind::Text),
    field("note", Kind::Text),
    field("on", Kind::Made),
    field("requires", Kind::Needs),
    field("after", Kind::Step),
    field("secrets", Kind::Scopes),
    field("on-error", Kind::Goes),
    field("undo", Kind::Step),
];

const AGENT: &[Field] = &[
    field("agent", Kind::Text),
    field("instructions", Kind::Text),
    field("output", PRODUCTS),
    field("integration", CODE),
];
const REPO: &[Field] = &[field("integration", CODE)];

/// Spiral's own blocks.
const OWN: &[Block] = &[
    Block {
        id: "agent.coding",
        title: "Coding agent",
        palette: None,
        about: "Writes code, opens a draft PR",
        group: Group::Agents,
        fields: AGENT,
        makes: None,
    },
    Block {
        id: "agent.review",
        title: "Review agent",
        palette: None,
        about: "Reviews the draft",
        group: Group::Agents,
        fields: AGENT,
        makes: None,
    },
    Block {
        id: "agent.docs",
        title: "Documentation agent",
        palette: None,
        about: "Documents everything after merge",
        group: Group::Agents,
        fields: AGENT,
        makes: None,
    },
    Block {
        id: "integration.code",
        title: "GitHub / GitLab",
        palette: None,
        about: "Works with the code home",
        group: Group::Integrations,
        fields: &[
            field("integration", CODE),
            needed("action", Kind::OneOf(&["comment", "label", "close-issue"])),
            field("text", Kind::Text),
        ],
        makes: None,
    },
    Block {
        id: "flow.condition",
        title: "Condition",
        palette: Some("Condition · yes/no"),
        about: "Yes and no each go their own way",
        group: Group::Flow,
        fields: &[
            field("when", Kind::When),
            needed("yes", Kind::Goes),
            needed("no", Kind::Goes),
            field("limits", Kind::Limits),
        ],
        makes: None,
    },
    Block {
        id: "flow.switch",
        title: "Switch",
        palette: None,
        about: "One way out for each value",
        group: Group::Flow,
        fields: &[
            needed("value", Kind::Recorded),
            needed("cases", Kind::Cases),
            needed("otherwise", Kind::Goes),
            field("limits", Kind::Limits),
        ],
        makes: None,
    },
    Block {
        id: "flow.parallel",
        title: "Parallel",
        palette: None,
        about: "Runs its branches side by side",
        group: Group::Flow,
        fields: &[needed("branches", Kind::AllGo)],
        makes: None,
    },
    Block {
        id: "flow.join",
        title: "Join",
        palette: None,
        about: "Waits for the branches",
        group: Group::Flow,
        fields: &[field("wait-for", Kind::Join)],
        makes: None,
    },
    Block {
        id: "flow.loop",
        title: "Loop / retry",
        palette: None,
        about: "Goes back until it is done",
        group: Group::Flow,
        fields: &[
            needed("back-to", Kind::Goes),
            needed("until", Kind::When),
            needed("then", Kind::Goes),
            field("backoff", Kind::Span),
            field("limits", Kind::Limits),
        ],
        makes: None,
    },
    Block {
        id: "flow.wait",
        title: "Wait",
        palette: None,
        about: "Waits for a time or an event",
        group: Group::Flow,
        fields: &[
            field("for", Kind::Span),
            field("event", Kind::Text),
            field("timeout", Kind::Span),
        ],
        makes: None,
    },
    Block {
        id: "flow.approval",
        title: "Human approval",
        palette: None,
        about: "A person decides",
        group: Group::Flow,
        fields: &[
            needed("who", Kind::Text),
            field("timeout", Kind::Span),
            field("ask", Kind::Text),
        ],
        makes: None,
    },
    Block {
        id: "flow.sub-line",
        title: "Sub-line",
        palette: None,
        about: "Runs another line",
        group: Group::Flow,
        fields: &[needed("line", Kind::Text)],
        makes: None,
    },
    Block {
        id: "flow.for-each",
        title: "For each",
        palette: None,
        about: "Runs another line for each item",
        group: Group::Flow,
        fields: &[
            needed("items", Kind::Recorded),
            needed("line", Kind::Text),
            needed("at-most", Kind::Count(100)),
            field("together", Kind::Count(16)),
        ],
        makes: None,
    },
    Block {
        id: "flow.error-handler",
        title: "Error handler",
        palette: None,
        about: "Takes over when a step fails",
        group: Group::Flow,
        fields: &[needed("catches", Kind::Needs), needed("then", Kind::Goes)],
        makes: None,
    },
    Block {
        id: "gate.ci",
        title: "CI / tests",
        palette: None,
        about: "Checks are green",
        group: Group::Gates,
        fields: REPO,
        makes: Some("ci-green"),
    },
    Block {
        id: "gate.mark-ready",
        title: "Mark ready",
        palette: None,
        about: "Draft becomes ready for review",
        group: Group::Gates,
        fields: REPO,
        makes: Some("ready-pr"),
    },
    Block {
        id: "integration.merge",
        title: "Merge",
        palette: None,
        about: "CI green, then merge",
        group: Group::Gates,
        fields: REPO,
        makes: Some("merged-pr"),
    },
    Block {
        id: "artifact.draft-pr",
        title: "Draft PR",
        palette: None,
        about: "GitHub or GitLab, your choice",
        group: Group::Artifacts,
        fields: REPO,
        makes: Some("draft-pr"),
    },
    Block {
        id: "artifact.docs",
        title: "Docs",
        palette: None,
        about: "The documentation this run wrote",
        group: Group::Artifacts,
        fields: REPO,
        makes: Some("docs"),
    },
    Block {
        id: "artifact.release-notes",
        title: "Release notes",
        palette: None,
        about: "What changed, for people",
        group: Group::Artifacts,
        fields: REPO,
        makes: Some("release-notes"),
    },
    Block {
        id: "integration.release",
        title: "Release",
        palette: None,
        about: "Versioned release with notes",
        group: Group::Artifacts,
        fields: REPO,
        makes: Some("release"),
    },
];

/// Every block, by group: Spiral's own first, then the connectors'.
pub fn blocks() -> &'static [Block] {
    static ALL: LazyLock<Vec<Block>> = LazyLock::new(|| {
        let added = connectors::manifests().iter().flat_map(|one| &one.blocks);
        let added = added.filter(|spec| allowed(spec));
        let mut all: Vec<Block> = OWN.iter().copied().chain(added.map(made)).collect();
        all.sort_by_key(|block| block.group);
        all
    });
    &ALL
}

/// The fields of Spiral's own blocks that a manifest's block may have too:
/// nothing reads them but the block's own work.
const SHARED: [&str; 2] = ["action", "text"];

/// Whether a manifest may add this block: its fields hold plain words. None
/// has a name of Spiral's own, which could change where a run goes or what
/// counts as proven, and none asks for a secret.
pub(crate) fn allowed(spec: &BlockSpec) -> bool {
    let own = || OWN.iter().flat_map(|block| block.fields).chain(COMMON);
    let taken = OWN.iter().any(|block| block.id == spec.id);
    !taken
        && spec.fields.iter().all(|field| {
            let env = field.name.to_ascii_uppercase().replace('-', "_");
            let shared = SHARED.contains(&field.name.as_str());
            let known = own().any(|one| one.name == field.name);
            (shared || !known) && !is_credential_env_name(&env)
        })
}

/// A manifest's block as a row of the table. The table is made once and
/// stays, so its lists may stay too.
fn made(spec: &'static BlockSpec) -> Block {
    let fields = spec.fields.iter().map(|field| Field {
        name: &field.name,
        kind: match &field.words {
            None => Kind::Text,
            Some(words) => {
                let words: Vec<&str> = words.iter().map(String::as_str).collect();
                Kind::OneOf(words.leak())
            }
        },
        required: field.required,
    });
    Block {
        id: &spec.id,
        title: &spec.title,
        palette: spec.palette.as_deref(),
        about: &spec.about,
        group: spec.group,
        fields: fields.collect::<Vec<_>>().leak(),
        makes: None,
    }
}

pub fn block(id: &str) -> Option<&'static Block> {
    blocks().iter().find(|block| block.id == id)
}

/// What starts a run, with the fields each kind takes.
pub struct Trigger {
    pub id: &'static str,
    pub title: &'static str,
    pub fields: &'static [Field],
}

const WATCH: Field = field("every", Kind::Span);

pub const TRIGGERS: &[Trigger] = &[
    Trigger {
        id: "prompt",
        title: "Prompt",
        fields: &[],
    },
    Trigger {
        id: "issue",
        title: "Issue",
        fields: &[
            needed("source", Kind::From(Role::Issues)),
            field("label", Kind::Text),
            WATCH,
        ],
    },
    Trigger {
        id: "schedule",
        title: "Schedule",
        fields: &[needed("cron", Kind::Text)],
    },
    Trigger {
        id: "webhook",
        title: "Webhook",
        fields: &[needed("event", Kind::Text), WATCH],
    },
];

pub fn trigger(id: &str) -> Option<&'static Trigger> {
    TRIGGERS.iter().find(|trigger| trigger.id == id)
}

/// What Spiral itself can prove, so a step may require it and a line may
/// call itself done by it.
pub const FACTS: &[&str] = &[
    "ci-green",
    "tests-green",
    "changes-requested",
    "review-approved",
    "docs-updated",
    "release-published",
    "slack-notified",
];
