//! What the canvas shows of a line beside its file (issue #3999): how the
//! newest run stands, how its triggers do, and what each step may touch. And
//! the proof of a run, put together from the run and the trace.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::Path;

use spiral_core::connectors::grants::{reach, Reached};
use spiral_core::credential_session::format_rfc3339_utc_secs;
use spiral_core::factory_line::engine::{Run, State};
use spiral_core::factory_line::proof::{Action, Of, Proof};
use spiral_core::factory_line::triggers::Trigger;
use spiral_core::factory_line::Line;
use spiral_core::span::ItemRef;
use spiral_store::line_runs::LineRuns;
use spiral_store::trace::{ItemTrace, TraceStore};
use spiral_store::{connections, watches};

use super::{read, tree};
use crate::connect::project_of;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shown {
    /// The newest run, if there was one.
    pub run: Option<String>,
    /// The steps at work, each in a word.
    pub live: BTreeMap<String, String>,
    /// The steps that go no further by themselves, and why.
    pub held: BTreeMap<String, String>,
    /// The steps the newest run got through, done or failed.
    pub past: BTreeMap<String, String>,
    /// The criteria that hold.
    pub proven: BTreeSet<String>,
    /// The newest run is there and its record, or a line of it, does not
    /// read, so what it does not show as proven is not known.
    pub unread: bool,
    /// How each trigger does, in the file's order.
    pub triggers: Vec<Heard>,
    pub scopes: Vec<Reached>,
}

/// How a trigger does: its words, and whether it works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heard {
    pub words: String,
    pub works: bool,
}

/// Look at the line as the file in `dir` has it now.
pub fn shown(home: &Path, dir: &Path, line: &Line) -> Shown {
    let Ok(project) = project_of(dir) else {
        return Shown::default();
    };
    let (code, _) = tree::home(Path::new(&project), home);
    let all = connections::read(home).unwrap_or_default();
    let mut out = Shown {
        scopes: reach(line, &code, &project, &all),
        triggers: triggers(home, &project, line),
        ..Shown::default()
    };
    let runs = LineRuns::open(home);
    let Some(about) = runs.newest(&project, line.name()) else {
        return out;
    };
    let own = runs.yaml(&about.id).ok().and_then(|yaml| read(&yaml).ok());
    let (Some(own), Ok(events)) = (own, runs.events(&about.id)) else {
        out.unread = true;
        return out;
    };
    out.unread = runs.damaged(&about.id).unwrap_or(true);
    let run = Run::of(&own, &events);
    let holds = run.criteria().into_iter();
    let holds = holds.filter(|(_, standing)| standing.holds());
    out.proven = holds.map(|(name, _)| name).collect();
    // While a run goes, a loop may send it back, and an earlier turn's end
    // no longer says how a step stands.
    let over = run.ended.is_some();
    for (at, step) in own.steps.iter().enumerate().filter(|_| over) {
        let word = match run.last(at).map(|turn| turn.state) {
            Some(State::Done) => "done",
            Some(State::Failed) => "failed",
            _ => continue,
        };
        out.past.insert(step.id.clone(), word.into());
    }
    if run.ended.is_none() {
        let blocked = runs.blocked(&about.id);
        let driven = runs.driven(&about.id);
        for (step, word) in run.doing() {
            let held = match (blocked.get(&step), driven) {
                (Some(why), _) => why.join(". "),
                (None, false) => "The run was cut off".into(),
                (None, true) => {
                    out.live.insert(step, word);
                    continue;
                }
            };
            out.held.insert(step, held);
        }
        // A fact that nobody proves holds up the steps that wait for it.
        for (at, step) in own.steps.iter().enumerate() {
            let waits = step.words("requires");
            let why = blocked
                .iter()
                .find(|(fact, _)| waits.contains(&fact.as_str()));
            if let Some((_, why)) = why.filter(|_| run.last(at).is_none()) {
                out.held.insert(step.id.clone(), why.join(". "));
            }
        }
    }
    out.run = Some(about.id);
    out
}

fn triggers(home: &Path, project: &str, line: &Line) -> Vec<Heard> {
    let all = watches::read(home).unwrap_or_default();
    let watched = all.get(project).filter(|one| one.on);
    let each = Trigger::all(line).into_iter().map(|trigger| {
        let Some(watched) = watched else {
            return Heard {
                words: "Not watched".into(),
                works: false,
            };
        };
        match watched.triggers.get(&trigger.key()) {
            Some(health) => match &health.why {
                Some(why) => Heard {
                    words: why.clone(),
                    works: false,
                },
                None => Heard {
                    words: health.mode.clone(),
                    works: true,
                },
            },
            None => Heard {
                words: "Not looked yet".into(),
                works: false,
            },
        }
    });
    each.collect()
}

/// The spans a run's own are among. A trace that cannot be read is an error:
/// a proof must not say that nothing was done.
fn traced(home: &Path, item: Option<ItemRef>, since: u64) -> std::io::Result<ItemTrace> {
    let store = TraceStore::open(home)?;
    if let Some(item) = item {
        return store.read_item_strict(&item);
    }
    let days = std::fs::read_dir(home.join("traces/_fleet"));
    if let Some(error) = days.err().filter(|one| one.kind() != ErrorKind::NotFound) {
        return Err(error);
    }
    let mut all = ItemTrace::default();
    let first = format_rfc3339_utc_secs(since);
    let days = store.fleet_dates().into_iter();
    for date in days.filter(|date| first.get(..10).is_none_or(|first| date.as_str() >= first)) {
        let day = store.read_fleet_strict(&date)?;
        all.spans.extend(day.spans);
        all.parse_errors += day.parse_errors;
    }
    Ok(all)
}

/// Each place as it is written and as the disk knows it, the longest first.
fn places(all: &[(&Path, &str)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (path, word) in all {
        let real = path.canonicalize().ok();
        for one in [Some(path.to_path_buf()), real].into_iter().flatten() {
            let text = one.display().to_string();
            // `/` or nothing would be in every text.
            if text.len() > 1 {
                out.push((text, word.to_string()));
            }
        }
    }
    out.sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));
    out
}

/// The proof of a run, open or over.
pub fn proof(home: &Path, id: &str) -> Result<Proof, String> {
    let words = |error: std::io::Error| error.to_string();
    let runs = LineRuns::open(home);
    let about = runs.about(id).map_err(words)?;
    let yaml = runs.yaml(id).map_err(words)?;
    let events = runs.events(id).map_err(words)?;
    let line = read(&yaml)?;
    // A run for a work item is traced with the item.
    let item = about.item.as_deref();
    let item_ref = item.and_then(|item| ItemRef::parse(item).ok());
    let trace =
        traced(home, item_ref, about.started).map_err(|error| format!("The trace: {error}"))?;
    let actions = trace.spans.iter().filter(|span| {
        span.kind == "line.action" && span.attrs.get("run").and_then(|run| run.as_str()) == Some(id)
    });
    let actions = actions.map(|span| {
        let of = |key: &str| {
            let text = span.attrs.get(key).and_then(|value| value.as_str());
            text.unwrap_or("").to_string()
        };
        Action {
            at: span.ts.clone(),
            step: of("step"),
            connector: of("connector"),
            scope: of("scope"),
            action: of("action"),
        }
    });
    let folder = Path::new(&about.project).file_name();
    let folder = folder.map_or("", |name| name.to_str().unwrap_or(""));
    let mut parts = runs.all();
    parts.retain(|one| one.parent.as_deref() == Some(id));
    parts.sort_by(|a, b| (a.started, &a.id).cmp(&(b.started, &b.id)));
    let parts: Result<Vec<Proof>, String> = parts.iter().map(|one| proof(home, &one.id)).collect();
    let own = runs.folder(id).map_err(words)?;
    let person = std::env::var("HOME").unwrap_or_default();
    let of = Of {
        run: id,
        project: match about.repo.is_empty() {
            true => folder,
            false => &about.repo,
        },
        item,
        trigger: &about.trigger,
        prompt: &about.prompt,
        started: about.started,
        yaml: &yaml,
        actions: actions.collect(),
        unread: trace.parse_errors,
        parts: parts?,
        paths: &places(&[
            (&own, "<run>"),
            (Path::new(&about.project), "<project>"),
            (home, "<spiral>"),
            (Path::new(&person), "~"),
        ]),
    };
    Ok(Proof::of(of, &line, &events))
}
