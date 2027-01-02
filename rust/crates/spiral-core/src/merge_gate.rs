//! spiral_core::merge_gate - the deterministic merge-gate tripwire
//! (issue #235): the declarative rules of `[merge_gate]` evaluated
//! against one pull request's diff, before any probabilistic judge sees
//! the change.
//!
//! The tripwire is the layer the LLM judge can never be the only thing
//! guarding: the rules live in the factory definition (ADR-0001 D9), the
//! evaluation is pure over a parsed diff, and a fired rule names its own
//! reason. The gate handles three rule types -
//!
//!   - `path_globs` (the frozen-paths shape): the diff's changed paths,
//!     **renamed paths included** - the diff input carries rename
//!     detection, so a moved file cannot hide behind its old name
//!     (pitfall 5);
//!   - `content_patterns` (keyword literals): the case-insensitive
//!     substring scan over the **added or modified** lines only, with the
//!     comment lines skipped when the rule asks (pitfall 6);
//!   - `max_added` / `max_removed`: the diff's size against the
//!     threshold.
//!
//! Modes: `observe` records and labels without holding; `enforce` is
//! where the hold bites. The hold is keyed to the diff's head and
//! re-evaluated per attempt: the gate owns no grace window, so a CI
//! pipeline whose aggregator check appears only after its dependents
//! complete cannot be abandoned by a timer here (pitfall 1) - the check
//! watching stays with the facts, the hold stays with the rules.
//!
//! The callers (the executor before the verifier agent, the ingest fold
//! before the `pr_merged` fact, and the `spiral gate` command) share this
//! module's evaluation, comment shape and label naming, so a re-run
//! cannot post a second gate comment (pitfall 3): the posted marker of a
//! comment carries the evaluated head and the sorted fired-rule ids, and
//! deduplication matches on it. Labels carry one prefix and the gate's
//! re-run drops the prefix's stale members before applying today's
//! (pitfall 4), each label application riding the reason comment with
//! the fired rules named (pitfall 8).
//!
//! Pure: takes data and returns data - no git call, no clock, no gh
//! (ADR-0001 D2); the diff input is parsed from the caller's git output.

use crate::ci::glob_match;
use crate::factory::{MergeGate, MergeGateMode, MergeGateRule};
use crate::redact::secret_tokens;
use crate::span::{span_id, ItemRef, Span, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map};

/// The marker comment one gate verdict is deduplicated against
/// (issue #235 pitfall 3): an HTML comment GitHub never paints, naming
/// the gate, the evaluated head and the fired rules' ids in file order -
/// `<!-- spiral:merge-gate v1 sha=<head> rules=<ids> -->`. The executor
/// and the CLI post comments that carry it; the callers match a stored
/// comment's marker to decide update-vs-post.
pub const VERDICT_MARKER: &str = "spiral:merge-gate v1";

// ------------------------------------------------------------------ diff

/// One changed file of a parsed diff input: the status line's shape
/// (`M`, `A`, `D`, `R100`, …), the old and (renamed) new paths, the
/// changed-line count and the added/modified lines the content patterns
/// scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffFile {
    /// The change's status character(s) as `git diff --name-status`
    /// spells it. `R100`/`C`-shaped statuses carry the rename/copy.
    pub status: String,
    /// The path the change left; for a rename, the previous name.
    pub old_path: String,
    /// The path the change reads today; for a rename, the new name. The
    /// path-glob matcher reads this one, never `old_path`.
    pub path: String,
    /// The number of added or modified lines.
    pub added: u64,
    /// The number of removed lines.
    pub removed: u64,
    /// The added or modified lines: `(line number in the new file,
    /// line text)`. Only what the content matcher may see; never
    /// removed-only lines.
    pub lines: Vec<(u64, String)>,
}

/// A parsed diff input: the caller's `git diff -M -z …` output (the
/// worktree path, null-terminated so non-ASCII names read exact) or a
/// `gh pr diff` text (the executor path) through [`parse_name_status`]
/// and [`parse_unified`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diff {
    /// The changed files, in diff order; one file appears once.
    pub files: Vec<DiffFile>,
    /// The head the diff evaluates. Empty when the caller could not
    /// name one - a headless evaluation labels, but comment markers
    /// never match a empty head, so a headless apply never updates.
    pub head: String,
}

impl Diff {
    /// Whether any file changed at all - the empty diff (no files) is
    /// the verdict "nothing can fire" honestly.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// `git diff -M -z --name-status` output as `Vec<(status, old, new)>`
/// rows: NUL-separated entries, `X\0path\0` (one path) or
/// `X\0old\0new\0` (a rename/copy's two paths). Non-ASCII bytes ride
/// the lossless read of the input text - the caller decodes the diff
/// with `String::from_utf8_lossy` and the `-z` form never quotes.
pub fn parse_name_status(raw: &str) -> Vec<(String, String, String)> {
    let mut rows = Vec::new();
    let mut parts = raw.split('\0');
    while let Some(entry) = parts.next() {
        if entry.is_empty() {
            break;
        }
        let status = entry.to_string();
        let Some(first) = parts.next().map(str::to_string) else {
            break;
        };
        // Rename statuses (X in R.., C..) carry the source path after
        // the status; plain statuses do not. The two-path spelling is
        // the `-z` contract for X100…X, so the entry count decides.
        let rename_like = status.starts_with('R') || status.starts_with('C');
        let second = if rename_like {
            parts.next().map(str::to_string)
        } else {
            None
        };
        match second {
            Some(new) => rows.push((status, first, new)),
            None => rows.push((status, first.clone(), first)),
        }
    }
    rows
}

/// Build the diff of the `-z --name-status` rows (the paths) merged with
/// the unified diff's per-file lines (the content patterns' material).
/// The name-status rows name the files; the unified text fills
/// `added`/`removed`/`lines`. A file the unified side names but
/// name-status does not (no `-z` input, the executor's `gh pr diff`
/// text) still enters - the headless merge keeps both sides' files.
pub fn diff_from_files(rows: &[(String, String, String)], unified: &str) -> Diff {
    let mut by_path: Vec<DiffFile> = rows
        .iter()
        .map(|(status, old, new)| DiffFile {
            status: status.clone(),
            old_path: old.clone(),
            path: new.clone(),
            added: 0,
            removed: 0,
            lines: Vec::new(),
        })
        .collect();
    for file in parse_unified(unified) {
        match by_path.iter_mut().find(|f| f.path == file.path) {
            Some(slot) => {
                slot.added = file.added;
                slot.removed = file.removed;
                slot.lines = file.lines;
            }
            None => by_path.push(file),
        }
    }
    Diff {
        files: by_path,
        head: String::new(),
    }
}

/// The unified diff text (the standard `git diff` shape, `gh pr diff`'s
/// output) parsed per file: hunk `@@ -a,b +c,d @@` headers give the
/// added lines' numbers, `+text` lines fill `lines`, `-text` lines count
/// into `removed`, and the `rename from`/`rename to` headers (rename
/// detection's spelling in a unified diff) carry the old/new names (the
/// pitfall-5 contract again, this time in the text form).
///
/// Non-ASCII names: `gh pr diff` quotes them the git way (`"a/…"`);
/// the quotes are stripped after the known prefixes. Paths with spaces
/// resolve from the exact `rename`/`---`/`+++` lines; the
/// `diff --git` header split on `" b/"` is the best-effort default
/// between those lines.
pub fn parse_unified(text: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut current: Option<usize> = None;
    let mut new_line: u64 = 0;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let (a, b) = header_paths(rest);
            files.push(DiffFile {
                status: String::new(),
                old_path: a,
                path: b,
                added: 0,
                removed: 0,
                lines: Vec::new(),
            });
            current = Some(files.len() - 1);
            continue;
        }
        if let Some(name) = line.strip_prefix("rename from ") {
            if let Some(slot) = current.and_then(|i| files.get_mut(i)) {
                slot.old_path = unquote(name);
            }
            continue;
        }
        if let Some(name) = line.strip_prefix("rename to ") {
            if let Some(slot) = current.and_then(|i| files.get_mut(i)) {
                slot.path = unquote(name);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- ") {
            if let Some(name) = unquote(rest).strip_prefix("a/") {
                if let Some(slot) = current.and_then(|i| files.get_mut(i)) {
                    slot.old_path = name.to_string();
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            if let Some(name) = unquote(rest).strip_prefix("b/") {
                if let Some(slot) = current.and_then(|i| files.get_mut(i)) {
                    slot.path = name.to_string();
                }
            }
            continue;
        }
        let Some(rest) = line.strip_prefix("@@ -") else {
            // Inside a hunk body the first byte decides; outside one
            // (index/similarity/binary preamble) the line is preamble.
            if let Some(body) = line.strip_prefix('+') {
                if let Some(slot) = current.and_then(|i| files.get_mut(i)) {
                    slot.lines.push((new_line.max(1), body.to_string()));
                    slot.added += 1;
                    new_line += 1;
                }
            } else if line.starts_with('-') {
                if let Some(slot) = current.and_then(|i| files.get_mut(i)) {
                    slot.removed += 1;
                }
            } else if line.starts_with(' ') {
                new_line += 1;
            }
            continue;
        };
        let (_, new_start) = hunk_starts(rest);
        new_line = new_start;
    }
    files
}

/// Strip one pair of git's double quotes from a quoted path (the
/// `"a/…"` spelling of `gh pr diff`'s non-ASCII names).
fn unquote(name: &str) -> String {
    let name = name.trim();
    match (name.starts_with('"'), name.ends_with('"')) {
        (true, true) => name[1..name.len() - 1].to_string(),
        _ => name.to_string(),
    }
}

/// The `a/old b/new` halves of a `diff --git` header (quoted or bare).
/// A quoted pair - git's spelling for names with non-ASCII bytes or
/// special characters - reads as `"a/old" "b/new"`, so the plain
/// ` b/` split misses; the quoted shape is split on the first name's
/// closing quote and its quotes are stripped. Paths with spaces
/// outside quotes resolve through the exact `---`/`+++` lines.
fn header_paths(rest: &str) -> (String, String) {
    if let Some(quoted) = rest.strip_prefix('"') {
        if let Some(end) = quoted.find('"') {
            let old = &quoted[..end];
            let b_side = quoted[end + 1..].trim_start().trim_start_matches('"');
            let new = b_side.trim_end_matches('"');
            return (
                old.strip_prefix("a/").unwrap_or(old).to_string(),
                new.strip_prefix("b/").unwrap_or(new).to_string(),
            );
        }
    }
    let Some((a, b)) = rest.split_once(" b/") else {
        return (String::new(), String::new());
    };
    let old = a.strip_prefix('a').unwrap_or(a).trim_start_matches('/');
    let quoted_b = b.trim_end_matches('"');
    (unquote(old), unquote(quoted_b))
}

/// `-a,b +c,d @@` of a hunk header (the `@@ -` prefix already striped):
/// the old side's start and the new side's start `(old, new)`. The
/// count halves are numbers only; a missing `,count` is exactly 1
/// (git's spelling), and an unreadable count falls to 1 rather than
/// guessing at the line numbers.
fn hunk_starts(rest: &str) -> (u64, u64) {
    let (old, rest) = match rest.split_once(' ') {
        Some((old, rest)) => (old, rest),
        None => (rest, ""),
    };
    let old = old.split_once(',').map_or(old, |(start, _)| start);
    let new = rest.strip_prefix('+').unwrap_or(rest);
    let (new, _) = match new.split_once(' ') {
        Some((start, _)) => (start, ()),
        None => (new, ()),
    };
    let new = new.split_once(',').map_or(new, |(start, _)| start);
    (
        old.parse::<u64>().unwrap_or(1),
        new.parse::<u64>().unwrap_or(1),
    )
}

// ---------------------------------------------------------------- verdict

/// One fired rule of an evaluation: the rule's `id` and `reason`, plus
/// the concrete hits - the paths that matched (`path_globs`), the
/// `(file, line, pattern)` triples (`content_patterns`), or the size
/// numbers that crossed the threshold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fired {
    /// The rule's id from the definition.
    pub id: String,
    /// The rule's reason, verbatim from the definition - the words the
    /// gate comment and the panel show.
    pub reason: String,
    /// The matched paths (path rules): each changed path the rule's
    /// globs name.
    pub paths: Vec<String>,
    /// The content hits: `(file, line number, pattern)` in file order.
    pub hits: Vec<(String, u64, String)>,
    /// The lines added / removed when a size threshold fired; empty
    /// vec otherwise.
    pub sizes: Vec<(u64, u64)>,
}

/// One evaluation's verdict (issue #235): the fired rules, the glob-gap
/// warnings and the head the evaluation is keyed to. The gate's
/// consumers read `mode` from the definition themselves; the verdict is
/// the fired rules and their words.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// The fired rules, in the definition's rule order.
    pub fired: Vec<Fired>,
    /// The glob-gap warnings (pitfall 7): the known-sensitive paths no
    /// configured rule's globs cover.
    pub warnings: Vec<String>,
    /// The head the diff evaluates (the diff input's `head`).
    pub head: String,
    /// The changed personal agent files (issue #5159): told, never held.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advisories: Vec<String>,
}

impl Verdict {
    /// Whether anything fired at all.
    pub fn held(&self) -> bool {
        !self.fired.is_empty()
    }

    /// The fired ids in evaluation order - the marker's `rules=` half
    /// (sorted, so a re-run with the same rules matches regardless of
    /// the definition's reordering between runs).
    pub fn rule_tag(&self) -> String {
        let mut ids: Vec<&str> = self.fired.iter().map(|fired| fired.id.as_str()).collect();
        ids.sort_unstable();
        ids.join(",")
    }

    /// The comment's dedup marker (pitfall 3): the exact needle a
    /// stored comment must carry for the re-run to update it in place.
    pub fn marker(&self) -> String {
        format!(
            "<!-- {VERDICT_MARKER} sha={} rules={} -->",
            self.head,
            self.rule_tag()
        )
    }
}

// ---------------------------------------------------------------- evaluate

/// Evaluate `rules` against `diff` in the definition's rule order. Pure
/// over the data: a path rule reads each file's `path` (the renamed
/// name included, pitfall 5); a content rule reads the added/modified
/// lines of every file outside `exclude_paths`, skipping the comment
/// lines the rule asks to skip (pitfall 6); a size rule reads the diff
/// sums over the same non-excluded files.
pub fn evaluate(gate: &MergeGate, diff: &Diff) -> Verdict {
    let mut fired = Vec::new();
    for rule in &gate.rules {
        if let Some(hit) = evaluate_rule(rule, diff) {
            fired.push(hit);
        }
    }
    Verdict {
        warnings: glob_gap_warnings(gate),
        fired,
        head: diff.head.clone(),
        advisories: advisories(gate, diff),
    }
}

/// The added or changed files `personal_paths` names (issue #5159). A
/// deletion is the fix, so it says nothing.
fn advisories(gate: &MergeGate, diff: &Diff) -> Vec<String> {
    diff.files
        .iter()
        .filter(|file| !(file.status.starts_with('D') || file.added == 0 && file.removed > 0))
        .filter(|file| {
            gate.personal_paths
                .iter()
                .any(|glob| glob_match(glob, &file.path))
        })
        .map(|file| {
            format!(
                "{} is a personal agent file and should not be committed",
                file.path
            )
        })
        .collect()
}

/// One rule's evaluation: `Some` when it fired.
fn evaluate_rule(rule: &MergeGateRule, diff: &Diff) -> Option<Fired> {
    let mut hit = Fired {
        id: rule.id.clone(),
        reason: rule.reason.clone(),
        paths: Vec::new(),
        hits: Vec::new(),
        sizes: Vec::new(),
    };

    for file in &diff.files {
        if rule
            .path_globs
            .iter()
            .any(|glob| glob_match(glob, &file.path))
        {
            hit.paths.push(file.path.clone());
        }
        if !is_excluded(rule, &file.path)
            && rule
                .secret_paths
                .iter()
                .any(|glob| glob_match(glob, &file.path))
        {
            for (line_no, text) in &file.lines {
                for (name, token) in secret_tokens(text) {
                    hit.hits
                        .push((file.path.clone(), *line_no, secret_tag(name, token)));
                }
            }
        }
        if rule.content_patterns.is_empty() || is_excluded(rule, &file.path) {
            continue;
        }
        let skip_comments = rule.ignore_comments;
        for (line_no, text) in &file.lines {
            if skip_comments && is_comment_line(text, &file.path) {
                continue;
            }
            let lowered = text.to_lowercase();
            for pattern in &rule.content_patterns {
                if lowered.contains(&pattern.to_lowercase()) {
                    hit.hits
                        .push((file.path.clone(), *line_no, pattern.clone()));
                }
            }
        }
    }

    // The size matcher: the sums over the files a content or size rule
    // may see (the excludes still narrow; a path rule's sums are not
    // its matcher).
    let size_rule = rule.max_added.is_some() || rule.max_removed.is_some();
    if size_rule {
        let mut added: u64 = 0;
        let mut removed: u64 = 0;
        for file in &diff.files {
            if is_excluded(rule, &file.path) {
                continue;
            }
            added += file.added;
            removed += file.removed;
        }
        let over_added = rule.max_added.is_some_and(|max| added > max);
        let over_removed = rule.max_removed.is_some_and(|max| removed > max);
        if over_added || over_removed {
            hit.sizes.push((added, removed));
        }
    }

    if hit.paths.is_empty() && hit.hits.is_empty() && hit.sizes.is_empty() {
        return None;
    }
    Some(hit)
}

/// What a secret hit says in place of the value: the shape that matched
/// and a short one-way fingerprint, so two hits can be told apart.
fn secret_tag(name: &str, token: &str) -> String {
    let mut fingerprint = span_id("secret", token);
    fingerprint.truncate(12);
    format!("secret:{name} fingerprint:{fingerprint}")
}

/// Whether `path` is inside the rule's `exclude_paths`. A path rule's
/// excludes do not narrow the path matcher itself (the matcher is the
/// paths); they narrow the content/size scans of the same rule.
fn is_excluded(rule: &MergeGateRule, path: &str) -> bool {
    rule.exclude_paths.iter().any(|glob| glob_match(glob, path))
}

/// Whether one added line opens as a comment in the path's language:
/// the language-appropriate comment syntax (pitfall 6). Single-line
/// comment openers per extension, plus the block-comment starts and the
/// block-continuation lines the C-family and SQL spell. A line inside a
/// string literal that opens with the marker is a tolerated false
/// negative of the skip (the rule can turn the skip off), never a
/// missed match.
pub fn is_comment_line(text: &str, path: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    for syntax in comment_syntax(path) {
        if trimmed.starts_with(syntax) {
            return true;
        }
    }
    false
}

/// The comment prefixes of `path`'s language, from the extension's
/// vocabulary. Unknown extensions get no comment skipping - the matcher
/// reads every line (false-positive-free by construction).
fn comment_syntax(path: &str) -> Vec<&'static str> {
    let ext = path
        .rsplit('.')
        .next()
        .map(|ext| ext.to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "rs" | "c" | "h" | "cc" | "cpp" | "hpp" | "go" | "java" | "kt" | "swift" | "scala"
        | "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "proto" => vec!["//"],
        "py" | "rb" | "sh" | "bash" | "zsh" | "yml" | "yaml" | "toml" | "ini" | "cfg" | "conf"
        | "r" | "makefile" | "dockerfile" => vec!["#"],
        "sql" => vec!["--"],
        "lua" => vec!["--"],
        "html" | "htm" | "xml" | "svg" | "md" => vec!["<!--", "<!"],
        "css" | "scss" | "less" => vec!["/*"],
        _ => Vec::new(),
    }
}

// -------------------------------------------------------------- glob gaps

/// The known-sensitive paths the glob-gap check (pitfall 7) tests the
/// configured rules against: one representative file per sensitive kind
/// the CI workflows, the release and gate scripts, the factory
/// invariants, the SQL-migration tree and the merge-policy table. A
/// glob gap shows as a missing hit at one of these, never as a silent
/// pass: a rule set that names none of them warns.
const SENSITIVE_PROBES: [&str; 6] = [
    ".github/workflows/ci.yml",
    "scripts/ci.sh",
    "scripts/release.sh",
    "scripts/release_gate.sh",
    "factory/invariants.toml",
    "database/migrations/0001_init.sql",
];

/// The glob-gap warnings of a rule set (pitfall 7): each known-sensitive
/// probe no rule's `path_globs` matches, spelled as what it is and what
/// would catch it. `rules` from *every* configured rule must cover a
/// probe for the warning to stay quiet - the tripwire holds on the
/// union of its rules, so a coverage gap between rules is a real gap.
pub fn glob_gap_warnings(gate: &MergeGate) -> Vec<String> {
    if gate.rules.is_empty() {
        return Vec::new();
    }
    let mut warnings = Vec::new();
    for probe in SENSITIVE_PROBES {
        let covered = gate
            .rules
            .iter()
            .any(|rule| rule.path_globs.iter().any(|glob| glob_match(glob, probe)));
        if covered {
            continue;
        }
        let kind = match probe.split_once('/') {
            Some((".github", _)) => "the CI workflows",
            _ => match probe {
                "factory/invariants.toml" => "the frozen invariants",
                p if p.starts_with("scripts/") => "the gate and release scripts",
                p if p.starts_with("database/") => "the migration tree",
                _ => "the sensitive configuration",
            },
        };
        warnings.push(format!(
            "no merge-gate rule's path_globs covers {probe} ({kind}); a diff \
             touching it would pass the tripwire unchecked"
        ));
    }
    warnings
}

// ------------------------------------------------------- comment and labels

/// The gate verdict's comment body (pitfall 8): the marker first (the
/// dedup needle, invisible on GitHub), then the head, the mode's words
/// (`observe` = a rehearsal the operator must promote; `enforce` = the
/// hold), and every fired rule with its reason and its concrete hits.
/// Deterministic: the same verdict always spells the same body, so the
/// dedup update is a no-op write when nothing changed.
pub fn comment_body(verdict: &Verdict, mode: MergeGateMode) -> String {
    let mut body = String::new();
    body.push_str(&verdict.marker());
    body.push('\n');
    match mode {
        MergeGateMode::Enforce => {
            body.push_str("## 🔒 Merge gate: held\n");
        }
        MergeGateMode::Observe => {
            body.push_str("## 👁 Merge gate (observe mode): no hold applied\n");
        }
        MergeGateMode::Off => {
            // The gate never posts under `off`; the words sit here so
            // the caller's contract keeps its arms total.
            body.push_str("## Merge gate\n");
        }
    }
    body.push_str("The deterministic merge-gate tripwire evaluated `");
    body.push_str(if verdict.head.is_empty() {
        "(no head recorded)"
    } else {
        &verdict.head
    });
    body.push_str("`; it fired these rules:\n\n");
    for fired in &verdict.fired {
        body.push_str("- **");
        body.push_str(&fired.id);
        body.push_str("** - ");
        body.push_str(&fired.reason);
        if !fired.paths.is_empty() {
            body.push_str(" · paths: ");
            body.push_str(&fired.paths.join(", "));
        }
        for (path, line, pattern) in &fired.hits {
            body.push_str(&format!(" · `{path}:{line}` matches `{pattern}`"));
        }
        for (added, removed) in &fired.sizes {
            body.push_str(&format!(" · diff size: +{added}/-{removed}"));
        }
        body.push('\n');
    }
    body.push_str(
        "\n<!-- labels for this verdict ride this same comment: the gate's \
         label prefix keeps them auditable, and a re-run cleans the stale \
         ones before it adds the fresh (issue #235) -->\n",
    );
    for warning in verdict.warnings.iter().chain(&verdict.advisories) {
        body.push_str(&format!("\n> ⚠️ {warning}\n"));
    }
    body
}

/// The outcome labels one fired rule applies (pitfall 8's paired shape:
/// a label per rule, each with the comment above): the prefix plus the
/// rule id, lowercased and dash-normalized so the label stays a GitHub
/// label (`database` → `gate-database`, `SQL DROP` → `gate-sql-drop`).
pub fn rule_label(prefix: &str, rule_id: &str) -> String {
    let normalized: String = rule_id
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let normalized = normalized.trim_matches('-');
    format!("{prefix}{normalized}")
}

/// The gate's own label (`spiral:merge-gate v1` marker's label twin):
/// every label the prefix manages is the gate's on a re-run, and the
/// stale ones die before the fresh ones apply (pitfall 4). A stored
/// label belongs to this gate exactly when the prefix leads it, the
/// prefix is a real one (an empty prefix owns nothing - a definition
/// that lost its prefix must never start claiming every label), and
/// the bare prefix itself is never one.
pub fn is_gate_label(prefix: &str, label: &str) -> bool {
    !prefix.is_empty() && label.starts_with(prefix) && label != prefix
}

// ------------------------------------------------------------------- spans

/// The `merge_gate_evaluated` span (issue #235): one evaluation, its
/// mode, the fired rule ids and the head. The app's tripwire panel and
/// the audit trail read these.
pub fn evaluated_span(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
    verdict: &Verdict,
    mode: MergeGateMode,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("mode".into(), json!(mode_word(mode)));
    attrs.insert("sha".into(), json!(verdict.head));
    attrs.insert(
        "rules".into(),
        json!(verdict
            .fired
            .iter()
            .map(|fired| fired.id.clone())
            .collect::<Vec<_>>()),
    );
    attrs.insert("warnings".into(), json!(verdict.warnings));
    attrs.insert("advisories".into(), json!(verdict.advisories));
    // The scan's record (issue #5159): where, which shape, fingerprint.
    attrs.insert(
        "secrets".into(),
        json!(verdict
            .fired
            .iter()
            .flat_map(|fired| &fired.hits)
            .filter(|(_, _, what)| what.starts_with("secret:"))
            .map(|(path, line, what)| format!("{path}:{line} {what}"))
            .collect::<Vec<_>>()),
    );
    span_of(
        item,
        run,
        ts,
        factory_version,
        "merge_gate_evaluated",
        attrs,
    )
}

/// The `merge_gate_held` span (issue #235): a `enforce`-mode verdict's
/// hold - the deterministic facts the judge must never override, the
/// merge fold reads before it records a `pr_merged` fact.
pub fn held_span(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
    verdict: &Verdict,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("sha".into(), json!(verdict.head));
    attrs.insert(
        "rules".into(),
        json!(verdict
            .fired
            .iter()
            .map(|fired| fired.id.clone())
            .collect::<Vec<_>>()),
    );
    span_of(item, run, ts, factory_version, "merge_gate_held", attrs)
}

/// The `merge_gate_observed` span (issue #235): an `observe`-mode
/// verdict's log - what the gate would have caught, recorded so the
/// operator's promotion to `enforce` reads it (observe's UI surface is
/// the span source).
pub fn observed_span(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
    verdict: &Verdict,
) -> Span {
    let mut attrs = Map::new();
    attrs.insert("sha".into(), json!(verdict.head));
    attrs.insert(
        "rules".into(),
        json!(verdict
            .fired
            .iter()
            .map(|fired| fired.id.clone())
            .collect::<Vec<_>>()),
    );
    span_of(item, run, ts, factory_version, "merge_gate_observed", attrs)
}

/// Whether a span is the tripwire's at all - the ingest fold's and the
/// app's filter.
pub fn is_gate_span(span: &Span) -> bool {
    span.kind.starts_with("merge_gate_")
}

/// Whether the spans carry a standing hold on `sha` (issue #235 pitfall
/// 2): the ingest fold's merge verdict and the decide pass read this -
/// a hold is exactly one `merge_gate_held` span naming the head, and
/// the hold stands until a newer head arrives (sha-keyed).
pub fn held_for_sha(spans: &[Span], sha: &str) -> bool {
    spans.iter().any(|span| {
        span.kind == "merge_gate_held"
            && span.attrs.get("sha").and_then(|v| v.as_str()) == Some(sha)
    })
}

/// The ladder's words.
pub fn mode_word(mode: MergeGateMode) -> &'static str {
    match mode {
        MergeGateMode::Off => "off",
        MergeGateMode::Observe => "observe",
        MergeGateMode::Enforce => "enforce",
    }
}

/// One tripwire span: the shared shape (verify stage, `spiral` source).
fn span_of(
    item: Option<ItemRef>,
    run: Option<u64>,
    ts: &str,
    factory_version: &str,
    kind: &str,
    attrs: Map<String, serde_json::Value>,
) -> Span {
    Span::new(
        span_id(
            "gate",
            &format!(
                "{kind}:{}",
                attrs.get("sha").and_then(|v| v.as_str()).unwrap_or("")
            ),
        ),
        ts.to_string(),
        item,
        run,
        Stage::Verify,
        kind.to_string(),
        "spiral",
        factory_version,
        attrs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::MergeGateMode;

    /// A rule with the given matchers; every field the definition may
    /// omit stays at its default (`ignore_comments = true`).
    fn rule(id: &str, fields: impl FnOnce(&mut MergeGateRule)) -> MergeGateRule {
        let mut rule = MergeGateRule {
            id: id.to_string(),
            reason: format!("the {id} reason"),
            path_globs: Vec::new(),
            content_patterns: Vec::new(),
            secret_paths: Vec::new(),
            max_added: None,
            max_removed: None,
            exclude_paths: Vec::new(),
            ignore_comments: true,
        };
        fields(&mut rule);
        rule
    }

    /// A gate with just these rules, the default prefix.
    fn gate(rules: Vec<MergeGateRule>) -> MergeGate {
        MergeGate {
            mode: MergeGateMode::Observe,
            rules,
            personal_paths: Vec::new(),
            label_prefix: Some("gate-".to_string()),
        }
    }

    /// One changed file with the given shape.
    fn file(path: &str, status: &str, added: u64, removed: u64, lines: Vec<&str>) -> DiffFile {
        DiffFile {
            status: status.to_string(),
            old_path: path.to_string(),
            path: path.to_string(),
            added,
            removed,
            lines: lines
                .into_iter()
                .enumerate()
                .map(|(i, text)| ((i + 1) as u64, text.to_string()))
                .collect(),
        }
    }

    // ------------------------------------------------------- secrets (#5159)

    /// Fake, shaped like a provider key.
    const PLANTED: &str = "sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6";

    fn config_gate() -> MergeGate {
        let mut g = gate(vec![rule("config-secrets", |r| {
            r.secret_paths = vec![
                "**/AGENTS.md".to_string(),
                ".mcp.json".to_string(),
                "**/.claude/settings.local.json".to_string(),
            ];
        })]);
        g.mode = MergeGateMode::Enforce;
        g.personal_paths = vec!["**/.claude/settings.local.json".to_string()];
        g
    }

    #[test]
    fn a_key_in_a_config_file_fires_and_no_output_repeats_it() {
        let line = format!("# token: {PLANTED}");
        for path in [
            "AGENTS.md",
            "tools/AGENTS.md",
            ".mcp.json",
            ".claude/settings.local.json",
        ] {
            let diff = Diff {
                files: vec![file(path, "M", 1, 0, vec![&line])],
                head: "abc".to_string(),
            };
            let verdict = evaluate(&config_gate(), &diff);
            assert_eq!(verdict.fired.len(), 1, "{path}");
            assert!(
                verdict.fired[0].hits[0].2.starts_with("secret:openai "),
                "{path}"
            );
            let span = evaluated_span(None, None, "t", "v", &verdict, MergeGateMode::Enforce);
            let held = held_span(None, None, "t", "v", &verdict);
            for out in [
                format!("{verdict:?}"),
                comment_body(&verdict, MergeGateMode::Enforce),
                format!("{:?}{:?}", span.attrs, held.attrs),
            ] {
                assert!(!out.contains(PLANTED), "{path}: the value leaked");
            }
            assert!(format!("{:?}", span.attrs).contains("fingerprint:"));
        }
    }

    #[test]
    fn a_personal_file_without_a_key_is_an_advisory_not_a_finding() {
        let diff = Diff {
            files: vec![file(
                ".claude/settings.local.json",
                "A",
                1,
                0,
                vec!["{\"theme\": \"dark\"}"],
            )],
            head: "abc".to_string(),
        };
        let verdict = evaluate(&config_gate(), &diff);
        assert!(!verdict.held(), "an advisory never holds");
        assert_eq!(verdict.advisories.len(), 1);

        let deleted = Diff {
            files: vec![file(".claude/settings.local.json", "D", 0, 1, vec![])],
            head: "abc".to_string(),
        };
        assert!(evaluate(&config_gate(), &deleted).advisories.is_empty());
    }

    // ------------------------------------------------------- diff input

    /// `-z --name-status`: single-path rows (`X\0path\0`), rename rows
    /// (`X\0old\0new\0` with X in R…/C…), and the trailing NUL that ends
    /// the stream.
    #[test]
    fn name_status_reads_plain_and_rename_rows() {
        let rows = parse_name_status("M\0a.rs\0A\0b.rs\0R100\0old.rs\0new.rs\0C75\0c.txt\0d.txt\0");
        assert_eq!(
            rows,
            vec![
                ("M".to_string(), "a.rs".to_string(), "a.rs".to_string()),
                ("A".to_string(), "b.rs".to_string(), "b.rs".to_string()),
                (
                    "R100".to_string(),
                    "old.rs".to_string(),
                    "new.rs".to_string()
                ),
                ("C75".to_string(), "c.txt".to_string(), "d.txt".to_string()),
            ]
        );
    }

    /// Names with non-ASCII bytes ride through exact (`-z` never
    /// quotes) - the lossless read the executor's `gh pr diff` cannot
    /// match.
    #[test]
    fn name_status_reads_non_ascii_names_exact() {
        let rows = parse_name_status("A\0设计/文件.md\0");
        assert_eq!(rows[0].1, "设计/文件.md");
        assert_eq!(rows[0].2, "设计/文件.md");
    }

    /// The unified parse: hunk headers set the new-side line numbers,
    /// `+` lines land, `-` lines only count, context advances.
    #[test]
    fn unified_reads_hunks_with_line_numbers() {
        let text = r#"diff --git a/app.rs b/app.rs
index 111..222 100644
--- a/app.rs
+++ b/app.rs
@@ -1,3 +1,4 @@
 context
-removed line
+added line
+second added
 more context
"#;
        let files = parse_unified(text);
        assert_eq!(files.len(), 1);
        let file = &files[0];
        assert_eq!(file.path, "app.rs");
        assert_eq!(file.added, 2);
        assert_eq!(file.removed, 1);
        assert_eq!(
            file.lines,
            vec![
                (2, "added line".to_string()),
                (3, "second added".to_string())
            ]
        );
    }

    /// The rename headers carry the moved names in the text form (the
    /// `-z` form's twin), and the glob matcher sees the **new** name.
    #[test]
    fn unified_reads_rename_headers() {
        let text = r#"diff --git a/scripts/old.sh b/scripts/release.sh
similarity index 90%
rename from scripts/old.sh
rename to scripts/release.sh
--- a/scripts/old.sh
+++ b/scripts/release.sh
@@ -1 +1 @@
-echo old
+echo new
"#;
        let files = parse_unified(text);
        assert_eq!(files[0].old_path, "scripts/old.sh");
        assert_eq!(files[0].path, "scripts/release.sh");
        assert_eq!(files[0].added, 1);
        assert_eq!(files[0].removed, 1);
    }

    /// A quoted non-ASCII name in the text form (gh's spelling) is
    /// stripped of the quotes.
    #[test]
    fn unified_strips_quoted_names() {
        let text = r#"diff --git "a/\346\227\245.md" "b/\346\227\245.md"
--- "a/\346\227\245.md"
+++ "b/\346\227\245.md"
@@ -1 +1 @@
+content
"#;
        let files = parse_unified(text);
        assert_eq!(files[0].path, "\\346\\227\\245.md");
    }

    /// `gh pr diff`-only text (no name-status rows) still leaves one
    /// file in - the headless merge keeps both sides' files.
    #[test]
    fn files_without_name_status_rows_still_enter() {
        let diff = diff_from_files(&[], "diff --git a/only.rs b/only.rs\n");
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].path, "only.rs");
    }

    /// A name-status rename and its unified content merge onto the one
    /// file row keyed by the **new** path (pitfall 5's data side).
    #[test]
    fn rename_content_lands_on_the_new_path() {
        let diff = diff_from_files(
            &parse_name_status("R100\0scripts/old.sh\0scripts/release.sh\0"),
            "diff --git a/scripts/old.sh b/scripts/release.sh\n\
             rename from scripts/old.sh\n\
             rename to scripts/release.sh\n\
             --- a/scripts/old.sh\n\
             +++ b/scripts/release.sh\n\
             @@ -1 +1 @@\n\
             +echo release\n",
        );
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].status, "R100");
        assert_eq!(diff.files[0].path, "scripts/release.sh");
        assert_eq!(diff.files[0].added, 1);
    }

    // -------------------------------------------------------- evaluate

    /// A path rule fires exactly on the renamed path - the old name is
    /// gone (pitfall 5).
    #[test]
    fn a_path_rule_reads_the_renamed_path() {
        let g = gate(vec![rule("frozen-paths", |r| {
            r.path_globs = vec!["scripts/*.sh".to_string()];
        })]);
        let diff = diff_from_files(
            &parse_name_status("R100\0scripts/setup.sh\0scripts/ci.sh\0"),
            "",
        );
        let verdict = evaluate(&g, &diff);
        assert!(verdict.held());
        assert_eq!(verdict.fired[0].paths, vec!["scripts/ci.sh"]);
    }

    /// Two moved names in one rename (old in, new out of the glob):
    /// only the new name's membership decides - the rule reads `path`.
    #[test]
    fn a_move_out_of_the_globs_unfires_the_path_rule() {
        let g = gate(vec![rule("frozen-paths", |r| {
            r.path_globs = vec!["scripts/ci.sh".to_string()];
        })]);
        let diff = diff_from_files(&parse_name_status("R100\0scripts/ci.sh\0lib/ci.sh\0"), "");
        assert!(!evaluate(&g, &diff).held());
    }

    /// Content patterns match case-insensitively, on added lines only
    /// (never `-` lines), with comment lines skipped (pitfall 6) - and
    /// `ignore_comments = false` matches the comment too.
    #[test]
    fn content_patterns_scan_added_non_comment_lines() {
        let mut strict = rule("ci-surface", |r| {
            r.path_globs = vec![".github/workflows/*".to_string()];
            r.content_patterns = vec!["secrets.".to_string()];
        });
        strict.ignore_comments = false;
        let g = gate(vec![
            strict,
            rule("ci-quiet", |r| {
                r.path_globs = vec![".github/workflows/*".to_string()];
                r.content_patterns = vec!["secrets.".to_string()];
            }),
        ]);
        let text = r#"diff --git a/.github/workflows/ci.yml b/.github/workflows/ci.yml
--- a/.github/workflows/ci.yml
+++ b/.github/workflows/ci.yml
@@ -1,4 +1,5 @@
 env:
-SECRET_ENV: ${secrets.OLD}
+# comment mentions secrets.ROTWHEEL
+    token: ${{ secrets.NEW }}
+plain text here
"#;
        let verdict = evaluate(
            &g,
            &diff_from_files(&parse_name_status("M\0.github/workflows/ci.yml\0"), text),
        );
        assert!(verdict.held());
        // `ci-quiet` (default ignore_comments) skips the `#`-comment
        // line: one hit, the token line.
        let quiet = verdict.fired.iter().find(|f| f.id == "ci-quiet").unwrap();
        assert_eq!(
            quiet.hits,
            vec![(
                ".github/workflows/ci.yml".to_string(),
                3,
                "secrets.".to_string()
            )]
        );
        // `ci-surface` reads the comment too: the added comment line hit.
        let strict = verdict.fired.iter().find(|f| f.id == "ci-surface").unwrap();
        assert!(strict.hits.len() >= 2);
    }

    /// The excludes narrow a content rule's scan: a hit inside the
    /// excluded tree never lands, files outside still do.
    #[test]
    fn exclude_paths_narrow_the_content_scan() {
        let g = gate(vec![rule("todo-scan", |r| {
            r.content_patterns = vec!["todo".to_string()];
            r.exclude_paths = vec!["rust/crates/*/tests/**".to_string()];
        })]);
        let text = r#"diff --git a/rust/crates/w/tests/x.rs b/rust/crates/w/tests/x.rs
+++ b/rust/crates/w/tests/x.rs
@@ -1 +1 @@
+// todo someday
diff --git a/lib/mod.rs b/lib/mod.rs
+++ b/lib/mod.rs
@@ -1 +1 @@
+let work = "todo item";
"#;
        let verdict = evaluate(
            &g,
            &diff_from_files(
                &parse_name_status("A\0rust/crates/w/tests/x.rs\0A\0lib/mod.rs\0"),
                text,
            ),
        );
        assert_eq!(verdict.fired.len(), 1);
        // Only the unexcluded file's line lands; the test tree never
        // reaches the matcher.
        assert_eq!(
            verdict.fired[0].hits,
            vec![("lib/mod.rs".to_string(), 1, "todo".to_string())]
        );
    }
    /// The size rule fires over the threshold and stays quiet at
    /// equality - the threshold is inclusive-quiet ("the largest number
    /// the diff may carry").
    #[test]
    fn size_rules_fire_over_not_at_the_threshold() {
        let g = gate(vec![rule("cap", |r| {
            r.max_added = Some(2);
            r.max_removed = Some(1);
        })]);
        let diff = Diff {
            files: vec![file("a.rs", "M", 2, 1, vec!["one", "two"])],
            head: String::new(),
        };
        let verdict = evaluate(&g, &diff);
        // Both sums sit exactly at their limits: quiet.
        assert!(!verdict.held());

        let bigger = Diff {
            files: vec![file("a.rs", "M", 3, 0, vec!["one", "two", "three"])],
            head: String::new(),
        };
        let verdict = evaluate(&g, &bigger);
        assert_eq!(verdict.fired.len(), 1);
        assert_eq!(verdict.fired[0].sizes, vec![(3, 0)]);
    }

    /// A verdict carries the head, its warnings, and the word forms.
    #[test]
    fn the_verdict_keys_to_the_head_and_carries_warnings() {
        let mut diff = diff_from_files(&parse_name_status("A\0scripts/release.sh\0"), "");
        diff.head = "deadbeef".to_string();
        let g = gate(vec![rule("frozen-paths", |r| {
            r.path_globs = vec!["scripts/release.sh".to_string()];
        })]);
        let verdict = evaluate(&g, &diff);
        assert_eq!(verdict.head, "deadbeef");
        // The frozen-paths glob covers three probes; the others warn.
        assert!(verdict
            .warnings
            .iter()
            .any(|w| w.contains(".github/workflows/ci.yml")));
        assert_eq!(
            verdict.marker(),
            "<!-- spiral:merge-gate v1 sha=deadbeef rules=frozen-paths -->"
        );
        assert_eq!(mode_word(MergeGateMode::Observe), "observe");
        assert_eq!(mode_word(MergeGateMode::Enforce), "enforce");
        assert_eq!(mode_word(MergeGateMode::Off), "off");
    }

    /// `rule_tag` sorts the fired ids, so the marker survives the
    /// definition's reordering between runs (pitfall 3's stability).
    #[test]
    fn the_rule_tag_is_sorted() {
        let verdict = verdict_of(&["zeta", "alpha"]);
        assert_eq!(verdict.rule_tag(), "alpha,zeta");
    }

    fn verdict_of(ids: &[&str]) -> Verdict {
        Verdict {
            fired: ids
                .iter()
                .map(|id| Fired {
                    id: (*id).to_string(),
                    reason: String::new(),
                    paths: Vec::new(),
                    hits: Vec::new(),
                    sizes: Vec::new(),
                })
                .collect(),
            warnings: Vec::new(),
            advisories: Vec::new(),
            head: "h".to_string(),
        }
    }

    // ------------------------------------------------------ glob gaps

    /// An empty rule set warns nothing (nothing configured, nothing
    /// promised); the shipped shape's rules cover every probe.
    #[test]
    fn the_gap_warnings_track_the_rule_coverage() {
        assert!(glob_gap_warnings(&gate(Vec::new())).is_empty());
        let mut gap = MergeGate {
            personal_paths: Vec::new(),
            mode: MergeGateMode::Observe,
            rules: vec![rule("narrow", |r| {
                r.path_globs = vec!["docs/**".to_string()];
            })],
            label_prefix: None,
        };
        let warnings = glob_gap_warnings(&gap);
        assert!(warnings.iter().any(|w| w.contains("scripts/ci.sh")));
        assert!(warnings
            .iter()
            .any(|w| w.contains("database/migrations/0001_init.sql")));
        // Covering the probes silences the warnings - any rule's globs
        // count (the union is the tripwire).
        gap.rules.push(rule("workflows", |r| {
            r.path_globs = vec![".github/workflows/**".to_string()];
        }));
        gap.rules.push(rule("scripts", |r| {
            r.path_globs = vec![
                "scripts/**".to_string(),
                "factory/invariants.toml".to_string(),
                "database/**".to_string(),
            ];
        }));
        assert!(glob_gap_warnings(&gap).is_empty());
    }

    // ----------------------------------------------- comment and labels

    /// The comment body: the marker on the first line, the mode's words,
    /// every fired rule with its reason and its hits, the warnings at
    /// the foot - and deterministic (the same verdict, the same body).
    #[test]
    fn the_comment_bodies_are_deterministic_and_named() {
        let mut fired = fired_of("workflow-content");
        fired.paths = vec![".github/workflows/ci.yml".to_string()];
        fired.hits = vec![(
            ".github/workflows/ci.yml".to_string(),
            7,
            "secrets.".to_string(),
        )];
        fired.sizes = vec![(500, 3)];
        let verdict = Verdict {
            fired: vec![fired],
            warnings: vec!["a gap".to_string()],
            advisories: Vec::new(),
            head: "abc".to_string(),
        };
        let body = comment_body(&verdict, MergeGateMode::Observe);
        assert!(body.starts_with("<!-- spiral:merge-gate v1 sha=abc rules=workflow-content -->\n"));
        assert!(body.contains("## 👁 Merge gate (observe mode): no hold applied"));
        assert!(body.contains("**workflow-content** - the workflow-content reason"));
        assert!(body.contains("paths: .github/workflows/ci.yml"));
        assert!(body.contains("`.github/workflows/ci.yml:7` matches `secrets.`"));
        assert!(body.contains("diff size: +500/-3"));
        assert!(body.contains("> ⚠️ a gap"));
        let enforced = comment_body(&verdict, MergeGateMode::Enforce);
        assert!(enforced.contains("## 🔒 Merge gate: held"));
        // Determinism: the same verdict always spells the same body -
        // the dedup update is a no-op write when nothing changed.
        assert_eq!(body, comment_body(&verdict, MergeGateMode::Observe));
    }

    fn fired_of(id: &str) -> Fired {
        Fired {
            id: id.to_string(),
            reason: format!("the {id} reason"),
            paths: Vec::new(),
            hits: Vec::new(),
            sizes: Vec::new(),
        }
    }

    /// Labels: the prefix plus the lowercased, dash-normalized id; only
    /// prefix members are the gate's, and the bare prefix itself is
    /// never one.
    #[test]
    fn labels_are_normalized_and_prefix_scoped() {
        assert_eq!(rule_label("gate-", "Frozen Paths"), "gate-frozen-paths");
        assert_eq!(rule_label("gate-", "SQL DROP"), "gate-sql-drop");
        assert!(is_gate_label("gate-", "gate-x"));
        assert!(!is_gate_label("gate-", "operator-approved"));
        assert!(!is_gate_label("gate-", "gate-"));
        assert!(!is_gate_label("", "anything"));
    }

    // ----------------------------------------------------------- spans

    /// The spans: kinds, the evaluated one carries mode + rules + sha,
    /// the hold and the observation carry sha + rules; `held_for_sha`
    /// matches exactly one head (pitfall 2, sha-keyed - no grace
    /// window, the hold dies with a newer head).
    #[test]
    fn the_spans_carry_the_verdict_and_hold_per_head() {
        let verdict = Verdict {
            fired: vec![fired_of("frozen-paths")],
            warnings: vec!["gap".to_string()],
            advisories: Vec::new(),
            head: "cafe12".to_string(),
        };
        let evaluated = evaluated_span(None, Some(3), "ts", "v1", &verdict, MergeGateMode::Observe);
        assert_eq!(evaluated.kind, "merge_gate_evaluated");
        assert_eq!(
            evaluated.attrs.get("mode").and_then(|v| v.as_str()),
            Some("observe")
        );
        assert!(is_gate_span(&evaluated));

        let hold = held_span(None, Some(3), "ts", "v1", &verdict);
        let observe = observed_span(None, None, "ts", "v1", &verdict);
        assert_eq!(hold.kind, "merge_gate_held");
        assert_eq!(observe.kind, "merge_gate_observed");
        assert_eq!(hold.stage, Stage::Verify);

        let spans = vec![hold.clone(), observe];
        assert!(held_for_sha(&spans, "cafe12"));
        assert!(!held_for_sha(&spans, "beef42"));
        // The observation alone never holds; a different sha's hold
        // never answers for this one.
        assert!(!held_for_sha(&[observe_span_of("beef42")], "cafe12"));
        // The hold reads only `merge_gate_held` spans, never any other
        // kind that happens to carry the same attrs shape.
        assert!(!held_for_sha(std::slice::from_ref(&evaluated), "cafe12"));
    }

    fn observe_span_of(sha: &str) -> Span {
        observed_span(
            None,
            None,
            "ts",
            "v1",
            &Verdict {
                fired: vec![fired_of("frozen-paths")],
                warnings: Vec::new(),
                advisories: Vec::new(),
                head: sha.to_string(),
            },
        )
    }

    // ------------------------------------------------------- schema side

    /// The definition's shape refuses unknown fields (`deny_unknown_fields`)
    /// and accepts the shipped keyword-literal spelling exactly.
    #[test]
    fn the_table_parses_strictly() {
        let ok = toml::from_str::<MergeGate>(
            "mode = \"observe\"\n\
             label_prefix = \"gate-\"\n\
             [[rules]]\n\
             id = \"a\"\n\
             reason = \"why\"\n\
             path_globs = [\"x/**\"]\n\
             max_added = 40\n\
             ignore_comments = false\n",
        )
        .unwrap();
        assert_eq!(ok.rules.len(), 1);
        assert_eq!(ok.rules[0].max_added, Some(40));
        assert!(!ok.rules[0].ignore_comments);
        assert!(toml::from_str::<MergeGate>(
            "mode = \"observe\"\n\
             silent_override = true\n"
        )
        .is_err());
    }
}
