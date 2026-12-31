//! Tiered cross-run memory (issue #5220): a small card per work item derived
//! from its spans, a human-written canon that is only appended to, and one
//! subject search over both under a token budget.
//!
//! A card is agent-derived text and says so. Only canon is a decision.
//! Pure: no I/O, no clock.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::redact::redact;
use crate::span::{ItemRef, Span};

/// The most lines each of a card's lists holds (the newest).
pub const CARD_LINES: usize = 6;
/// The most characters of one card line.
pub const LINE_CHARS: usize = 160;
/// The search budget when a caller names none, and the most one may name.
pub const DEFAULT_BUDGET: usize = 2_000;
pub const MAX_BUDGET: usize = 8_000;

/// One line of a card and the span that justifies it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CardLine {
    pub text: String,
    pub span: String,
}

/// The fixed-size card of one work item. Regenerated from spans, never
/// edited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Card {
    pub item: String,
    /// The newest run's finish status.
    pub outcome: Option<CardLine>,
    pub decisions: Vec<CardLine>,
    pub constraints: Vec<CardLine>,
    /// The newest span's timestamp, the search's tiebreaker.
    pub updated: String,
    /// The hash of everything above.
    pub hash: String,
}

fn line(span: &Span, text: &str) -> CardLine {
    let text: String = redact(text.trim()).chars().take(LINE_CHARS).collect();
    CardLine {
        text,
        span: span.id.clone(),
    }
}

fn attr<'a>(span: &'a Span, key: &str) -> Option<&'a str> {
    span.attrs
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn newest(mut lines: Vec<CardLine>) -> Vec<CardLine> {
    let extra = lines.len().saturating_sub(CARD_LINES);
    lines.drain(..extra);
    lines
}

/// The card of `item`, `None` when its spans say nothing to remember. The
/// same spans in any order give the same card.
#[must_use]
pub fn card(item: &ItemRef, spans: &[Span]) -> Option<Card> {
    let mut ordered: Vec<&Span> = spans.iter().collect();
    ordered.sort_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.id.cmp(&b.id)));
    let mut outcome = None;
    let mut decisions = Vec::new();
    let mut constraints = Vec::new();
    for span in &ordered {
        match span.kind.as_str() {
            "run_finished" => {
                outcome = attr(span, "status").map(|status| line(span, status));
            }
            "checkpoint" => {
                if let Some(question) = attr(span, "question") {
                    decisions.push(line(span, &format!("asked: {question}")));
                }
            }
            "verdict" => {
                if let Some(verdict) = attr(span, "verdict") {
                    decisions.push(line(span, &format!("verifier: {verdict}")));
                }
            }
            "parked" => {
                if let Some(reason) = attr(span, "reason") {
                    constraints.push(line(span, &format!("parked: {reason}")));
                }
            }
            "permission_denied" => {
                if let Some(capability) = attr(span, "capability") {
                    constraints.push(line(span, &format!("not permitted: {capability}")));
                }
            }
            crate::verify::FROZEN_CRITERIA_KIND => {
                // A later list replaces the earlier one.
                constraints.retain(|c: &CardLine| !c.text.starts_with("criterion: "));
                for criterion in span
                    .attrs
                    .get("criteria")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    constraints.push(line(span, &format!("criterion: {criterion}")));
                }
            }
            _ => {}
        }
    }
    if outcome.is_none() && decisions.is_empty() && constraints.is_empty() {
        return None;
    }
    let mut card = Card {
        item: item.to_string(),
        outcome,
        decisions: newest(decisions),
        constraints: newest(constraints),
        updated: ordered.last().map(|s| s.ts.clone()).unwrap_or_default(),
        hash: String::new(),
    };
    let body = serde_json::to_vec(&card).unwrap_or_default();
    card.hash = Sha256::digest(body)
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some(card)
}

/// One human-approved statement. Superseding appends a new entry, the old
/// one stays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanonEntry {
    pub id: u64,
    pub subject: String,
    pub statement: String,
    pub author: String,
    pub ts: String,
    pub supersedes: Option<u64>,
}

/// The entry that would come next, or why it cannot.
pub fn canon_entry(
    log: &[CanonEntry],
    subject: &str,
    statement: &str,
    author: &str,
    ts: &str,
    supersedes: Option<u64>,
) -> Result<CanonEntry, String> {
    for (name, value) in [
        ("subject", subject),
        ("statement", statement),
        ("author", author),
    ] {
        if value.trim().is_empty() {
            return Err(format!("canon: {name} is empty"));
        }
    }
    if let Some(old) = supersedes {
        if !log.iter().any(|entry| entry.id == old) {
            return Err(format!("canon: there is no entry {old}"));
        }
        if let Some(newer) = log.iter().find(|entry| entry.supersedes == Some(old)) {
            return Err(format!(
                "canon: entry {old} is already superseded by {}",
                newer.id
            ));
        }
    }
    Ok(CanonEntry {
        id: log.iter().map(|entry| entry.id).max().unwrap_or(0) + 1,
        subject: subject.trim().to_string(),
        statement: statement.trim().to_string(),
        author: author.trim().to_string(),
        ts: ts.to_string(),
        supersedes,
    })
}

/// The statements in force.
#[must_use]
pub fn current(log: &[CanonEntry]) -> Vec<&CanonEntry> {
    let superseded: BTreeSet<u64> = log.iter().filter_map(|entry| entry.supersedes).collect();
    log.iter()
        .filter(|entry| !superseded.contains(&entry.id))
        .collect()
}

/// The statements `entry` replaced, newest first.
#[must_use]
pub fn history<'a>(log: &'a [CanonEntry], entry: &CanonEntry) -> Vec<&'a CanonEntry> {
    let mut out = Vec::new();
    let mut next = entry.supersedes;
    while let Some(id) = next {
        let Some(old) = log.iter().find(|e| e.id == id) else {
            break;
        };
        // A hand-edited file could loop.
        next = old.supersedes.filter(|older| *older < old.id);
        out.push(old);
    }
    out
}

/// One search hit.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "tier", rename_all = "snake_case")]
pub enum Hit<'a> {
    Canon {
        entry: &'a CanonEntry,
        history: Vec<&'a CanonEntry>,
    },
    /// Agent-derived: never a decision a person made.
    Derived { card: &'a Card },
}

/// The answer to one search.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Results<'a> {
    pub hits: Vec<Hit<'a>>,
    pub budget: usize,
    /// Whether the budget left matches out.
    pub truncated: bool,
    pub dropped: usize,
    pub dropped_tokens: usize,
}

/// The estimate the budget counts: four bytes a token.
fn tokens(hit: &Hit<'_>) -> usize {
    serde_json::to_string(hit).map_or(0, |text| text.len().div_ceil(4))
}

/// How many of the query's words the text holds.
fn score(words: &[String], text: &str) -> usize {
    let text = text.to_lowercase();
    words.iter().filter(|word| text.contains(*word)).count()
}

/// Search by subject. Canon comes before derived cards, more matched words
/// before fewer, and only then newer before older. Hits are whole: one that
/// does not fit is counted as dropped, not cut.
#[must_use]
pub fn search<'a>(
    log: &'a [CanonEntry],
    cards: &'a [Card],
    query: &str,
    budget: usize,
) -> Results<'a> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut ranked: Vec<(bool, usize, &str, Hit<'a>)> = Vec::new();
    for entry in current(log) {
        let text = format!("{} {}", entry.subject, entry.statement);
        let found = score(&words, &text);
        if found > 0 {
            let history = history(log, entry);
            ranked.push((true, found, &entry.ts, Hit::Canon { entry, history }));
        }
    }
    for card in cards {
        let mut text = card.item.clone();
        for line in card.decisions.iter().chain(&card.constraints) {
            text.push(' ');
            text.push_str(&line.text);
        }
        let found = score(&words, &text);
        if found > 0 {
            ranked.push((false, found, &card.updated, Hit::Derived { card }));
        }
    }
    ranked.sort_by(|a, b| (b.0, b.1, b.2).cmp(&(a.0, a.1, a.2)));
    let mut results = Results {
        hits: Vec::new(),
        budget,
        truncated: false,
        dropped: 0,
        dropped_tokens: 0,
    };
    let mut spent = 0;
    for (_, _, _, hit) in ranked {
        let cost = tokens(&hit);
        if spent + cost > budget {
            results.truncated = true;
            results.dropped += 1;
            results.dropped_tokens += cost;
        } else {
            spent += cost;
            results.hits.push(hit);
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::Stage;

    fn item() -> ItemRef {
        ItemRef {
            owner: "octo".into(),
            repo: "spiral".into(),
            issue: 7,
        }
    }

    fn span(id: &str, ts: &str, kind: &str, key: &str, value: Value) -> Span {
        Span::new(
            id.into(),
            ts.into(),
            Some(item()),
            Some(1),
            Stage::Build,
            kind,
            "spiral",
            "f",
            [(key.to_string(), value)].into_iter().collect(),
        )
    }

    fn log() -> Vec<CanonEntry> {
        let mut log = Vec::new();
        for (statement, supersedes) in [("use sqlite", None), ("use jsonl", Some(1))] {
            if let Ok(entry) = canon_entry(&log, "trace store", statement, "a", "t", supersedes) {
                log.push(entry);
            }
        }
        log
    }

    #[test]
    fn the_same_spans_give_the_same_card() {
        let mut spans = vec![
            span("a", "1", "run_finished", "status", "failed".into()),
            span("b", "2", "parked", "reason", "retries".into()),
        ];
        let first = card(&item(), &spans);
        spans.reverse();
        assert_eq!(card(&item(), &spans), first);
        assert!(first.is_some_and(|c| c.hash.len() == 16));
    }

    #[test]
    fn a_card_is_capped() {
        let spans: Vec<Span> = (0..20)
            .map(|n| {
                let reason = "x".repeat(900);
                span(&format!("s{n:02}"), "1", "parked", "reason", reason.into())
            })
            .collect();
        let card = card(&item(), &spans);
        assert!(card.is_some_and(|c| c.constraints.len() == CARD_LINES
            && c.constraints.iter().all(|l| l.text.len() == LINE_CHARS)));
    }

    #[test]
    fn superseding_keeps_the_old_statement() {
        let log = log();
        let current = current(&log);
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].statement, "use jsonl");
        assert_eq!(history(&log, current[0])[0].statement, "use sqlite");
        assert!(canon_entry(&log, "s", "again", "a", "t", Some(1)).is_err());
    }

    #[test]
    fn agent_text_is_never_canon_and_the_match_beats_the_newer_card() {
        let spans = [span("a", "9999", "parked", "reason", "trace store".into())];
        let cards: Vec<Card> = card(&item(), &spans).into_iter().collect();
        let log = log();
        let found = search(&log, &cards, "trace store", DEFAULT_BUDGET);
        assert!(matches!(found.hits[0], Hit::Canon { .. }));
        assert!(matches!(found.hits[1], Hit::Derived { .. }));
        assert!(search(&[], &cards, "jsonl", DEFAULT_BUDGET).hits.is_empty());
    }

    #[test]
    fn a_small_budget_says_what_it_dropped() {
        let log = log();
        let found = search(&log, &[], "trace", 1);
        assert!(found.hits.is_empty() && found.truncated);
        assert_eq!(found.dropped, 1);
        assert!(found.dropped_tokens > 1);
    }
}
