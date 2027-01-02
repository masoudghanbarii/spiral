//! When a line starts by itself (issue #3998): the times of a schedule, how
//! often a service is asked, and which of its issues start a run. Pure: the
//! moment and the answers come in from outside.

use serde_json::Value;

use super::check::span_seconds;
use super::Line;
use crate::automation_yaml::Yaml;
use crate::credential_session::format_rfc3339_utc_secs;

/// How often a service is asked when the file does not say.
const EVERY: u64 = 60;
/// How seldom, once nothing has changed for a while.
const QUIET: u64 = 300;
/// How seldom while a service refuses.
const REFUSED: u64 = 3600;
/// How seldom where a webhook tells first. The look is there for what the
/// webhook missed.
const RECONCILE: u64 = 600;

/// A trigger that works without a person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    /// `source` is the word for the place the issues come from.
    Issue {
        source: String,
        label: Option<String>,
        every: Option<u64>,
    },
    Schedule {
        cron: String,
    },
    Webhook {
        event: String,
    },
}

impl Trigger {
    /// The line's triggers but for the prompt, which a person gives.
    pub fn all(line: &Line) -> Vec<Trigger> {
        let all = line.triggers().into_iter();
        all.filter_map(|one| {
            let text = |key: &str| one.get(key).and_then(Yaml::as_str).map(str::to_string);
            Some(match one.get("type").and_then(Yaml::as_str)? {
                "issue" => Trigger::Issue {
                    source: text("source")?,
                    label: text("label"),
                    every: text("every").as_deref().and_then(span_seconds),
                },
                "schedule" => Trigger::Schedule {
                    cron: text("cron")?,
                },
                "webhook" => Trigger::Webhook {
                    event: text("event")?,
                },
                _ => return None,
            })
        })
        .collect()
    }

    /// The same for the same trigger, also after the file changed elsewhere.
    pub fn key(&self) -> String {
        match self {
            Trigger::Issue { source, label, .. } => {
                format!("issue {source} {}", label.as_deref().unwrap_or(""))
                    .trim_end()
                    .to_string()
            }
            Trigger::Schedule { cron } => format!("schedule {cron}"),
            Trigger::Webhook { event } => format!("webhook {event}"),
        }
    }
}

/// How long until the next look. It grows while nothing changes, and faster
/// while the service refuses.
pub fn pace(before: u64, every: Option<u64>, hooked: bool, look: Look) -> u64 {
    let first = match (every, hooked) {
        (Some(every), _) => every.max(10),
        (None, true) => RECONCILE,
        (None, false) => EVERY,
    };
    match look {
        Look::Changed => first,
        Look::Same => (before.max(first) * 3 / 2).clamp(first, QUIET.max(first)),
        Look::Refused => (before.max(first) * 2).min(REFUSED),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Changed,
    Same,
    Refused,
}

/// The five fields of a schedule, each as the set of its numbers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minute: u64,
    hour: u64,
    day: u64,
    month: u64,
    week: u64,
    /// Both the day and the weekday are given, so either will do.
    either: bool,
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

impl Cron {
    pub fn parse(text: &str) -> Result<Cron, String> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [minute, hour, day, month, week] = fields.as_slice() else {
            return Err("A `cron` has five fields: minute, hour, day, month, weekday.".into());
        };
        let mut days = set("weekday", week, 0, 7, &DAYS)?;
        // Sunday is 0 and 7.
        days |= days >> 7 & 1;
        let cron = Cron {
            minute: set("minute", minute, 0, 59, &[])?,
            hour: set("hour", hour, 0, 23, &[])?,
            day: set("day", day, 1, 31, &[])?,
            month: set("month", month, 1, 12, &MONTHS)?,
            week: days,
            either: !day.starts_with('*') && !week.starts_with('*'),
        };
        // The 30th of February.
        let longest = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let mut months = longest.iter().zip(1..);
        let comes = months.any(|(days, month)| {
            has(cron.month, month) && (1..=*days).any(|day| has(cron.day, day))
        });
        match comes || cron.either {
            true => Ok(cron),
            false => Err(format!("`{text}` never comes.")),
        }
    }

    /// It comes every hour, so it goes by the time that passes: an hour that
    /// the clock shows twice is two hours.
    pub fn hourly(&self) -> bool {
        self.hour == (1 << 24) - 1
    }

    /// Whether the minute of `local` is one of its times. `local` is in
    /// seconds, moved by the zone's offset.
    pub fn hits(&self, local: u64) -> bool {
        let text = format_rfc3339_utc_secs(local);
        let number = |from: usize, to: usize| {
            text.get(from..to)
                .and_then(|part| part.parse().ok())
                .unwrap_or(99)
        };
        let day = has(self.day, number(8, 10));
        // The first day of 1970 was a Thursday.
        let week = has(self.week, (local / 86_400 + 4) % 7);
        has(self.minute, number(14, 16))
            && has(self.hour, number(11, 13))
            && has(self.month, number(5, 7))
            && if self.either {
                day || week
            } else {
                day && week
            }
    }

    /// The newest of its times after `from` and up to `to`, at most a day
    /// back: one that a sleeping computer missed is made up for, once.
    pub fn last(&self, from: u64, to: u64) -> Option<u64> {
        let first = from.max(to.saturating_sub(86_400)) / 60;
        let mut minutes = (first + 1..=to / 60).rev();
        minutes
            .find(|minute| self.hits(minute * 60))
            .map(|minute| minute * 60)
    }
}

/// The words for a schedule that comes evenly all day, every day: `Every 15
/// minutes`. `None` for any other, which is then shown as written (#5033).
pub fn cron_label(text: &str) -> Option<String> {
    let cron = Cron::parse(text).ok()?;
    if !text.split_whitespace().skip(1).all(|field| field == "*") {
        return None;
    }
    let minutes: Vec<u64> = (0..60).filter(|&minute| has(cron.minute, minute)).collect();
    let first = *minutes.first()?;
    // The gap over the hour's end counts too: `*/7` is not every 7 minutes.
    let step = minutes.get(1).map_or(60, |second| second - first);
    let after = minutes.iter().skip(1).copied().chain([first + 60]);
    if !minutes
        .iter()
        .zip(after)
        .all(|(at, next)| next - at == step)
    {
        return None;
    }
    Some(match (step, first) {
        (1, _) => "Every minute".into(),
        (60, 0) => "Every hour".into(),
        (60, _) => format!("Every hour at :{first:02}"),
        _ => format!("Every {step} minutes"),
    })
}

fn has(set: u64, number: u64) -> bool {
    number < 64 && set >> number & 1 == 1
}

fn set(name: &str, text: &str, least: u64, most: u64, names: &[&str]) -> Result<u64, String> {
    let wrong = || format!("`{text}` is no {name} of a `cron`.");
    let number = |word: &str| -> Option<u64> {
        let lower = word.to_ascii_lowercase();
        let named = names.iter().position(|name| *name == lower);
        let number = match named {
            // Months count from 1.
            Some(at) => at as u64 + least,
            None => word.parse().ok()?,
        };
        (least..=most).contains(&number).then_some(number)
    };
    let mut out = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<u64>().ok().filter(|step| *step > 0)),
            None => (part, Some(1)),
        };
        let step = step.ok_or_else(wrong)?;
        let ends = match range.split_once('-') {
            _ if range == "*" => Some((least, most)),
            Some((from, to)) => number(from).zip(number(to)),
            // `5/10` goes on to the end.
            None if part.contains('/') => number(range).map(|from| (from, most)),
            None => number(range).map(|one| (one, one)),
        };
        let (from, to) = ends.filter(|(from, to)| from <= to).ok_or_else(wrong)?;
        let mut at = from;
        while at <= to {
            out |= 1 << at;
            at = at.saturating_add(step);
        }
    }
    Ok(out)
}

/// An issue that may start a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// Its name in a run: `o/r#12`, `jira:KEY-1`, `linear:ENG-1`.
    pub item: String,
    pub prompt: String,
    /// Someone of the project wrote it, or put the label on it.
    pub trusted: bool,
}

/// Why this trigger cannot be watched as it is written.
pub fn unfit(source: &str, label: Option<&str>) -> Option<String> {
    let bare = label.is_none_or(|label| label.trim().is_empty());
    (bare && source != "github").then(|| {
        format!("Add a `label` to the {source} trigger, so only the issues you mark start a run.")
    })
}

/// The issues in a service's answer, newest first, and where its next page
/// starts. `labeled` says the answer holds only issues with the label, which
/// only people of the project can give.
pub fn issues(
    source: &str,
    repo: &str,
    labeled: bool,
    answer: &Value,
) -> (Vec<Issue>, Option<String>) {
    let text = |one: &Value| one.as_str().unwrap_or("").trim().to_string();
    let list = |all: &Value| all.as_array().cloned().unwrap_or_default();
    let issue = |item: String, title: String, body: String, trusted: bool| Issue {
        item,
        prompt: format!("{title}\n\n{body}").trim().to_string(),
        trusted,
    };
    match source {
        "github" => {
            let all = list(answer).into_iter();
            // GitHub counts pull requests as issues.
            let all = all.filter(|one| one["pull_request"].is_null());
            let all = all.map(|one| {
                let of = one["author_association"].as_str().unwrap_or("");
                let inside = ["OWNER", "MEMBER", "COLLABORATOR"].contains(&of);
                let item = format!("{repo}#{}", one["number"]);
                issue(
                    item,
                    text(&one["title"]),
                    text(&one["body"]),
                    labeled || inside,
                )
            });
            (all.collect(), None)
        }
        "gitlab" => {
            let all = list(answer).into_iter().map(|one| {
                let item = format!("{repo}#{}", one["iid"]);
                issue(
                    item,
                    text(&one["title"]),
                    text(&one["description"]),
                    labeled,
                )
            });
            (all.collect(), None)
        }
        "jira" => {
            let all = list(&answer["issues"]).into_iter().map(|one| {
                let mut body = String::new();
                words(&one["fields"]["description"], &mut body);
                let title = text(&one["fields"]["summary"]);
                issue(format!("jira:{}", text(&one["key"])), title, body, labeled)
            });
            (
                all.collect(),
                answer["nextPageToken"].as_str().map(str::to_string),
            )
        }
        _ => {
            let found = &answer["data"]["issues"];
            let all = list(&found["nodes"]).into_iter().map(|one| {
                let item = format!("linear:{}", text(&one["identifier"]));
                issue(
                    item,
                    text(&one["title"]),
                    text(&one["description"]),
                    labeled,
                )
            });
            let page = &found["pageInfo"];
            let more = page["hasNextPage"].as_bool() == Some(true);
            let next = page["endCursor"].as_str().filter(|_| more);
            (all.collect(), next.map(str::to_string))
        }
    }
}

/// The words of a Jira document.
fn words(node: &Value, out: &mut String) {
    if let Some(text) = node.as_str().or(node["text"].as_str()) {
        out.push_str(text);
    }
    for child in node["content"].as_array().into_iter().flatten() {
        words(child, out);
    }
    let kind = node["type"].as_str().unwrap_or("");
    if ["paragraph", "heading", "codeBlock", "hardBreak"].contains(&kind) {
        out.push('\n');
    }
}

/// Events of a code home that only people of the project can cause, as GitHub
/// and GitLab name them.
const MEMBERS: [&str; 13] = [
    "push",
    "create",
    "delete",
    "release",
    "deployment",
    "deployment_status",
    "milestone",
    "ping",
    "Push Hook",
    "Tag Push Hook",
    "Release Hook",
    "Deployment Hook",
    "Milestone Hook",
];

/// Events that any passer-by can cause, with words of their own.
const ANYONE: [&str; 22] = [
    "issues",
    "issue_comment",
    "pull_request",
    "pull_request_target",
    "pull_request_review",
    "pull_request_review_comment",
    "pull_request_review_thread",
    "commit_comment",
    "discussion",
    "discussion_comment",
    "fork",
    "star",
    "watch",
    "check_run",
    "check_suite",
    "workflow_run",
    "workflow_job",
    "Issue Hook",
    "Note Hook",
    "Merge Request Hook",
    "Pipeline Hook",
    "Job Hook",
];

/// Why a webhook trigger, or a step that waits, may not name this event.
pub fn open_to_anyone(event: &str) -> Option<String> {
    ANYONE.contains(&event).then(|| {
        format!(
            "Anyone can cause the event `{event}`, and only people of the project start work \
             or let it go on. \
             For issues use a trigger of `type: issue`: it looks at who wrote them."
        )
    })
}

/// Whether an event that a code home sent may start a run, or end a wait.
pub fn by_members(event: &str) -> bool {
    MEMBERS.contains(&event)
}

/// The prompt of a run that a webhook starts: the message's own `prompt`,
/// else all of it.
pub fn told(event: &str, body: &str) -> String {
    let own: Option<Value> = serde_json::from_str(body).ok();
    let own = own.as_ref().and_then(|body| body["prompt"].as_str());
    match own.filter(|prompt| !prompt.trim().is_empty()) {
        Some(prompt) => prompt.to_string(),
        None => {
            let shown: String = body.chars().take(20_000).collect();
            format!("The event `{event}` came with this message:\n{shown}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credential_session::parse_rfc3339_utc_secs;
    use serde_json::json;

    fn at(text: &str) -> u64 {
        parse_rfc3339_utc_secs(&format!("{text}:00Z")).unwrap_or(0)
    }

    #[test]
    fn a_schedule_comes_at_its_times() -> Result<(), String> {
        for (cron, yes, no) in [
            ("0 9 * * 1-5", "2026-12-25T09:00", "2026-12-26T09:00"),
            ("*/15 * * * *", "2026-12-26T10:45", "2026-12-26T10:46"),
            ("0 0 1 jan *", "2027-01-01T00:00", "2026-12-01T00:00"),
            ("5/20 * * * *", "2026-12-26T10:25", "2026-12-26T10:20"),
            ("0 0 * * 7", "2026-12-27T00:00", "2026-12-28T00:00"),
            ("0 0 13 * fri", "2026-12-25T00:00", "2026-12-26T00:00"),
        ] {
            let cron = Cron::parse(cron)?;
            assert!(cron.hits(at(yes)) && !cron.hits(at(no)), "{cron:?}");
        }
        for wrong in [
            "",
            "* * * *",
            "60 * * * *",
            "5-1 * * * *",
            "*/0 * * * *",
            "0 0 30 2 *",
            "x * * * *",
        ] {
            assert!(Cron::parse(wrong).is_err(), "{wrong}");
        }
        Ok(())
    }

    #[test]
    fn only_an_even_schedule_has_words() {
        for (cron, words) in [
            ("* * * * *", "Every minute"),
            ("*/15 * * * *", "Every 15 minutes"),
            ("5/20 * * * *", "Every 20 minutes"),
            ("35,5,35 * * * *", "Every 30 minutes"),
            ("0 * * * *", "Every hour"),
            ("30 * * * *", "Every hour at :30"),
        ] {
            assert_eq!(cron_label(cron).as_deref(), Some(words), "{cron}");
        }
        for cron in [
            "*/7 * * * *",
            "*/45 * * * *",
            // Even in the list, uneven over the hour's end.
            "0,10,20 * * * *",
            "*/15 9-17 * * *",
            "*/15 * 1 * *",
            "*/15 * * jan *",
            "0 9 * * 1-5",
            "nonsense",
        ] {
            assert_eq!(cron_label(cron), None, "{cron}");
        }
    }

    #[test]
    fn a_missed_time_is_made_up_for_once() -> Result<(), String> {
        let nine = Cron::parse("0 9 * * *")?;
        let (before, after) = (at("2026-12-26T08:59"), at("2026-12-26T11:30"));
        assert_eq!(nine.last(before, after), Some(at("2026-12-26T09:00")));
        assert_eq!(nine.last(at("2026-12-26T09:00"), after), None);
        assert_eq!(
            nine.last(at("2026-12-01T08:00"), after),
            Some(at("2026-12-26T09:00"))
        );
        assert_eq!(nine.last(after, before), None);
        Ok(())
    }

    #[test]
    fn looks_grow_rare_while_nothing_changes() {
        let mut wait = pace(0, None, false, Look::Changed);
        assert_eq!(wait, 60);
        for _ in 0..10 {
            wait = pace(wait, None, false, Look::Same);
        }
        assert_eq!(wait, 300);
        assert_eq!(pace(wait, None, false, Look::Refused), 600);
        assert_eq!(pace(3000, None, false, Look::Refused), 3600);
        assert_eq!(pace(wait, None, true, Look::Changed), 600);
        assert_eq!(pace(0, Some(1), false, Look::Changed), 10);
        assert_eq!(pace(900, Some(900), false, Look::Same), 900);
    }

    #[test]
    fn only_people_of_the_project_start_work() {
        let answer = json!([
            { "number": 1, "title": "a", "body": "b", "author_association": "NONE" },
            { "number": 2, "title": "c", "body": null, "author_association": "MEMBER" },
            { "number": 3, "title": "pr", "pull_request": {} },
        ]);
        let (all, _) = issues("github", "o/r", false, &answer);
        let seen: Vec<(&str, &str, bool)> = all
            .iter()
            .map(|one| (one.item.as_str(), one.prompt.as_str(), one.trusted))
            .collect();
        assert_eq!(seen, [("o/r#1", "a\n\nb", false), ("o/r#2", "c", true)]);
        assert!(issues("github", "o/r", true, &answer)
            .0
            .iter()
            .all(|one| one.trusted));
        assert!(unfit("jira", None).is_some() && unfit("github", None).is_none());

        let jira = json!({ "nextPageToken": "n", "issues": [{ "key": "A-1", "fields": {
            "summary": "s", "description": { "type": "doc", "content": [
                { "type": "paragraph", "content": [{ "type": "text", "text": "one" }] },
                { "type": "paragraph", "content": [{ "type": "text", "text": "two" }] } ] } } }] });
        let (all, next) = issues("jira", "", true, &jira);
        assert_eq!(
            (all[0].item.as_str(), all[0].prompt.as_str()),
            ("jira:A-1", "s\n\none\ntwo")
        );
        assert_eq!(next.as_deref(), Some("n"));
    }

    #[test]
    fn a_message_may_bring_its_own_prompt() {
        assert_eq!(told("x", "{\"prompt\":\"do it\"}"), "do it");
        assert!(told("x", "hello").ends_with("hello"));
    }
}
