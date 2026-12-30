//! The order of a project's sessions in the sidebar, once the person has
//! moved one. It is kept across a restart with the sessions.

use std::collections::BTreeMap;

use spiral_core::projects::OwnSession;

/// The moved projects' sessions, by number, in the order they stand.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabOrder(BTreeMap<String, Vec<u64>>);

impl TabOrder {
    /// The order a project's sessions were put in.
    pub fn of(&self, project: &str) -> Option<&[u64]> {
        self.0.get(project).map(Vec::as_slice)
    }

    pub fn set(&mut self, project: &str, order: Vec<u64>) {
        self.0.insert(project.to_string(), order);
    }

    /// Follow the projects whose names changed.
    pub fn rekey(&mut self, renamed: &[(String, String)]) {
        for (old, new) in renamed {
            if let Some(order) = self.0.remove(old) {
                self.0.insert(new.clone(), order);
            }
        }
    }

    /// Put the moved sessions where they were put; one not yet placed keeps
    /// its turn after them.
    pub fn apply(&self, own: &mut [OwnSession]) {
        own.sort_by_key(|session| {
            let order = self.0.get(&session.project);
            let at = order.and_then(|order| order.iter().position(|id| *id == session.id));
            at.unwrap_or(usize::MAX)
        });
    }

    /// Move `id` one place up or down among its project's sessions, as `own`
    /// lists them now. `Err` says why it stays.
    pub fn step(
        &mut self,
        own: &[OwnSession],
        project: &str,
        id: u64,
        up: bool,
    ) -> Result<(), &'static str> {
        let mut order: Vec<u64> = own
            .iter()
            .filter(|session| session.project == project)
            .map(|session| session.id)
            .collect();
        let at = order.iter().position(|one| *one == id);
        let Some(at) = at else {
            return Err("Ask the agent or run a command first.");
        };
        let to = match up {
            true => at.checked_sub(1).ok_or("It is the first already.")?,
            false if at + 1 < order.len() => at + 1,
            false => return Err("It is the last already."),
        };
        order.swap(at, to);
        self.0.insert(project.to_string(), order);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use spiral_core::projects::OwnKind;

    use super::*;

    fn session(project: &str, id: u64) -> OwnSession {
        OwnSession {
            project: project.into(),
            id,
            kind: OwnKind::Conversation,
            name: String::new(),
            busy: false,
            active: false,
        }
    }

    #[test]
    fn a_session_moves_one_place_and_stops_at_the_ends() {
        let mut order = TabOrder::default();
        let mut own = vec![session("a", 1), session("b", 2), session("a", 3)];
        let ids = |own: &[OwnSession]| -> Vec<u64> {
            let own = own.iter().filter(|one| one.project == "a");
            own.map(|one| one.id).collect()
        };
        assert!(order.step(&own, "a", 1, true).is_err());
        assert!(order.step(&own, "a", 3, false).is_err());
        assert!(order.step(&own, "a", 9, true).is_err());
        assert_eq!(order.step(&own, "a", 3, true), Ok(()));
        order.apply(&mut own);
        assert_eq!(ids(&own), [3, 1]);
        own.push(session("a", 4));
        order.apply(&mut own);
        assert_eq!(ids(&own), [3, 1, 4], "a new one stands last");
    }
}
