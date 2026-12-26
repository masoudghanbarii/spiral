//! What the canvas shows of a line beside its file (issue #3999): how the
//! newest run stands, how its triggers do, and what each step may touch. And
//! the proof of a run, put together from the run and the trace.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use spiral_core::connectors::grants::{reach, Reached};
use spiral_core::factory_line::engine::Run;
use spiral_core::factory_line::proof::{Action, Of, Proof};
use spiral_core::factory_line::triggers::Trigger;
use spiral_core::factory_line::Line;
use spiral_core::span::ItemRef;
use spiral_store::line_runs::LineRuns;
use spiral_store::trace::TraceStore;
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
    /// The criteria that hold.
    pub proven: BTreeSet<String>,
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
        return out;
    };
    let run = Run::of(&own, &events);
    let holds = run.criteria().into_iter();
    let holds = holds.filter(|(_, standing)| standing.holds());
    out.proven = holds.map(|(name, _)| name).collect();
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

/// The proof of a run, open or over.
pub fn proof(home: &Path, id: &str) -> Result<Proof, String> {
    let words = |error: std::io::Error| error.to_string();
    let runs = LineRuns::open(home);
    let about = runs.about(id).map_err(words)?;
    let yaml = runs.yaml(id).map_err(words)?;
    let events = runs.events(id).map_err(words)?;
    let line = read(&yaml)?;
    let store = TraceStore::open(home).map_err(words)?;
    // A run for a work item is traced with the item.
    let item = about.item.as_deref();
    let spans = match item.and_then(|item| ItemRef::parse(item).ok()) {
        Some(item) => store.read_item(&item).spans,
        None => store.fleet_spans(),
    };
    let actions = spans.iter().filter(|span| {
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
    };
    Ok(Proof::of(of, &line, &events))
}
