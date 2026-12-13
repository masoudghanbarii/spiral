//! spiral_core::provenance — task-to-run provenance (issue #113).
//!
//! The daemon can create new work items while a run is in flight — a
//! builder agent opening a follow-up issue, a verification step spawning
//! a sub-task. Every such task carries, from its very first span, the
//! creating run's identity: the run's id and the automation that executed
//! it. The stamp answers "which run produced this task?" durably — it is
//! written at task-creation time, before any other processing of the new
//! task, and it survives the creating run's record later vanishing (a
//! cancelled run, a purged ledger, a record the fold long folded past),
//! because it lives on the task's own spans.
//!
//! Two fields, following the span schema's optional-field convention set
//! by issue #106: a span — and a work item's folded view — with no
//! provenance serialises exactly as it did before. Unset keys are
//! omitted entirely, so pre-#113 lines round-trip byte-identical and a
//! reader of the old shape never sees them.
//!
//! Self-identification is the marker (the anti-loop convention the gates
//! already read, snapshot §5): texts the automation writes carry it, so
//! an issue body carrying it is an issue the automation wrote. Without
//! the marker there is no stamp — a task's provenance is never invented
//! from correlation alone, and a task the owner filed by hand carries no
//! link however many runs happen around it.
//!
//! Pure: takes data and returns data — no I/O, no clock (ADR-0001 D2).

use crate::intake::WebhookEvent;
use crate::span::Span;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The task-to-run provenance of one work item (issue #113), as the
/// spans carry it and the folded view answers it. The two fields are
/// independent (issue #106's convention): a partially stamped history
/// carries the fields it has and invents none of the rest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunProvenance {
    /// The run that created the work item — the id the queue assigned
    /// that run, the in-flight run whose work produced it. `None` when
    /// no run did.
    pub created_by_run: Option<u64>,
    /// The automation that executed the creating run: the rotation
    /// member the run was pinned to (issue #107), or, on an unpinned
    /// run, the name the automation's own marker carries.
    pub created_by_automation: Option<String>,
}

impl RunProvenance {
    /// Write the provenance onto a span: the two optional fields of the
    /// span schema (issue #113). Unset parts leave the span's fields
    /// untouched, so a stamp never erases what a record carried.
    pub fn apply_to(&self, span: &mut Span) {
        if let Some(run) = self.created_by_run {
            span.created_by_run = Some(run);
        }
        if let Some(automation) = &self.created_by_automation {
            span.created_by_automation = Some(automation.clone());
        }
    }

    /// True when the provenance carries nothing at all.
    pub fn is_empty(&self) -> bool {
        self.created_by_run.is_none() && self.created_by_automation.is_none()
    }

    /// Stamped provenance: the first-carried spellings as a caller
    /// saw them (the pure half of the provenance index's record rule).
    pub fn is_complete(&self) -> bool {
        self.created_by_run.is_some() && self.created_by_automation.is_some()
    }
}

/// A run in flight (the queue's current slot, made data so the core
/// stays dependency-free): the run's id, and the rotation member it was
/// pinned to when it has one (issue #107).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFlight {
    /// The run's id, as the queue assigned it.
    pub run: u64,
    /// The pinned agent (the automation executing the run), `None` on an
    /// unpinned run.
    pub agent: Option<String>,
}

/// One item's provenance out of all its spans (issue #113): the first
/// value of each field in the store's slice order — the task-creation
/// stamp. Later spans never rewrite it, so the link survives every
/// state transition of the item's lifecycle: a queued item keeps its
/// creating run through building, verifying, merging, releasing and
/// every side exit, however many further spans land.
pub fn first_run(spans: &[Span]) -> RunProvenance {
    let mut found = RunProvenance::default();
    for span in spans {
        if found.is_complete() {
            break;
        }
        if found.created_by_run.is_none() {
            found.created_by_run = span.created_by_run;
        }
        if found.created_by_automation.is_none() {
            found.created_by_automation = span.created_by_automation.clone();
        }
    }
    found
}

/// The creating-run stamp for one intake event (issue #113). `Some` when
/// all three hold:
///
///   1. the event creates the task — `issues.opened`, the event a
///      follow-up issue or a spawned sub-task arrives as (the action
///      fires once for an issue, and a redelivery is the delivery
///      gate's to drop);
///   2. the automation's marker is in the new issue's body — the
///      automation self-identifies its own creations, the same marker
///      the reporter comments carry and the anti-loop gate reads;
///   3. a run is in flight — the run whose work produced the task.
///
/// The automation's name is the pinned agent when the run has one
/// (issue #107), and otherwise the name the marker itself carries.
/// Everything else is `None`: a stamp on an event that creates nothing,
/// a creation that does not self-identify, or a creation with no run in
/// flight to name is no stamp.
pub fn creating_run(
    event: &WebhookEvent,
    marker: &str,
    inflight: Option<RunFlight>,
) -> Option<RunProvenance> {
    let inflight = inflight?;
    if event.event != "issues" || event.action() != Some("opened") {
        return None;
    }
    let issue_body = issue_body_of(event.body.as_ref()?).unwrap_or_default();
    if !issue_body.contains(marker) {
        return None;
    }
    Some(RunProvenance {
        created_by_run: Some(inflight.run),
        created_by_automation: inflight.agent.or_else(|| automation_from_marker(marker)),
    })
}

/// The issue `body` text of one webhook payload, as the marker gate
/// reads it: `issue.body`, the string field a `issues.*` payload names.
fn issue_body_of(body: &Value) -> Option<&str> {
    body.get("issue")
        .and_then(|issue| issue.get("body"))
        .and_then(Value::as_str)
}

/// The automation name a marker carries (issue #113):
/// `<!-- issue-agent:autonomous-run -->` names `issue-agent` — the
/// comment's inner text before its first `:`. A marker with no `:`
/// names itself wholly; an empty one names nothing.
pub fn automation_from_marker(marker: &str) -> Option<String> {
    let inner = marker.strip_prefix("<!--")?.strip_suffix("-->")?.trim();
    let name = inner.split(':').next().unwrap_or(inner).trim();
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::{span_id, ItemRef, Stage};

    fn item() -> ItemRef {
        ItemRef::parse("masoudghanbarii/spiral#113").expect("item")
    }

    fn span(run: u64, kind: &str) -> Span {
        Span::new(
            span_id("test", &format!("{run}:{kind}")),
            "2026-12-13T00:00:00Z".into(),
            Some(item()),
            Some(run),
            Stage::Build,
            kind,
            "spiral",
            "test",
            serde_json::Map::new(),
        )
    }

    fn payload(body: &str) -> Value {
        serde_json::from_str(body).expect("payload parses")
    }

    fn opened(body: &str) -> WebhookEvent {
        WebhookEvent {
            event: "issues".into(),
            delivery: "d1".into(),
            signature: None,
            body: Some(payload(body)),
        }
    }

    const MARKER: &str = "<!-- issue-agent:autonomous-run -->";

    /// A first-carried stamp never moves, however far the item's
    /// lifecycle then goes (issue #113): later spans — its own run, a
    /// verdict, a release — are read only for the fields they carry,
    /// and an unstamped later span erases nothing.
    #[test]
    fn first_run_keeps_the_creation_stamp_across_the_lifecycle() {
        let mut stamp = span(452, "event_seen");
        stamp.run = None;
        RunProvenance {
            created_by_run: Some(452),
            created_by_automation: Some("issue-agent".into()),
        }
        .apply_to(&mut stamp);
        let found = first_run(&[
            stamp,
            span(453, "queued"),
            span(453, "run_started"),
            span(453, "run_finished"),
        ]);
        assert_eq!(found.created_by_run, Some(452));
        assert_eq!(found.created_by_automation.as_deref(), Some("issue-agent"));
    }

    /// Each field is read independently (issue #106's convention): a
    /// history carrying only the automation name invents no run id and
    /// the other way round.
    #[test]
    fn first_run_reads_fields_independently() {
        let mut name_only = span(460, "event_seen");
        name_only.created_by_automation = Some("issue-agent".into());
        let found = first_run(&[name_only]);
        assert_eq!(found.created_by_automation.as_deref(), Some("issue-agent"));
        assert_eq!(found.created_by_run, None);
        assert!(first_run(&[]).is_empty());
        assert!(!found.is_empty());
    }

    /// `apply_to` stamps the two fields and never overwrites what a
    /// span already carried.
    #[test]
    fn apply_to_stamps_and_never_erasess() {
        let mut stamped = span(7, "event_seen");
        stamped.created_by_run = Some(7);
        RunProvenance {
            created_by_run: None,
            created_by_automation: Some("agent-1".into()),
        }
        .apply_to(&mut stamped);
        assert_eq!(stamped.created_by_run, Some(7), "None must not overwrite");
        assert_eq!(stamped.created_by_automation.as_deref(), Some("agent-1"));
    }

    /// The marker names its automation: the default marker names
    /// `issue-agent`, a colon-less marker names itself, and an empty
    /// one names nothing.
    #[test]
    fn automation_from_marker_names_the_marker_s_owner() {
        assert_eq!(
            automation_from_marker("<!-- issue-agent:autonomous-run -->").as_deref(),
            Some("issue-agent")
        );
        assert_eq!(
            automation_from_marker("<!-- probe-runner -->").as_deref(),
            Some("probe-runner")
        );
        assert_eq!(automation_from_marker("<!-- -->"), None);
        assert_eq!(automation_from_marker("no marker shape"), None);
    }

    /// The stamp at the intake: a marker-bearing `issues.opened` judged
    /// while the creating run is in flight records it, with the pinned
    /// agent's name when the run has one (issue #107) and the marker's
    /// name when it has not.
    #[test]
    fn creating_run_stamps_a_self_identified_creation_of_the_inflight_run() {
        let event = opened(&format!(
            r#"{{"action":"opened","issue":{{"number":42,"body":"follow-up from the run\n{MARKER}"}}}}"#
        ));
        let pinned = RunFlight {
            run: 452,
            agent: Some("agent-1".into()),
        };
        let stamped = creating_run(&event, MARKER, Some(pinned)).expect("stamp");
        assert_eq!(stamped.created_by_run, Some(452));
        assert_eq!(stamped.created_by_automation.as_deref(), Some("agent-1"));

        let unpinned = RunFlight {
            run: 452,
            agent: None,
        };
        let stamped = creating_run(&event, MARKER, Some(unpinned)).expect("stamp");
        assert_eq!(stamped.created_by_run, Some(452));
        assert_eq!(
            stamped.created_by_automation.as_deref(),
            Some("issue-agent"),
            "an unpinned run names the automation its marker carries"
        );
    }

    /// Everything that is not a self-identified creation of an in-flight
    /// run is no stamp (issue #113): a non-creating event, a body
    /// without the marker (a task the owner filed by hand), a null
    /// issue body, and a task created with no run in flight are all
    /// `None` — correlation alone invents no provenance.
    #[test]
    fn creating_run_stamps_nothing_without_self_identification_and_an_inflight_run() {
        let marked =
            format!(r#"{{"action":"opened","issue":{{"number":42,"body":"done\n{MARKER}"}}}}"#);
        let event = opened(&marked);
        let inflight = RunFlight {
            run: 452,
            agent: None,
        };

        // No run in flight: nothing to name.
        assert_eq!(creating_run(&event, MARKER, None), None);

        // No marker in the body: a task the automation did not write.
        let plain =
            opened(r#"{"action":"opened","issue":{"number":42,"body":"a hand-filed task"}}"#);
        assert_eq!(creating_run(&plain, MARKER, Some(inflight.clone())), None);

        // A null (or absent) issue body self-identifies nothing.
        let empty = opened(r#"{"action":"opened","issue":{"number":42,"body":null}}"#);
        assert_eq!(creating_run(&empty, MARKER, Some(inflight.clone())), None);

        // An event that creates nothing — a comment, a closed action —
        // is no stamp even with the marker present.
        let comment = WebhookEvent {
            event: "issue_comment".into(),
            delivery: "d2".into(),
            signature: None,
            body: Some(payload(&marked)),
        };
        assert_eq!(creating_run(&comment, MARKER, Some(inflight.clone())), None);
        let closed = opened(&format!(
            r#"{{"action":"closed","issue":{{"number":42,"body":"{MARKER}"}}}}"#
        ));
        assert_eq!(creating_run(&closed, MARKER, Some(inflight)), None);
    }

    /// One run creating several tasks links each task independently
    /// (issue #113, the multi-task pitfall): every task's own first
    /// span carries the same creating run, and no task's stamp moves
    /// another's.
    #[test]
    fn one_run_stamps_each_created_task_independently() {
        let event = opened(&format!(
            r#"{{"action":"opened","issue":{{"body":"spawned\n{MARKER}"}}}}"#
        ));
        let inflight = RunFlight {
            run: 452,
            agent: None,
        };
        let stamp = creating_run(&event, MARKER, Some(inflight)).expect("stamp");

        let mut first = span(453, "event_seen");
        first.run = None;
        stamp.apply_to(&mut first);
        let mut second = span(454, "event_seen");
        second.run = None;
        stamp.apply_to(&mut second);
        let mut third = span(455, "event_seen");
        third.run = None;
        stamp.apply_to(&mut third);

        // A later run creates a further task with its own stamp.
        let later = creating_run(
            &event,
            MARKER,
            Some(RunFlight {
                run: 500,
                agent: None,
            }),
        )
        .expect("stamp");
        let mut fourth = span(501, "event_seen");
        fourth.run = None;
        later.apply_to(&mut fourth);

        for (name, found) in [
            ("first", first_run(&[first.clone(), span(453, "queued")])),
            ("second", first_run(&[second.clone()])),
            ("third", first_run(&[third])),
        ] {
            assert_eq!(found.created_by_run, Some(452), "{name} keeps run 452");
            assert_eq!(
                found.created_by_automation.as_deref(),
                Some("issue-agent"),
                "{name} keeps the automation"
            );
        }
        assert_eq!(
            first_run(&[fourth]).created_by_run,
            Some(500),
            "the later task links its own creating run"
        );
    }
}
