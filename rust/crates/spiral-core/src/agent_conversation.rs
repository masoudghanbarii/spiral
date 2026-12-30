//! One conversation with the Spiral Agent, as the New agent conversation
//! screen shows it: what was asked, what the agent did and said, and
//! whether a reply is on its way.
//!
//! Pure: the shell starts the agent and hands its output lines back.

use serde::{Deserialize, Serialize};

use crate::agent_words::Words;
use crate::capabilities::EffortLevel;
use crate::harness::Program;
use crate::run_log::{self, Card, RunLog, Tone};

const UNREAD: &str = "It has not read what was said above.";

/// A conversation. One reply at a time; the agent's own session carries the
/// words from one prompt to the next.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentConversation {
    log: RunLog,
    title: Option<String>,
    session: Option<String>,
    /// When the reply under way was asked for, in unix seconds.
    since: Option<u64>,
    /// Counts the prompts, so a stopped reply's late words are told apart.
    turn: u64,
    failed: bool,
    /// The agent the person chose, by its name in the roster; `None` is the
    /// Spiral Agent.
    agent: Option<(String, Program)>,
    /// The talk has said that the agent does not know what stands above.
    told: bool,
    /// Made again from the agent when a saved talk is read.
    #[serde(skip, default = "opencode_words")]
    words: Words,
    /// How hard the agent is asked to think; `None` leaves it its own.
    effort: Option<EffortLevel>,
}

fn opencode_words() -> Words {
    Words::of(Program::OpenCode)
}

/// What the shell must start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub turn: u64,
    pub prompt: String,
    /// The agent session to go on with; `None` starts one.
    pub session: Option<String>,
    pub effort: Option<EffortLevel>,
}

impl Default for AgentConversation {
    fn default() -> Self {
        Self {
            log: RunLog::whole_replies(),
            title: None,
            session: None,
            since: None,
            turn: 0,
            failed: false,
            agent: None,
            told: false,
            words: Words::of(Program::OpenCode),
            effort: None,
        }
    }
}

impl AgentConversation {
    /// Make a conversation read from disk ready to go on. A reply that was
    /// on its way ended with the app, and the talk says so.
    pub fn restored(&mut self) {
        self.words = Words::of(self.program());
        if self.since.take().is_some() {
            self.log.push_note(
                "stopped",
                "Spiral closed while this reply was on its way. Send again to go on.",
            );
        }
    }

    /// Ask something. `fresh` starts a new conversation with it. `None`
    /// while a reply is on its way, or when there is nothing to ask.
    pub fn ask(&mut self, prompt: &str, fresh: bool, now: u64) -> Option<Ask> {
        let prompt = prompt.trim();
        if self.replying() || prompt.is_empty() {
            return None;
        }
        if fresh {
            self.clear();
        }
        self.turn += 1;
        self.since = Some(now);
        self.failed = false;
        let program = self.program();
        self.words = Words::of(program);
        // One of the person's own has no session to go on with.
        let told = std::mem::take(&mut self.told);
        if program == Program::Custom && !self.is_empty() && !told {
            self.log.push_note("a new start", UNREAD);
        }
        self.title
            .get_or_insert_with(|| prompt.lines().next().unwrap_or("").to_string());
        self.log.push_asked(prompt);
        Some(Ask {
            turn: self.turn,
            prompt: prompt.to_string(),
            session: self.session.clone(),
            effort: self.effort,
        })
    }

    /// Another conversation, with the same agent asked the same way.
    pub fn another(&self) -> Self {
        Self {
            agent: self.agent.clone(),
            effort: self.effort,
            ..Self::default()
        }
    }

    /// Leave the conversation for an empty one. `false` while a reply is on
    /// its way: it would go on unseen.
    pub fn clear(&mut self) -> bool {
        if self.replying() {
            return false;
        }
        *self = Self {
            turn: self.turn,
            agent: self.agent.take(),
            effort: self.effort,
            ..Self::default()
        };
        true
    }

    /// Go on with another agent. `false` while a reply is on its way. The new
    /// one starts a session of its own, and the talk says so.
    pub fn choose(&mut self, agent: Option<(String, Program)>) -> bool {
        if self.replying() {
            return false;
        }
        if agent != self.agent {
            self.agent = agent;
            // The new one may not have the level.
            let efforts = self.program().efforts();
            self.effort = self.effort.filter(|level| efforts.contains(level));
            if self.session.take().is_some() || !self.is_empty() {
                let name = self.agent().unwrap_or("Spiral Agent").to_string();
                self.log.push_note(&format!("now with {name}"), UNREAD);
                self.told = true;
            }
        }
        true
    }

    /// The agent after the chosen one; after the last comes the Spiral Agent
    /// again.
    pub fn next(&self, all: &[(String, Program)]) -> Option<(String, Program)> {
        let Some(now) = self.agent() else {
            return all.first().cloned();
        };
        let at = all.iter().position(|(name, _)| name == now)?;
        all.get(at + 1).cloned()
    }

    /// The program that answers: the Spiral Agent is OpenCode.
    pub fn program(&self) -> Program {
        self.agent.as_ref().map_or(Program::OpenCode, |one| one.1)
    }

    /// The thinking level asked for.
    pub fn effort(&self) -> Option<EffortLevel> {
        self.effort
    }

    /// Ask for one step more or less thought. The agent's own level counts
    /// as the middle: up from it is high, down is low. `false` when the
    /// agent has no levels.
    pub fn step_effort(&mut self, up: bool) -> bool {
        let levels = self.program().efforts();
        let Some(last) = levels.len().checked_sub(1) else {
            return false;
        };
        let next = match self
            .effort
            .and_then(|now| levels.iter().position(|one| *one == now))
        {
            Some(at) if up => levels.get((at + 1).min(last)),
            Some(at) => levels.get(at.saturating_sub(1)),
            None => {
                let start = if up {
                    EffortLevel::High
                } else {
                    EffortLevel::Low
                };
                levels.iter().find(|one| **one == start)
            }
        };
        self.effort = next.copied();
        true
    }

    /// The chosen agent's name; `None` is the Spiral Agent.
    pub fn agent(&self) -> Option<&str> {
        self.agent.as_ref().map(|one| one.0.as_str())
    }

    /// Whether the reply asked for in `turn` is still wanted.
    pub fn waits_for(&self, turn: u64) -> bool {
        self.replying() && self.turn == turn
    }

    /// Take the agent's output in.
    pub fn hear(&mut self, turn: u64, lines: &[String]) {
        if turn != self.turn || !self.replying() {
            return;
        }
        let lines: Vec<String> = lines.iter().flat_map(|one| self.words.hear(one)).collect();
        self.take(&lines);
    }

    fn take(&mut self, lines: &[String]) {
        for line in lines {
            let mut no_level = false;
            if let Some(event) = run_log::event(line) {
                if let Some(session) = event.get("sessionID").and_then(|id| id.as_str()) {
                    self.session = Some(session.to_string());
                }
                self.failed |= event.get("type").and_then(|kind| kind.as_str()) == Some("error");
                // OpenCode, asked for a level the model does not have.
                no_level = event
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(|message| message.as_str())
                    .is_some_and(|message| message.starts_with("Variant unavailable"));
            }
            self.log.push(line);
            // Else every later prompt would be refused the same way.
            if no_level && self.effort.take().is_some() {
                self.log.push_note(
                    "thinking level cleared",
                    "The model has no such level. Send your prompt again.",
                );
            }
        }
    }

    /// The reply ended: well, or for the reason given.
    pub fn end(&mut self, turn: u64, result: Result<(), String>) {
        if turn != self.turn || !self.replying() {
            return;
        }
        let left = self.words.end();
        self.take(&left);
        self.since = None;
        match result {
            // The agent has already said what went wrong.
            Err(_) if self.failed => {}
            Err(reason) => self.log.push_error(&reason),
            Ok(()) => {}
        }
    }

    /// The reply was stopped. What it said so far stays.
    pub fn stop(&mut self) {
        if self.since.take().is_some() {
            self.log
                .push_note("stopped", "What the agent already changed stays changed.");
        }
    }

    pub fn replying(&self) -> bool {
        self.since.is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.title.is_none()
    }

    /// The first prompt's first line.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Give the conversation another title. An empty one, and a
    /// conversation with nothing in it, keep what they have.
    pub fn rename(&mut self, name: &str) {
        let name = name.trim();
        if !name.is_empty() && self.title.is_some() {
            self.title = Some(name.to_string());
        }
    }

    /// Cards that already left at the front of a long conversation.
    pub fn dropped(&self) -> u64 {
        self.log.dropped
    }

    /// The conversation as cards. While a reply is on its way, the last one
    /// says for how long.
    pub fn cards(&self, now: u64) -> Vec<Card> {
        let mut cards = run_log::cards(&self.log, None);
        if let Some(since) = self.since {
            cards.push(Card {
                title: "agent".into(),
                meta: format!("working · {}", run_log::ago(now.saturating_sub(since))),
                tone: Tone::Live,
                lines: Vec::new(),
                markdown: false,
            });
        }
        cards
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn said(text: &str) -> String {
        format!(r#"{{"type":"text","sessionID":"ses_1","part":{{"type":"text","text":"{text}"}}}}"#)
    }

    fn titles(talk: &AgentConversation) -> Vec<String> {
        talk.cards(0).into_iter().map(|card| card.title).collect()
    }

    #[test]
    fn a_level_the_model_lacks_is_dropped_and_said() {
        let mut talk = AgentConversation::default();
        talk.step_effort(true);
        let turn = talk.ask("hi", false, 1).map_or(0, |ask| ask.turn);
        let refused = r#"{"type":"error","sessionID":"ses_1","error":{"type":"provider.no-route","message":"Variant unavailable for a/b: high"}}"#;
        talk.hear(turn, &[format!("{refused}\n")]);
        talk.end(turn, Ok(()));
        assert_eq!(talk.effort(), None);
        assert!(titles(&talk)
            .iter()
            .any(|title| title == "thinking level cleared"));
    }

    #[test]
    fn the_thinking_level_steps_and_stays_within_the_agents_own() {
        let mut talk = AgentConversation::default();
        assert_eq!(talk.effort(), None);
        assert!(talk.step_effort(false));
        assert_eq!(talk.effort(), Some(EffortLevel::Low));
        // OpenCode's floor is low: it refuses levels the model lacks.
        talk.step_effort(false);
        assert_eq!(talk.effort(), Some(EffortLevel::Low));
        talk.choose(Some(("codex".into(), Program::Codex)));
        talk.step_effort(false);
        assert_eq!(talk.effort(), Some(EffortLevel::Minimal));
        let asked = talk.ask("hi", false, 1).and_then(|ask| ask.effort);
        assert_eq!(asked, Some(EffortLevel::Minimal));
        talk.stop();
        assert!(talk.clear());
        assert_eq!(talk.effort(), Some(EffortLevel::Minimal));
        // Claude has no minimal level.
        talk.choose(Some(("claude".into(), Program::Claude)));
        assert_eq!(talk.effort(), None);
        talk.step_effort(true);
        talk.step_effort(true);
        assert_eq!(talk.effort(), Some(EffortLevel::High));
        talk.choose(Some(("mine".into(), Program::Custom)));
        assert!(!talk.step_effort(true));
        assert_eq!(talk.effort(), None);
    }

    #[test]
    fn a_follow_up_goes_on_with_the_agents_session() {
        let mut talk = AgentConversation::default();
        let first = talk.ask(" why?\nmore ", false, 10);
        assert_eq!(first.map(|ask| (ask.turn, ask.session)), Some((1, None)));
        assert_eq!(talk.title(), Some("why?"));
        assert_eq!(
            talk.cards(22).last().map(|c| c.meta.as_str()),
            Some("working · 12s")
        );
        assert_eq!(talk.ask("again", false, 11), None, "one reply at a time");
        assert!(!talk.clear());
        talk.hear(1, &[said("because")]);
        talk.end(1, Ok(()));
        assert_eq!(titles(&talk), ["you", "agent"]);
        let next = talk.ask("and?", false, 20);
        assert_eq!(next.and_then(|ask| ask.session).as_deref(), Some("ses_1"));
        talk.end(2, Ok(()));
        let fresh = talk.ask("new", true, 30);
        assert_eq!(fresh.map(|ask| (ask.turn, ask.session)), Some((3, None)));
        assert_eq!(talk.title(), Some("new"));
        assert_eq!(titles(&talk), ["you", "agent"]);
    }

    #[test]
    fn a_stopped_replys_late_words_are_left_out() {
        let mut talk = AgentConversation::default();
        talk.ask("one", false, 0);
        talk.stop();
        talk.hear(1, &[said("late")]);
        talk.end(1, Err("killed".into()));
        assert_eq!(titles(&talk), ["you", "stopped"]);
        talk.ask("two", false, 0);
        talk.hear(1, &[said("later")]);
        talk.end(1, Ok(()));
        assert!(talk.replying(), "the second reply is still on its way");
    }

    #[test]
    fn a_failure_is_said_once() {
        let mut talk = AgentConversation::default();
        talk.ask("one", false, 0);
        let event = r#"{"type":"error","error":{"type":"x","message":"Model unavailable"}}"#;
        talk.hear(1, &[event.to_string()]);
        talk.end(1, Err("exit 1".into()));
        assert_eq!(titles(&talk), ["you", "error"]);
        let shown = talk.cards(0).pop().map(|card| card.lines);
        assert_eq!(
            shown,
            Some(vec![(Tone::Plain, "Model unavailable".to_string())])
        );
        talk.ask("two", false, 0);
        talk.end(2, Err("could not start".into()));
        assert_eq!(titles(&talk), ["you", "error", "you", "error"]);
    }

    #[test]
    fn any_agent_talks_in_the_same_cards() {
        let mut talk = AgentConversation::default();
        let claude = Some(("claude".to_string(), Program::Claude));
        assert!(talk.choose(claude.clone()));
        assert!(talk.cards(0).is_empty(), "an empty talk says nothing of it");
        talk.ask("one", false, 0);
        assert!(!talk.choose(None), "not while it replies");
        let lines = [
            r#"{"type":"system","subtype":"init","session_id":"c1"}"#,
            r#"{"type":"assistant","session_id":"c1","message":{"content":[{"type":"text","text":"Looking"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls"}}]}}"#,
            r#"{"type":"user","session_id":"c1","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"a.txt"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Looking","session_id":"c1"}"#,
        ];
        talk.hear(1, &lines.map(String::from));
        talk.end(1, Ok(()));
        assert_eq!(titles(&talk), ["you", "agent", "ls"]);
        let next = talk.ask("two", false, 0).and_then(|ask| ask.session);
        assert_eq!(next.as_deref(), Some("c1"));
        talk.end(2, Ok(()));

        assert!(talk.choose(Some(("codex".into(), Program::Codex))));
        let next = talk.ask("three", false, 0).and_then(|ask| ask.session);
        assert_eq!(next, None, "another agent has another session");
        let lines = [
            r#"{"type":"thread.started","thread_id":"x1"}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","command":"false","aggregated_output":"","exit_code":1,"status":"failed"}}"#,
            r#"{"type":"turn.failed","error":{"message":"No quota"}}"#,
        ];
        talk.hear(3, &lines.map(String::from));
        talk.end(3, Err("exit 1".into()));
        let shown = titles(&talk);
        assert_eq!(shown[4..], ["now with codex", "you", "false", "error"]);

        assert!(talk.choose(Some(("mine".into(), Program::Custom))) && talk.clear());
        assert_eq!(talk.agent(), Some("mine"), "a new talk keeps the choice");
        talk.ask("four", false, 0);
        talk.hear(4, &["a".to_string(), "b".to_string()]);
        talk.end(4, Ok(()));
        let last = talk.cards(0).pop().map(|card| card.lines.len());
        assert_eq!((titles(&talk).len(), last), (2, Some(2)), "one answer");
        talk.ask("five", false, 0);
        assert_eq!(titles(&talk)[2..], ["a new start", "you", "agent"]);
        let all = [("codex", Program::Codex), ("mine", Program::Custom)];
        let all = all.map(|(name, program)| (name.to_string(), program));
        assert_eq!(
            talk.next(&all),
            None,
            "the Spiral Agent comes after the last"
        );
        assert_eq!(talk.next(&[]), None);
        assert_eq!(
            AgentConversation::default().next(&all),
            Some(all[0].clone())
        );
    }

    #[test]
    fn a_long_reply_is_kept_whole() {
        let mut talk = AgentConversation::default();
        talk.ask("one", false, 0);
        let text = format!("{}\\n{}", "word ".repeat(200), "line\\n".repeat(90));
        talk.hear(1, &[said(&text)]);
        talk.end(1, Ok(()));
        let lines = talk
            .cards(0)
            .pop()
            .map(|card| card.lines)
            .unwrap_or_default();
        assert_eq!(lines.len(), 91);
        assert_eq!(lines[0].1.len(), 1000);
    }
}
