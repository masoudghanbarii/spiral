//! spiral_core::skill_usage - per-skill invocation aggregates (issue #5233),
//! folded from the router's `skill_decision` spans. Pure and replayable: the
//! same spans always give the same report.
//!
//! An invocation is a run the router selected a skill for. Retries and model
//! fallbacks of one run count once. A halted selection is counted apart: the
//! agent stopped before it worked.

use crate::skills::SKILL_DECISION_KIND;
use crate::span::{ItemRef, Span};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// The newest usage records one skill lists. The counts cover all of them.
pub const MAX_RECORDS: usize = 50;

/// What narrows the report. An empty field narrows nothing.
#[derive(Debug, Clone, Default)]
pub struct SkillFilter {
    /// `owner/repo`.
    pub project: Option<String>,
    /// The part of the model before its first `/`.
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Unix seconds, included.
    pub from: Option<f64>,
    /// Unix seconds, excluded.
    pub until: Option<f64>,
}

/// One run that used a skill, with what names its origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillRecord {
    pub item: String,
    pub run: u64,
    pub ts: String,
    pub outcome: String,
    pub model: Option<String>,
    pub provider: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SkillStats {
    pub skill: String,
    /// Whether the registry still defines the skill.
    pub registered: bool,
    pub invocations: u64,
    pub halted: u64,
    pub last_used: Option<String>,
    /// Newest first.
    pub records: Vec<SkillRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SkillReport {
    /// Every registered or recorded skill, the most invoked first.
    pub skills: Vec<SkillStats>,
    /// Registered skills with no invocation under the filter.
    pub unused: Vec<String>,
    /// Runs where skills of equal priority both matched, so none was used:
    /// the sign of overlapping skills.
    pub ambiguous: u64,
}

fn text<'a>(span: &'a Span, key: &str) -> Option<&'a str> {
    span.attrs
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn matches(want: &Option<String>, have: Option<&str>) -> bool {
    want.as_deref()
        .is_none_or(|want| want.is_empty() || Some(want) == have)
}

/// The report of `traces` (each item's spans in trail order) against the
/// `registry` names.
pub fn report<'a>(
    traces: impl IntoIterator<Item = &'a [Span]>,
    registry: &[String],
    filter: &SkillFilter,
) -> SkillReport {
    // The newest decision of each (item, run, skill); the model is the
    // newest one the run's spans name.
    let mut decisions: BTreeMap<(String, u64, String), (&Span, &ItemRef)> = BTreeMap::new();
    let mut models: BTreeMap<(String, u64), &str> = BTreeMap::new();
    for span in traces.into_iter().flatten() {
        let (Some(item), Some(run)) = (span.item.as_ref(), span.run) else {
            continue;
        };
        if let Some(model) = text(span, "model") {
            models.insert((item.to_string(), run), model);
        }
        if span.kind == SKILL_DECISION_KIND {
            if let Some(skill) = text(span, "skill") {
                decisions.insert((item.to_string(), run, skill.to_string()), (span, item));
            }
        }
    }

    let mut skills: BTreeMap<String, SkillStats> = registry
        .iter()
        .map(|name| (name.clone(), SkillStats::default()))
        .collect();
    let mut ambiguous = 0;
    for ((key, run, skill), (span, item)) in decisions {
        let model = models.get(&(key.clone(), run)).copied();
        let provider = model.and_then(|model| Some(model.split_once('/')?.0));
        let project = format!("{}/{}", item.owner, item.repo);
        let at = crate::scorecard::rfc3339_utc_to_epoch(&span.ts);
        if !matches(&filter.project, Some(&project))
            || !matches(&filter.provider, provider)
            || !matches(&filter.model, model)
            || filter
                .from
                .is_some_and(|from| at.is_none_or(|at| at < from))
            || filter
                .until
                .is_some_and(|until| at.is_none_or(|at| at >= until))
        {
            continue;
        }
        let outcome = text(span, "outcome").unwrap_or_default();
        if outcome == "none" {
            ambiguous += u64::from(text(span, "reason") == Some("ambiguous"));
            continue;
        }
        let stats = skills.entry(skill).or_default();
        if outcome == "selected" {
            stats.invocations += 1;
            if stats
                .last_used
                .as_deref()
                .is_none_or(|last| last < span.ts.as_str())
            {
                stats.last_used = Some(span.ts.clone());
            }
        } else {
            stats.halted += 1;
        }
        stats.records.push(SkillRecord {
            item: key,
            run,
            ts: span.ts.clone(),
            outcome: outcome.to_string(),
            model: model.map(str::to_string),
            provider: provider.map(str::to_string),
        });
    }

    let mut report = SkillReport {
        ambiguous,
        ..SkillReport::default()
    };
    for (name, mut stats) in skills {
        stats.registered = registry.contains(&name);
        stats.records.sort_by(|left, right| right.ts.cmp(&left.ts));
        stats.records.truncate(MAX_RECORDS);
        if stats.registered && stats.invocations == 0 {
            report.unused.push(name.clone());
        }
        stats.skill = name;
        report.skills.push(stats);
    }
    report
        .skills
        .sort_by_key(|stats| std::cmp::Reverse(stats.invocations));
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::{skill_decision_span, SkillDecision};

    fn selected(name: &str) -> SkillDecision {
        SkillDecision::Selected {
            name: name.into(),
            version: 1,
            description: String::new(),
            condition: 0,
            stop_rules: Vec::new(),
        }
    }

    /// One run's trail: its decision, then a span naming the model.
    fn trail(
        item: &ItemRef,
        run: u64,
        day: u64,
        decision: &SkillDecision,
        model: &str,
    ) -> Vec<Span> {
        let ts = format!("2026-12-{day:02}T10:00:00Z");
        let first = skill_decision_span(item, run, 1, decision, &ts, "v1");
        let retry = skill_decision_span(item, run, 2, decision, &ts, "v1");
        let mut named = retry.clone();
        named.kind = "agent_exit".into();
        named.attrs.clear();
        named.attrs.insert("model".into(), model.into());
        vec![first, retry, named]
    }

    fn registry() -> Vec<String> {
        vec!["plan".into(), "review".into(), "idle".into()]
    }

    fn traces() -> Result<Vec<Span>, crate::span::SpanError> {
        let one = ItemRef::parse("o/one#1")?;
        let two = ItemRef::parse("o/two#2")?;
        let halted = SkillDecision::Halted {
            name: "review".into(),
            version: 1,
            rule: "stop".into(),
        };
        let ambiguous = SkillDecision::None {
            reason: Some("ambiguous".into()),
        };
        Ok([
            trail(&one, 1, 1, &selected("plan"), "anthropic/opus"),
            trail(&two, 2, 5, &selected("plan"), "openai/gpt"),
            trail(&one, 3, 6, &halted, "anthropic/opus"),
            trail(&one, 4, 7, &ambiguous, "anthropic/opus"),
        ]
        .concat())
    }

    #[test]
    fn counts_runs_once_and_lists_unused_skills() -> Result<(), crate::span::SpanError> {
        let spans = traces()?;
        let report = report([spans.as_slice()], &registry(), &SkillFilter::default());
        assert_eq!(report.skills.len(), 3);
        let plan = &report.skills[0];
        assert_eq!((plan.skill.as_str(), plan.invocations), ("plan", 2));
        assert_eq!(plan.last_used.as_deref(), Some("2026-12-05T10:00:00Z"));
        assert_eq!(plan.records[0].item, "o/two#2");
        assert_eq!(plan.records[0].run, 2);
        assert_eq!(plan.records[0].provider.as_deref(), Some("openai"));
        assert_eq!(report.unused, ["idle", "review"]);
        assert_eq!(report.ambiguous, 1);
        let halted = report.skills.iter().find(|s| s.skill == "review");
        assert_eq!(halted.map(|s| (s.halted, s.invocations)), Some((1, 0)));
        Ok(())
    }

    #[test]
    fn each_filter_narrows_alone_and_together() -> Result<(), crate::span::SpanError> {
        let spans = traces()?;
        let count = |filter: SkillFilter| {
            report([spans.as_slice()], &registry(), &filter)
                .skills
                .iter()
                .map(|stats| stats.invocations)
                .sum::<u64>()
        };
        let some = |text: &str| Some(text.to_string());
        let day5 = crate::scorecard::rfc3339_utc_to_epoch("2026-12-05T00:00:00Z");
        assert_eq!(
            count(SkillFilter {
                project: some("o/one"),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            count(SkillFilter {
                provider: some("openai"),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            count(SkillFilter {
                model: some("anthropic/opus"),
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            count(SkillFilter {
                from: day5,
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            count(SkillFilter {
                until: day5,
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            count(SkillFilter {
                project: some("o/two"),
                provider: some("openai"),
                from: day5,
                ..Default::default()
            }),
            1
        );
        assert_eq!(
            count(SkillFilter {
                project: some("o/one"),
                provider: some("openai"),
                ..Default::default()
            }),
            0
        );
        Ok(())
    }
}
