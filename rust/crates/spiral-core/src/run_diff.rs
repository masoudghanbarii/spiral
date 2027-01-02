//! What a work item changed, as cards: its pull request and checks first,
//! then one card per file.

use crate::ci::glob_match;
use crate::ci_poll::{ending, Ending};
use crate::redact::redact;
use crate::run_log::{clip, Card, Tone};

/// Lines painted per file, and files painted per change. A reader who
/// needs more has the GitHub link.
const MAX_LINES: usize = 400;
const MAX_FILES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckState {
    Passed,
    Failed,
    /// Stopped before it could pass or fail. It holds a gate as a failure
    /// does, and only the display tells them apart (issue #6039).
    Cancelled,
    Running,
}

impl CheckState {
    /// What a view shows for a provider's word. A gate asks
    /// [`ending`], never this.
    pub fn of(word: &str) -> CheckState {
        match ending(word) {
            Ending::Passed | Ending::Neutral => CheckState::Passed,
            Ending::Running => CheckState::Running,
            Ending::Failed if word.eq_ignore_ascii_case("cancelled") => CheckState::Cancelled,
            Ending::Failed => CheckState::Failed,
        }
    }
}

/// The item's pull request, as GitHub reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullFacts {
    pub number: u64,
    pub title: String,
    /// `open`, `draft`, `merged` or `closed`.
    pub state: String,
    pub checks: Vec<(String, CheckState)>,
}

/// One item's change: from the run's own worktree, or its pull request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Change {
    pub branch: Option<String>,
    pub pull: Option<PullFacts>,
    pub added: usize,
    pub removed: usize,
    pub files: usize,
    pub cards: Vec<Card>,
    /// The frozen path globs the files were marked with; `None` when the
    /// factory definition could not be asked about, so a later read asks.
    pub frozen: Option<Vec<String>>,
    /// The card of the file written last (issue #5306), in a worktree.
    pub latest: Option<usize>,
}

/// The `[frozen] paths` of a factory definition (issue #5306). Only that
/// table is read, so a definition from another version still answers.
pub fn frozen_paths(definition: &str) -> Vec<String> {
    let table = definition.parse::<toml::Table>().unwrap_or_default();
    let paths = table.get("frozen").and_then(|frozen| frozen.get("paths"));
    paths
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|path| Some(path.as_str()?.to_string()))
        .collect()
}

impl Change {
    /// Read a unified git diff. The counts cover every file, also those
    /// past the painted limit.
    pub fn new(branch: Option<String>, pull: Option<PullFacts>, diff: &str) -> Change {
        Change::guarded(branch, pull, diff, None)
    }

    /// [`Change::new`], with every file under a frozen path marked: one
    /// moved out of a frozen path counts too.
    pub fn guarded(
        branch: Option<String>,
        pull: Option<PullFacts>,
        diff: &str,
        frozen: Option<Vec<String>>,
    ) -> Change {
        let mut change = Change {
            branch,
            frozen,
            ..Change::default()
        };
        change.cards.extend(pull.as_ref().map(pull_card));
        change.pull = pull;
        let mut file: Option<File> = None;
        for line in diff.lines() {
            if line.starts_with("diff --git ") {
                change.close(file.take());
                file = Some(File::new(line));
            } else if let Some(file) = &mut file {
                file.push(line);
            }
        }
        change.close(file);
        change
    }

    fn close(&mut self, file: Option<File>) {
        let Some(file) = file else { return };
        self.files += 1;
        self.added += file.added;
        self.removed += file.removed;
        if self.files <= MAX_FILES {
            let globs = self.frozen.as_deref().unwrap_or_default();
            let frozen = globs.iter().any(|glob| {
                glob_match(glob, &file.path)
                    || file
                        .from
                        .as_ref()
                        .is_some_and(|from| glob_match(glob, from))
            });
            let mut card = file.card();
            if frozen {
                card.meta = format!("frozen · {}", card.meta);
                card.tone = Tone::Bad;
            }
            self.cards.push(card);
        } else if self.files == MAX_FILES + 1 {
            self.cards.push(Card {
                title: format!("Only the first {MAX_FILES} files are shown"),
                tone: Tone::Muted,
                ..Card::default()
            });
        }
    }

    /// A pull request's files are shown, and what its base branch froze
    /// could not be read, so none of them is marked.
    pub fn frozen_unread(&self) -> bool {
        self.pull.is_some() && self.frozen.is_none() && self.files > 0
    }

    /// `+996 −104 · 29 files`, as the frame's "Diff" row.
    pub fn summary(&self) -> String {
        let files = if self.files == 1 { "file" } else { "files" };
        format!("+{} -{} · {} {files}", self.added, self.removed, self.files)
    }
}

fn pull_card(pull: &PullFacts) -> Card {
    let count = |state| pull.checks.iter().filter(|(_, s)| *s == state).count();
    let (passed, failed, cancelled, running) = (
        count(CheckState::Passed),
        count(CheckState::Failed),
        count(CheckState::Cancelled),
        count(CheckState::Running),
    );
    let mut meta = vec![pull.state.clone()];
    for (count, word) in [
        (failed, "failed"),
        (cancelled, "cancelled"),
        (running, "running"),
        (passed, "passed"),
    ] {
        if count > 0 {
            meta.push(format!("{count} {word}"));
        }
    }
    if pull.checks.is_empty() {
        meta.push("no checks".into());
    }
    let mut lines: Vec<(Tone, String)> = pull
        .checks
        .iter()
        .map(|(name, state)| match state {
            CheckState::Failed => (Tone::Bad, format!("⚡ failed   {name}")),
            CheckState::Cancelled => (Tone::Plain, format!("⊘ cancelled {name}")),
            CheckState::Running => (Tone::Plain, format!("● running  {name}")),
            CheckState::Passed => (Tone::Good, format!("✓ passed   {name}")),
        })
        .collect();
    // What needs a person comes first.
    lines.sort_by_key(|(tone, _)| match tone {
        Tone::Bad => 0,
        Tone::Plain => 1,
        _ => 2,
    });
    Card {
        title: format!("#{} {}", pull.number, pull.title),
        meta: meta.join(" · "),
        tone: if failed > 0 { Tone::Bad } else { Tone::Plain },
        lines,
        markdown: false,
    }
}

struct File {
    path: String,
    /// The path a renamed file left.
    from: Option<String>,
    word: Option<&'static str>,
    added: usize,
    removed: usize,
    /// Inside a hunk, `---` and `+++` are content.
    hunk: bool,
    lines: Vec<(Tone, String)>,
    left_out: usize,
}

impl File {
    fn new(header: &str) -> File {
        // `diff --git a/x b/x`; a rename names the new path further down.
        let path = header
            .rsplit_once(" b/")
            .map_or("file", |(_, path)| path)
            .trim_end_matches('"');
        File {
            path: path.to_string(),
            from: None,
            word: None,
            added: 0,
            removed: 0,
            hunk: false,
            lines: Vec::new(),
            left_out: 0,
        }
    }

    fn push(&mut self, line: &str) {
        if line.starts_with("@@") {
            self.hunk = true;
            return self.keep(Tone::Muted, line);
        }
        if !self.hunk {
            if line.starts_with("new file") {
                self.word = Some("new");
            } else if line.starts_with("deleted file") {
                self.word = Some("deleted");
            } else if let Some(from) = line.strip_prefix("rename from ") {
                self.from = Some(from.to_string());
            } else if line.starts_with("rename to") {
                self.word = Some("renamed");
            } else if line.starts_with("Binary files") {
                self.word = Some("binary");
            }
            return;
        }
        match line.as_bytes().first() {
            Some(b'+') => {
                self.added += 1;
                self.keep(Tone::Good, line);
            }
            Some(b'-') => {
                self.removed += 1;
                self.keep(Tone::Bad, line);
            }
            _ => self.keep(Tone::Plain, line),
        }
    }

    fn keep(&mut self, tone: Tone, line: &str) {
        if self.lines.len() < MAX_LINES {
            self.lines.push((tone, clip(&redact(line))));
        } else {
            self.left_out += 1;
        }
    }

    fn card(mut self) -> Card {
        if self.left_out > 0 {
            let text = format!("… {} more lines not shown", self.left_out);
            self.lines.push((Tone::Muted, text));
        }
        let mut meta = format!("+{} -{}", self.added, self.removed);
        if let Some(word) = self.word {
            meta = format!("{word} · {meta}");
        }
        Card {
            title: self.path,
            meta,
            tone: Tone::Plain,
            lines: self.lines,
            markdown: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\nindex 1..2 100644\n--- a/src/a.rs\n\
        +++ b/src/a.rs\n@@ -1,3 +1,3 @@ fn a()\n same\n--- a rule\n+new\n+more\n\
        diff --git a/b.png b/b.png\nnew file mode 100644\nBinary files /dev/null and b/b.png differ\n";

    #[test]
    fn a_diff_becomes_one_card_per_file() {
        let change = Change::new(Some("fix".into()), None, DIFF);
        assert_eq!(change.summary(), "+2 -1 · 2 files");
        assert_eq!(change.cards[0].title, "src/a.rs");
        assert_eq!(change.cards[0].meta, "+2 -1");
        let tones: Vec<Tone> = change.cards[0]
            .lines
            .iter()
            .map(|(tone, _)| *tone)
            .collect();
        assert_eq!(
            tones,
            [Tone::Muted, Tone::Plain, Tone::Bad, Tone::Good, Tone::Good]
        );
        assert_eq!(change.cards[1].meta, "binary · +0 -0");
        assert!(Change::new(None, None, "").cards.is_empty());
    }

    #[test]
    fn files_under_a_frozen_path_are_marked() {
        let globs = frozen_paths("schema = 9\n[frozen]\npaths = [\"src/**\"]\n");
        assert_eq!(globs, ["src/**"]);
        let moved = "diff --git a/src/b b/c\nsimilarity index 100%\nrename from src/b\n\
            rename to c\n";
        let change = Change::guarded(None, None, &format!("{DIFF}{moved}"), Some(globs));
        let marked: Vec<bool> = change
            .cards
            .iter()
            .map(|card| card.meta.starts_with("frozen · ") && card.tone == Tone::Bad)
            .collect();
        assert_eq!(marked, [true, false, true]);
        assert!(frozen_paths("not toml [").is_empty());
    }

    #[test]
    fn a_pull_request_whose_frozen_paths_went_unread_says_so() {
        let pull = PullFacts {
            number: 1,
            ..PullFacts::default()
        };
        let read = |frozen| Change::guarded(None, Some(pull.clone()), DIFF, frozen);
        assert!(read(None).frozen_unread());
        assert!(!read(Some(Vec::new())).frozen_unread());
        assert!(!Change::new(None, None, DIFF).frozen_unread());
    }

    #[test]
    fn a_huge_file_says_what_it_leaves_out() {
        let diff = format!(
            "diff --git a/x b/x\n@@ -0,0 +1,500 @@\n{}",
            "+line\n".repeat(500)
        );
        let change = Change::new(None, None, &diff);
        assert_eq!(change.added, 500);
        let last = change.cards[0].lines.last();
        assert_eq!(
            last.map(|(_, line)| line.as_str()),
            Some("… 101 more lines not shown")
        );
    }

    #[test]
    fn a_cancelled_check_is_counted_apart_and_still_holds_the_gate() {
        assert_eq!(CheckState::of("CANCELLED"), CheckState::Cancelled);
        assert_eq!(ending("CANCELLED"), Ending::Failed);
        assert_eq!(CheckState::of("TIMED_OUT"), CheckState::Failed);
        let card = pull_card(&PullFacts {
            checks: vec![("test".into(), CheckState::Cancelled)],
            ..PullFacts::default()
        });
        assert!(card.meta.ends_with("1 cancelled"), "{}", card.meta);
        assert!(!card.meta.contains("failed"), "{}", card.meta);
        assert_eq!(card.tone, Tone::Plain);
        assert_eq!(card.lines, [(Tone::Plain, "⊘ cancelled test".to_string())]);
    }

    #[test]
    fn failed_checks_lead_the_pull_request_card() {
        let pull = PullFacts {
            number: 12,
            title: "Fix".into(),
            state: "open".into(),
            checks: vec![
                ("lint".into(), CheckState::Passed),
                ("test".into(), CheckState::Failed),
            ],
        };
        let change = Change::new(None, Some(pull), "");
        assert_eq!(change.cards[0].title, "#12 Fix");
        assert_eq!(change.cards[0].meta, "open · 1 failed · 1 passed");
        assert_eq!(change.cards[0].tone, Tone::Bad);
        assert_eq!(change.cards[0].lines[0].1, "⚡ failed   test");
    }
}
