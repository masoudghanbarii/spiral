//! The Connectors page: which rows stand under which heading.

use std::collections::BTreeMap;

use super::{catalog, manifests, Connections, Entry, Group, Reach};

/// Which rows a person asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Connected,
    /// A key ran out.
    Attention,
}

/// How far a group is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    /// Its heading, with a few of its names.
    Closed,
    /// Its first rows.
    First,
    Open,
}

/// The groups a person opened or closed, by their heading.
pub type Folds = BTreeMap<&'static str, Fold>;

/// How many rows stand for a group, and how it is when the page opens.
/// Without rows the last group is told by the kinds it holds.
fn first(title: &str) -> (usize, Fold) {
    match title {
        "TICKETING & ISSUES" => (4, Fold::First),
        "SOURCE CONTROL" => (3, Fold::First),
        "CHAT & NOTIFICATIONS" => (2, Fold::First),
        "CI/CD" | "DOCS & KNOWLEDGE" => (3, Fold::Closed),
        _ => (4, Fold::Closed),
    }
}

const MORE: &str = "MORE GROUPS";
const MORE_NAMES: &str = "Secrets · Observability · Data · MCP · Generic";

/// What a row offers at its right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// In the catalog, and not made yet.
    Planned,
    Connect,
    Connected,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub entry: Entry,
    pub state: State,
    /// "Shared · repos read · PR write"
    pub scope: String,
}

/// A heading and what stands under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub title: &'static str,
    /// How many connectors it holds; of those the search leaves, while one
    /// is on.
    pub count: usize,
    pub fold: Fold,
    pub rows: Vec<Row>,
    /// "15 more in group", or a closed group's first names.
    pub hint: String,
}

fn row(entry: &Entry, connections: &Connections) -> Row {
    let Some(manifest) = entry.manifest() else {
        return Row {
            entry: *entry,
            state: State::Planned,
            scope: String::new(),
        };
    };
    let Some(connection) = connections.get(&manifest.id) else {
        return Row {
            entry: *entry,
            state: State::Connect,
            scope: "Shared or project".into(),
        };
    };
    let mut words = vec![match &connection.reach {
        Reach::Shared => "Shared".to_string(),
        Reach::Projects(projects) if projects.len() > 1 => format!("{} projects", projects.len()),
        Reach::Projects(_) => "Project".to_string(),
    }];
    if connection.expired {
        words.push("token expired".into());
    } else {
        let granted = manifest.scopes.iter();
        let granted = granted.filter(|scope| connection.scopes.contains(&scope.id));
        words.extend(granted.map(|scope| scope.short.clone()));
    }
    Row {
        entry: *entry,
        state: match connection.expired {
            true => State::Expired,
            false => State::Connected,
        },
        scope: words.join(" · "),
    }
}

/// How a group stands while nothing is searched.
pub fn fold_of(title: &'static str, folds: &Folds) -> Fold {
    folds.get(title).copied().unwrap_or(first(title).1)
}

/// The page's groups. A search or a filter opens each group on what it
/// leaves of it, and leaves out a group it empties.
pub fn sections(
    connections: &Connections,
    filter: Filter,
    query: &str,
    folds: &Folds,
) -> Vec<Section> {
    let query = query.trim().to_lowercase();
    let found = |title: &str, row: &Row| {
        let wanted = match filter {
            Filter::All => true,
            Filter::Connected => row.state == State::Connected,
            Filter::Attention => row.state == State::Expired,
        };
        let text = |text: &str| text.to_lowercase().contains(&query);
        let entry = row.entry;
        let named = [title, entry.name, entry.about, entry.also];
        wanted && named.into_iter().any(text)
    };
    let searching = filter != Filter::All || !query.is_empty();
    let section = |group: &Group| {
        let rows = group.entries.iter().map(|entry| row(entry, connections));
        let mut rows: Vec<Row> = rows.filter(|row| found(group.title, row)).collect();
        let count = rows.len();
        if count == 0 {
            return None;
        }
        let shown = first(group.title).0.min(count);
        let fold = match searching {
            true => Fold::Open,
            false => fold_of(group.title, folds),
        };
        let hint = match fold {
            Fold::Open => String::new(),
            Fold::First if shown == count => String::new(),
            Fold::First => format!("{} more in group", count - shown),
            Fold::Closed if group.title == MORE => MORE_NAMES.into(),
            Fold::Closed => {
                let names = rows.iter().take(shown).map(|row| match row.state {
                    State::Connected => format!("{} ✓", row.entry.name),
                    _ => row.entry.name.to_string(),
                });
                names.collect::<Vec<_>>().join(" · ")
            }
        };
        rows.truncate(match fold {
            Fold::Open => count,
            Fold::First => shown,
            Fold::Closed => 0,
        });
        Some(Section {
            title: group.title,
            count,
            fold,
            rows,
            hint,
        })
    };
    catalog().iter().filter_map(section).collect()
}

/// How many names the catalog holds, and how many of them can be connected.
pub fn counts() -> (usize, usize) {
    let all = catalog().iter().map(|group| group.entries.len()).sum();
    (all, manifests().len())
}

/// How many connections work, and how many need a person.
pub fn standing(connections: &Connections) -> (usize, usize) {
    let expired = connections.values().filter(|one| one.expired).count();
    (connections.len() - expired, expired)
}
