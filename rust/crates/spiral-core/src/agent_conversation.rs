//! One conversation with the Spiral Agent, as the New agent conversation
//! screen shows it: what was asked, what the agent did and said, and
//! whether a reply is on its way.
//!
//! Pure: the shell starts the agent and hands its output lines back.

use crate::run_log::{self, Card, RunLog, Tone};

/// A conversation. One reply at a time; the agent's own session carries the
/// words from one prompt to the next.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentConversation {
    log: RunLog,
    title: Option<String>,
    session: Option<String>,
    /// When the reply under way was asked for, in unix seconds.
    since: Option<u64>,
    /// Counts the prompts, so a stopped reply's late words are told apart.
    turn: u64,
    failed: bool,
}

/// What the shell must start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub turn: u64,
    pub prompt: String,
    /// The agent session to go on with; `None` starts one.
    pub session: Option<String>,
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
        }
    }
}

impl AgentConversation {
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
        self.title
            .get_or_insert_with(|| prompt.lines().next().unwrap_or("").to_string());
        self.log.push_asked(prompt);
        Some(Ask {
            turn: self.turn,
            prompt: prompt.to_string(),
            session: self.session.clone(),
        })
    }

    /// Leave the conversation for an empty one. `false` while a reply is on
    /// its way: it would go on unseen.
    pub fn clear(&mut self) -> bool {
        if self.replying() {
            return false;
        }
        *self = Self {
            turn: self.turn,
            ..Self::default()
        };
        true
    }

    /// Take the agent's output in.
    pub fn hear(&mut self, turn: u64, lines: &[String]) {
        if turn != self.turn || !self.replying() {
            return;
        }
        for line in lines {
            if let Some(event) = run_log::event(line) {
                if let Some(session) = event.get("sessionID").and_then(|id| id.as_str()) {
                    self.session = Some(session.to_string());
                }
                self.failed |= event.get("type").and_then(|kind| kind.as_str()) == Some("error");
            }
            self.log.push(line);
        }
    }

    /// The reply ended: well, or for the reason given.
    pub fn end(&mut self, turn: u64, result: Result<(), String>) {
        if turn != self.turn || !self.replying() {
            return;
        }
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
