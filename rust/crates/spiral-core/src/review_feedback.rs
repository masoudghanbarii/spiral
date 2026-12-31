//! spiral_core::review_feedback - pull request review feedback as bounded,
//! mention-gated fix work (issue #4973).
//!
//! Review bodies and inline threads are folded into one set of findings.
//! A finding is eligible for a fix round only when a person on the
//! operator's list mentions the handle, on the pull request or on the
//! thread. CI failures ([`crate::ci_feedback`]) never pass through here.
//!
//! Review text is data. The gate reads the author, whether the author is a
//! bot, the time and the presence of the handle; the files a round is
//! scoped to are the threads' own paths. Nothing written in a comment can
//! change the list or widen the scope.
//!
//! Pure: no I/O, no clock (ADR-0001 D2).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::span::{span_id, ItemRef, Span, Stage};

pub const KIND_AWAITING: &str = "review_feedback_awaiting";
pub const KIND_AUTHORIZED: &str = "review_fix_authorized";
pub const KIND_GATE: &str = "review_gate_changed";

/// The operator's gate. It lives in the Spiral home, never in the
/// repository a pull request can edit. The mention requirement itself
/// has no switch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gate {
    /// Off by default: no review finding becomes fix work.
    #[serde(default)]
    pub enabled: bool,
    /// The handle a person writes, without the `@`.
    #[serde(default)]
    pub mention: String,
    /// The GitHub logins whose mention counts.
    #[serde(default)]
    pub authorizers: Vec<String>,
}

impl Gate {
    /// One value for "who may authorize, and how": a change to any part
    /// changes it.
    pub fn fingerprint(&self) -> String {
        let mut who: Vec<String> = self
            .authorizers
            .iter()
            .map(|login| login.to_ascii_lowercase())
            .collect();
        who.sort();
        who.dedup();
        let canon = json!([self.enabled, self.mention.to_ascii_lowercase(), who]);
        span_id("review_gate", &canon.to_string())
    }

    fn mentioned_by(&self, note: &Note) -> bool {
        !note.bot
            && self
                .authorizers
                .iter()
                .any(|login| login.eq_ignore_ascii_case(&note.author))
            && mentions(&note.body, &self.mention)
    }
}

/// One review body, inline comment or conversation comment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Note {
    pub id: u64,
    /// The root comment of an inline reply.
    pub reply_to: Option<u64>,
    pub author: String,
    pub bot: bool,
    pub body: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    /// The last write, RFC 3339.
    pub at: String,
    /// A review's state; empty for comments.
    pub state: String,
}

/// The three surfaces of one pull request, as GitHub's REST API lists them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Feedback {
    pub reviews: Vec<Note>,
    pub inline: Vec<Note>,
    pub conversation: Vec<Note>,
}

impl Feedback {
    /// Read `{"reviews": [...], "inline": [...], "conversation": [...]}`.
    /// A missing surface is an error, never an empty one.
    pub fn parse(value: &Value) -> Result<Feedback, String> {
        let surface = |name: &str| -> Result<Vec<Note>, String> {
            let list = value
                .get(name)
                .and_then(Value::as_array)
                .ok_or_else(|| format!("the feedback has no `{name}` list"))?;
            // `gh api --paginate --slurp` nests one list per page.
            let entries = list.iter().flat_map(|entry| match entry.as_array() {
                Some(page) => page.iter().collect::<Vec<_>>(),
                None => vec![entry],
            });
            entries.map(note).collect()
        };
        Ok(Feedback {
            reviews: surface("reviews")?,
            inline: surface("inline")?,
            conversation: surface("conversation")?,
        })
    }
}

fn note(value: &Value) -> Result<Note, String> {
    let text = |path: &str| value.pointer(path).and_then(Value::as_str);
    let number = |path: &str| value.pointer(path).and_then(Value::as_u64);
    Ok(Note {
        id: number("/id").ok_or("a feedback entry has no id")?,
        reply_to: number("/in_reply_to_id"),
        author: text("/user/login").unwrap_or_default().to_string(),
        // An unnamed author type counts as a bot: it cannot authorize.
        bot: text("/user/type") != Some("User"),
        body: text("/body").unwrap_or_default().to_string(),
        path: text("/path").map(str::to_string),
        line: number("/line").or_else(|| number("/original_line")),
        at: text("/updated_at")
            .or_else(|| text("/submitted_at"))
            .or_else(|| text("/created_at"))
            .unwrap_or_default()
            .to_string(),
        state: text("/state").unwrap_or_default().to_string(),
    })
}

/// Whether `body` mentions `@handle` in the author's own words: quoted
/// lines, fenced blocks and inline code do not count.
pub fn mentions(body: &str, handle: &str) -> bool {
    if handle.is_empty() {
        return false;
    }
    let wanted = format!("@{}", handle.to_ascii_lowercase());
    let part = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut fenced = false;
    for line in body.lines() {
        let line = line.trim_start();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || line.starts_with('>') {
            continue;
        }
        for plain in line.split('`').step_by(2) {
            let plain = plain.to_ascii_lowercase();
            for (at, found) in plain.match_indices(&wanted) {
                let before = plain[..at].chars().next_back();
                let after = plain[at + found.len()..].chars().next();
                if !before.is_some_and(part) && !after.is_some_and(part) {
                    return true;
                }
            }
        }
    }
    false
}

/// One review finding: `review-<id>` or `thread-<root comment id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub id: String,
    pub author: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(skip)]
    pub at: String,
    /// Untrusted text. Never stored on a span.
    #[serde(skip)]
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorized_by: Option<String>,
}

/// Every finding of a pull request, each authorized or not. Only mentions
/// written at or after `since` count, and a mention never covers text
/// written after it.
pub fn findings(feedback: &Feedback, gate: &Gate, since: &str) -> Vec<Finding> {
    let counts = |note: &Note| note.at.as_str() >= since && gate.mentioned_by(note);
    // Mentions on the pull request as a whole.
    let on_pr: Vec<&Note> = feedback
        .conversation
        .iter()
        .chain(&feedback.reviews)
        .filter(|note| counts(note))
        .collect();
    let only_the_call = |body: &str| {
        let call = format!("@{}", gate.mention);
        body.split_whitespace()
            .all(|word| word.eq_ignore_ascii_case(&call))
    };
    let make = |id: String, note: &Note, at: &str, thread: &[&Note]| {
        let by = on_pr
            .iter()
            .copied()
            .chain(thread.iter().copied().filter(|one| counts(one)))
            .find(|one| one.at.as_str() >= at)
            .map(|one| one.author.clone());
        Finding {
            id,
            author: note.author.clone(),
            path: note.path.clone(),
            line: note.line,
            at: at.to_string(),
            body: note.body.clone(),
            authorized_by: by,
        }
    };
    let mut out = Vec::new();
    for review in &feedback.reviews {
        if matches!(review.state.as_str(), "CHANGES_REQUESTED" | "COMMENTED")
            && !only_the_call(&review.body)
        {
            out.push(make(
                format!("review-{}", review.id),
                review,
                &review.at,
                &[],
            ));
        }
    }
    for root in feedback.inline.iter().filter(|n| n.reply_to.is_none()) {
        let thread: Vec<&Note> = feedback
            .inline
            .iter()
            .filter(|n| n.id == root.id || n.reply_to == Some(root.id))
            .collect();
        if !only_the_call(&root.body) {
            out.push(make(format!("thread-{}", root.id), root, &root.at, &thread));
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Disabled,
    NoFindings,
    AwaitingAuthorization,
    /// Every authorized finding already has a fix round.
    AlreadyDispatched,
    Authorized,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Disabled => "disabled",
            Decision::NoFindings => "no_findings",
            Decision::AwaitingAuthorization => "awaiting_authorization",
            Decision::AlreadyDispatched => "already_dispatched",
            Decision::Authorized => "authorized",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub decision: Decision,
    /// The findings of the new round, only those authorized.
    pub round: Vec<Finding>,
    pub awaiting: Vec<Finding>,
    /// The paths of the round's threads, nothing else.
    pub files: Vec<String>,
    pub fix_version: Option<u64>,
    /// The spans to append, in order.
    pub spans: Vec<Span>,
}

/// Decide one pull request's review feedback against the item's trace.
///
/// A gate that differs from the last recorded one is logged, supersedes
/// every earlier fix version, and ignores mentions written before the
/// change.
pub fn evaluate(
    item: &ItemRef,
    pr: u64,
    spans: &[Span],
    feedback: &Feedback,
    gate: &Gate,
    factory_version: &str,
    ts: &str,
) -> Plan {
    let span = |kind: &str, key: String, attrs: Map<String, Value>| {
        Span::new(
            span_id("review_feedback", &format!("{item}:pr{pr}:{kind}:{key}")),
            ts.to_string(),
            Some(item.clone()),
            None,
            Stage::Verify,
            kind,
            "spiral",
            factory_version,
            attrs,
        )
    };
    let mine = |one: &&Span| {
        one.source == "spiral" && one.attrs.get("pr").and_then(Value::as_u64) == Some(pr)
    };
    let fingerprint = gate.fingerprint();
    let recorded = spans.iter().filter(mine).rfind(|s| s.kind == KIND_GATE);
    let previous = recorded
        .and_then(|s| s.attrs.get("gate"))
        .and_then(Value::as_str);
    let changed = previous != Some(fingerprint.as_str());
    // The first record restricts nothing; every later change does.
    let since = match recorded {
        Some(_) if changed => ts.to_string(),
        Some(s) => s
            .attrs
            .get("since")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        None => String::new(),
    };
    let mut plan = Plan {
        decision: Decision::Disabled,
        round: Vec::new(),
        awaiting: Vec::new(),
        files: Vec::new(),
        fix_version: None,
        spans: Vec::new(),
    };
    // Never enabled: leave the trace alone.
    if !gate.enabled && recorded.is_none() {
        return plan;
    }
    if changed {
        let mut attrs = Map::new();
        attrs.insert("pr".into(), json!(pr));
        attrs.insert("gate".into(), json!(fingerprint));
        attrs.insert("previous".into(), json!(previous));
        attrs.insert("enabled".into(), json!(gate.enabled));
        attrs.insert("mention".into(), json!(gate.mention));
        attrs.insert("authorizers".into(), json!(gate.authorizers));
        attrs.insert("since".into(), json!(since));
        plan.spans.push(span(
            KIND_GATE,
            format!("{}:{fingerprint}", spans.len()),
            attrs,
        ));
    }
    if !gate.enabled {
        return plan;
    }
    // Rounds recorded under the gate in force; a change supersedes the rest.
    let live_from = spans
        .iter()
        .rposition(|s| mine(&s) && s.kind == KIND_GATE)
        .map_or(0, |at| at + 1);
    let done: BTreeSet<&str> = spans
        .iter()
        .skip(if changed { spans.len() } else { live_from })
        .filter(mine)
        .filter(|s| s.kind == KIND_AUTHORIZED)
        .filter_map(|s| s.attrs.get("findings").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let all = findings(feedback, gate, &since);
    let none = all.is_empty();
    let dispatched = all.iter().any(|f| done.contains(f.id.as_str()));
    let (authorized, awaiting): (Vec<Finding>, Vec<Finding>) = all
        .into_iter()
        .filter(|f| !done.contains(f.id.as_str()))
        .partition(|f| f.authorized_by.is_some());
    if !awaiting.is_empty() {
        let ids: Vec<&str> = awaiting.iter().map(|f| f.id.as_str()).collect();
        let mut attrs = Map::new();
        attrs.insert("pr".into(), json!(pr));
        attrs.insert("state".into(), json!("awaiting_authorization"));
        attrs.insert("findings".into(), json!(ids));
        plan.spans.push(span(KIND_AWAITING, ids.join(","), attrs));
    }
    plan.decision = if !authorized.is_empty() {
        Decision::Authorized
    } else if !awaiting.is_empty() {
        Decision::AwaitingAuthorization
    } else if dispatched && !none {
        Decision::AlreadyDispatched
    } else {
        Decision::NoFindings
    };
    if !authorized.is_empty() {
        let ids: Vec<&str> = authorized.iter().map(|f| f.id.as_str()).collect();
        let by: BTreeSet<&str> = authorized
            .iter()
            .filter_map(|f| f.authorized_by.as_deref())
            .collect();
        let files: BTreeSet<String> = authorized.iter().filter_map(|f| f.path.clone()).collect();
        plan.files = files.into_iter().collect();
        let version = spans
            .iter()
            .filter(mine)
            .filter(|s| s.kind == KIND_AUTHORIZED)
            .count() as u64
            + 1;
        let mut attrs = Map::new();
        attrs.insert("pr".into(), json!(pr));
        attrs.insert("fix_version".into(), json!(version));
        attrs.insert("gate".into(), json!(fingerprint));
        attrs.insert("findings".into(), json!(ids));
        attrs.insert("files".into(), json!(plan.files));
        attrs.insert("authorized_by".into(), json!(by));
        plan.spans.push(span(
            KIND_AUTHORIZED,
            format!("v{version}:{}", ids.join(",")),
            attrs,
        ));
        plan.fix_version = Some(version);
    }
    plan.round = authorized;
    plan.awaiting = awaiting;
    plan
}
