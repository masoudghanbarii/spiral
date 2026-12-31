//! The keys of the Fleet screen and of the work items with their Inspector
//! and panes (matrix W36 to W41, W65, W101, W103, W104).

use spiral_core::app::Msg;
use spiral_core::desk as core_desk;
use spiral_gpui::shell::{Pane, ShellAction};

use super::{Context, KeyDownEvent, Screen, Shell, Window};

impl Shell {
    /// On the Fleet screen the arrows pick an agent and ⏎ opens its items.
    /// Over the work items each control has one letter, which its tooltip
    /// names. `false` leaves the key to whoever takes it next.
    pub(super) fn fleet_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let keys = &event.keystroke;
        if keys.modifiers.modified() || self.palette_open || self.overlay.is_some() {
            return false;
        }
        if self.screen == Screen::Overview {
            return self.agents_key(&keys.key, window, cx);
        }
        let item = self.desk_target();
        let diff = self.open_pane == Some(Pane::Diff);
        match keys.key.as_str() {
            "s" => self.act(ShellAction::CycleSort, window, cx),
            "t" => self.act(ShellAction::CycleStage, window, cx),
            "h" => self.act(ShellAction::ToggleArchived, window, cx),
            "f" => match self.state.desk.agent.clone() {
                Some(agent) => self.act(ShellAction::ToggleAgent(agent), window, cx),
                None => return false,
            },
            "x" if item.is_some() => self.act(ShellAction::CloseInspector, window, cx),
            "c" if item.is_some() => self.toggle_pane(Pane::Conversation, cx),
            "d" if item.is_some() => self.toggle_pane(Pane::Diff, cx),
            "o" if item.is_some() => self.open_on_github(cx),
            "a" if item.is_some() => self.toggle_archived(cx),
            "l" if diff => self.toggle_follow(cx),
            "r" if diff && self.review.failed => self.retry_review(cx),
            open @ ("right" | "left") => {
                let row = self
                    .rows
                    .iter()
                    .find(|row| Some(&row.item) == item.as_ref());
                match row {
                    Some(row) if row.expandable() && row.expanded != (open == "right") => {
                        let item = row.item.clone();
                        self.send(Msg::Desk(core_desk::DeskMsg::ToggleExpanded(item)), cx)
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
        true
    }

    fn agents_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let rows = core_desk::overview(&self.state).rows;
        let last = rows.len().checked_sub(1);
        let at = self.fleet_at.zip(last).map(|(at, last)| at.min(last));
        match key {
            "up" => self.fleet_at = last.map(|_| at.map_or(0, |at| at.saturating_sub(1))),
            "down" => self.fleet_at = last.map(|last| at.map_or(0, |at| (at + 1).min(last))),
            "enter" => match at.and_then(|at| rows.get(at)) {
                Some(row) => {
                    let name = row.agent.name.clone();
                    self.act(ShellAction::OpenAgent(name), window, cx)
                }
                None => return false,
            },
            _ => return false,
        }
        cx.notify();
        true
    }
}

#[cfg(test)]
#[path = "fleet_tests.rs"]
mod tests;
