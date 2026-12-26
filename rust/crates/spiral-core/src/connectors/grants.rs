//! Whether a step of a line may use the connectors it needs, in one project.
//! A step that may not is blocked: it waits, and says what it lacks.

use std::collections::BTreeSet;

use super::{manifest, manifests, Connections, Manifest, Reach, Use};
use crate::factory_line::{blocks, Line, Step};

/// A scope a step needs, and the connector that has it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Need {
    pub connector: &'static str,
    pub scope: String,
}

impl std::fmt::Display for Need {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let known = manifest(self.connector);
        let name = known.map_or(self.connector, |known| &known.name);
        let scope = known.and_then(|known| known.scope(&self.scope));
        let scope = scope.map_or(self.scope.as_str(), |scope| &scope.name);
        write!(f, "{name}: {scope}")
    }
}

/// Why a need is not met.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lack {
    NotConnected,
    Expired,
    /// Connected, but not for this project.
    NotHere,
    NotGranted,
    /// No connector has it.
    Unknown,
}

/// A need nobody has met, in the words a block shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    pub need: Need,
    pub lack: Lack,
}

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let known = manifest(self.need.connector);
        let name = known.map_or(self.need.connector, |known| &known.name);
        let need = &self.need;
        match self.lack {
            Lack::NotConnected => write!(f, "Connect {need}"),
            Lack::Expired => write!(f, "Reconnect {name}"),
            Lack::NotHere => write!(f, "Allow {name} in this project"),
            Lack::NotGranted => write!(f, "Grant {need}"),
            Lack::Unknown => write!(f, "No connector has the scope `{}`", need.scope),
        }
    }
}

/// The word for the code home of a step: its own, else the project's.
pub fn home<'a>(step: &'a Step, project: &'a str) -> &'a str {
    step.text("integration").unwrap_or(project)
}

/// What a step needs: its block's scopes at its code home, and those it
/// names in `secrets`. `code` is the project's code home.
pub fn needs(step: &Step, code: &str) -> Vec<Need> {
    let home = home(step, code);
    let family = |one: &Manifest| {
        let root = one.via.as_deref().unwrap_or(&one.id);
        one.code.is_some() || manifest(root).is_some_and(|root| root.code.is_some())
    };
    let at_home = |one: &Manifest| one.via.as_deref().unwrap_or(&one.id) == home;
    let mut found = BTreeSet::new();
    for one in manifests() {
        if family(one) && !at_home(one) {
            continue;
        }
        // An agent whose work goes out as a pull request does two blocks' work.
        let opens = matches!(step.text("output"), Some("draft-pr" | "docs"));
        let opens = opens.then_some("artifact.draft-pr");
        let blocks = [Some(step.block.as_str()), opens];
        let scopes = blocks
            .into_iter()
            .flatten()
            .filter_map(|id| one.needs.get(id));
        let scopes = scopes.flatten().filter(|scope| fits(step, scope));
        found.extend(scopes.map(|scope| Need {
            connector: &one.id,
            scope: scope.clone(),
        }));
    }
    for word in step.words("secrets") {
        let Some(scope) = word.strip_prefix("scope:") else {
            continue;
        };
        // One that nobody has stays in the list, so it blocks the step.
        let one = manifests().iter().find(|one| one.scope(scope).is_some());
        found.insert(Need {
            connector: one.map_or("", |one| &one.id),
            scope: scope.to_string(),
        });
    }
    found.into_iter().collect()
}

/// A block of many actions needs only its action's scope.
fn fits(step: &Step, scope: &str) -> bool {
    if step.block != "integration.code" {
        return true;
    }
    (step.text("action") == Some("comment")) != scope.ends_with("-issues")
}

/// What stands in the way of a step in `project`.
pub fn blocked(step: &Step, code: &str, project: &str, connections: &Connections) -> Vec<Blocked> {
    let needs = needs(step, code).into_iter();
    needs
        .filter_map(|need| lacking(need, project, connections))
        .collect()
}

/// What stands in the way of one need in `project`.
pub fn lacking(need: Need, project: &str, connections: &Connections) -> Option<Blocked> {
    let lack = |need: &Need| {
        if manifest(need.connector).is_none() {
            return Some(Lack::Unknown);
        }
        let Some(one) = connections.get(need.connector) else {
            return Some(Lack::NotConnected);
        };
        let here = match &one.reach {
            Reach::Shared => true,
            Reach::Projects(projects) => projects.iter().any(|other| other == project),
        };
        match () {
            _ if one.expired => Some(Lack::Expired),
            _ if !here => Some(Lack::NotHere),
            _ if !one.scopes.contains(&need.scope) => Some(Lack::NotGranted),
            _ => None,
        }
    };
    Some(Blocked {
        lack: lack(&need)?,
        need,
    })
}

/// The scopes of a trigger: only what lets Spiral learn of work.
pub fn intake(source: &str) -> Vec<Need> {
    let one = manifests()
        .iter()
        .find(|one| one.issues.as_deref() == Some(source));
    let scopes = one.into_iter().flat_map(|one| {
        let intake = one.scopes.iter().filter(|scope| scope.used == Use::Intake);
        intake.map(|scope| Need {
            connector: &one.id,
            scope: scope.id.clone(),
        })
    });
    scopes.collect()
}

/// One row of a line's credentials: a step and what it may touch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reached {
    pub step: String,
    pub title: String,
    pub needs: Vec<Need>,
    pub blocked: Vec<Blocked>,
}

/// Every step of a line that touches a connector, and with which scopes.
pub fn reach(line: &Line, code: &str, project: &str, connections: &Connections) -> Vec<Reached> {
    let steps = line.steps.iter().map(|step| Reached {
        step: step.id.clone(),
        title: blocks::block(&step.block)
            .map_or("", |block| block.title)
            .into(),
        needs: needs(step, code),
        blocked: blocked(step, code, project, connections),
    });
    steps.filter(|row| !row.needs.is_empty()).collect()
}
