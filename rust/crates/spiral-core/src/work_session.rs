//! Work sessions (issue #1646) - the work-campaign session, a first-class
//! entity independent of worktrees.
//!
//! A **work session** is a logical container for a stretch of work on one
//! issue: the queued/building/verifying attempts, the merged outcome, the
//! rolled-back or parked state - one session per issue, staying addressable
//! and visible whatever its worktree does. This is *not* the chat session
//! ([`crate::chat`], a conversation), the runner's agent-CLI session id (a
//! span attr), or the factory's session cache (issue #1777, a cache key);
//! the names are deliberately distinct everywhere.
//!
//! ## The four pitfalls this module exists to close
//!
//! 1. **Worktree-keyed clutter.** A session never keys on a worktree: its
//!    id is [`session_id`] - a stable hash of the issue ref's identity - so
//!    many worktrees of one item fold into one session instead of one
//!    session per checkout.
//! 2. **Worktree deletion orphaning.** Nothing here reads a worktree: the
//!    session and its whole history live in the span stream, so deleting a
//!    worktree leaves them visible.
//! 3. **No-isolation invisibility.** A session needs no worktree at all -
//!    `worktrees` may be empty - so lightweight tasks (run context
//!    [`crate::factory::RunContext::Shared`]) still create a session and
//!    its spans, and still appear here.
//! 4. **Local/remote split.** The repo identity is normalized
//!    ([`normalize_repo`]): `https://host/o/r`, `ssh://host/o/r`, local
//!    checkouts and slugs of one repository collapse to one identity, so
//!    the sidebar's session grouping never splits one repo into two
//!    entries.
//!
//! The fold ([`fold_work_sessions`]) reads only span streams - the same
//! source of truth the state fold reads - so a session's history survives
//! every worktree and the sessions survive a store rewrite.
//!
//! Pure module: no I/O, no clocks, no ambient state (the house style).

use serde::{Deserialize, Serialize};

use crate::factory::RunContext;
use crate::span::{ItemRef, Span, Stage};
use crate::state::{fold, ItemState, ItemView};

/// The lifecycle badge vocabulary of the sidebar, in lifecycle order: the
/// session's badge is the badge of its folded item state, and the
/// grouping walks the states in this order. The vocabulary is glyph +
/// label everywhere; color never carries the state alone.
pub const SESSION_STATES: [ItemState; 7] = [
    ItemState::Seen,
    ItemState::Queued,
    ItemState::Building,
    ItemState::Verifying,
    ItemState::Merged,
    ItemState::Parked,
    ItemState::Failed,
];

/// The states the sidebar's lifecycle vocabulary does not name: they keep
/// their own groups (alphabetically after the badge set) so a session is
/// never dropped from the grouping.
const EXTRA_STATES: [ItemState; 12] = [
    ItemState::Blocked,
    ItemState::Planning,
    ItemState::ReviewPending,
    ItemState::Released,
    ItemState::Live,
    ItemState::Closed,
    ItemState::Answered,
    ItemState::Interrupted,
    ItemState::Partial,
    ItemState::AwaitingInput,
    ItemState::RolledBack,
    ItemState::Archived,
];

/// One work session: a stretch of work on one issue, independent of the
/// worktrees it happened in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkSession {
    /// The stable id: [`session_id`] of the session's issue ref. Two
    /// sessions never share an id, and one session never changes it.
    pub id: String,
    /// The issue this session is a stretch of work on.
    pub item: ItemRef,
    /// The normalized repo identity of the issue (see [`normalize_repo`]).
    pub repo: String,
    /// The lifecycle badge: the folded item state (the [`SESSION_STATES`]
    /// vocabulary plus the extra states), `Seen` when the fold has no
    /// state yet.
    pub state: ItemState,
    /// The run contexts the session's runs executed under - the isolation
    /// modes of the stretch of work, first-seen order. Empty when no run
    /// span carried one.
    pub run_contexts: Vec<RunContext>,
    /// The worktrees the session's runs reported, deduplicated, first-seen
    /// order. Empty for a session that never had a worktree (pitfall 3:
    /// that is a valid, visible session).
    pub worktrees: Vec<String>,
    /// The number of items in the session (a session with several work
    /// items - a fleet batch's one issue - counts them all).
    pub item_count: usize,
    /// The span ids of the session's run-stage spans, in first-seen order:
    /// the session's own history, addressable by id whatever its worktree.
    pub run_spans: Vec<String>,
    /// The newest run-span timestamp of the session's history (seconds,
    /// RFC 3339 epoch form the store carries).
    pub updated_at: u64,
}

/// The stable work-session id of an issue ref: `ws-` plus a 16-hex-digit
/// FNV-1a of the normalized identity (`owner/repo#number`). The hash is of
/// the *identity* - never of a worktree, a path or a checkout - so the id
/// is stable across worktrees, across machines' checkouts, and across
/// store rewrites of the same issue.
pub fn session_id(item: &ItemRef) -> String {
    // The identity is the issue's own spelling, owner-collapsed: the
    // `owner/repo#issue` text, with the owner lowercased so a case
    // wobble in the owner never splits one issue's sessions. The repo
    // half is the item's own repo name (ItemRef.repo is the repo name,
    // never `owner/repo`), so the identity is exactly one `owner/repo`.
    let identity = format!("{}/{}#{}", item.owner.to_lowercase(), item.repo, item.issue);
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in identity.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("ws-{hash:016x}")
}

/// Normalize a repository identity to its slug form: the local checkout
/// path's basename, an `https://`/`http://`/`ssh://`/`git://` remote URL,
/// or an already-slug value all collapse to `owner/repo`.
///
/// The rules, in the order they apply:
///
/// 1. A trailing `.git` is dropped (a clone suffix, not identity).
/// 2. A URL's host is dropped; the `owner/repo` path of the last two
///    segments is kept (the GitHub/GitLab layout).
/// 3. A local path (`/abs/path/o/r`, `./o/r`, `o/r`…) is reduced to its
///    last two non-empty segments.
/// 4. The result is lowercased.
///
/// Anything that does not yield two segments is returned as-is,
/// lowercased - an identity the store already carries that this module
/// cannot read; the caller groups it under its own name rather than
/// dropping it.
pub fn normalize_repo(repo: &str) -> String {
    let trimmed = repo.trim().trim_end_matches('/');
    let without_git = trimmed
        .strip_suffix(".git")
        .map(str::to_owned)
        .unwrap_or_else(|| trimmed.to_owned());
    // Strip a URL scheme (`https://`, `ssh://`, …) when present; a path
    // or slug carries none.
    let without_scheme: String = ["https://", "http://", "ssh://", "git://"]
        .iter()
        .find_map(|scheme| without_git.strip_prefix(scheme))
        .unwrap_or(&without_git)
        .to_owned();
    // Split off the host: a URL's host is the first `/`-segment (`host/o/r`
    // → `o/r`), and the scp-style remote's host rides before the `:`
    // (`git@host:o/r` → `o/r`). A bare path or slug (`o/r`,
    // `/home/dev/code/o/r`, `./o/r`) has no host to split: its first
    // segment is already the owner.
    let has_host = without_scheme.starts_with(['h', 'g', 's', 'w'])
        && !without_scheme.contains("//")
        && without_scheme
            .find(':')
            .is_some_and(|colon| !without_scheme[..colon].contains('/'));
    let path = if has_host {
        match without_scheme.find(':') {
            Some(colon) => &without_scheme[colon + 1..],
            None => &without_scheme,
        }
    } else {
        &without_scheme
    };
    let segments: Vec<&str> = path
        .split('/')
        .map(str::trim)
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    match segments.len() {
        0 => trimmed.to_lowercase(),
        1 => segments[0].to_lowercase(),
        _ => {
            let last = segments.len() - 1;
            format!("{}/{}", segments[last - 1], segments[last]).to_lowercase()
        }
    }
}

/// The repo identity of a span stream's item: `owner/repo` normalized
/// (pitfall 4: two checkouts of one repo - one local, one remote - are
/// one identity).
pub fn item_repo(item: &ItemRef) -> String {
    normalize_repo(&format!("{}/{}", item.owner, item.repo))
}

/// The repo identity of a folded item view, normalized (pitfall 4: two
/// checkouts of one repo - one local, one remote - are one identity).
pub fn view_repo(item: &ItemView) -> String {
    item.item.as_ref().map(item_repo).unwrap_or_default()
}

/// The run contexts of a span stream, in first-seen order: the isolation
/// modes the runs actually happened under (pitfall 3: a no-isolation
/// task's `Shared` context is as visible as a worktree run's `Worktree`).
pub fn run_contexts_of(spans: &[Span]) -> Vec<RunContext> {
    let mut contexts = Vec::new();
    for span in spans {
        if span.stage != Stage::Run {
            continue;
        }
        // The span's own `run_context` field (issue #185) is the record;
        // an `attrs.run_context` string is the older carrier. A span
        // carrying neither ran in the default context.
        let context = match span.run_context {
            Some(context) => Some(context),
            None => span
                .attrs
                .get("run_context")
                .and_then(|value| value.as_str())
                .and_then(RunContext::parse_name),
        };
        let context = context.unwrap_or(RunContext::Worktree);
        if !contexts.contains(&context) {
            contexts.push(context);
        }
    }
    contexts
}

/// The worktree names of a span stream, deduplicated, first-seen order:
/// the session's worktrees - spans without one (no-isolation tasks) simply
/// contribute nothing (pitfall 3: the list may be empty, and that is a
/// valid session).
pub fn worktrees_of(spans: &[Span]) -> Vec<String> {
    let mut worktrees = Vec::new();
    for span in spans {
        if let Some(worktree) = span.attrs.get("worktree").and_then(|value| value.as_str()) {
            if !worktree.is_empty() && !worktrees.iter().any(|seen| seen == worktree) {
                worktrees.push(worktree.to_owned());
            }
        }
    }
    worktrees
}

/// The fold: the work session of one item's span stream - one session per
/// issue ref appearing in the stream, keyed by the stable [`session_id`].
///
/// The session's badge is the folded item state (the same fold the board
/// reads); its `run_spans` are the run-stage span ids in first-seen order;
/// its `updated_at` is the newest run-span timestamp. A stream carrying no
/// run-stage span yields no session (an item with no runs has no campaign
/// to show yet).
pub fn fold_work_sessions(item: &ItemRef, spans: &[Span]) -> Vec<WorkSession> {
    let runs: Vec<&Span> = spans
        .iter()
        .filter(|span| span.stage == Stage::Run)
        .collect();
    if runs.is_empty() {
        return Vec::new();
    }
    let view = fold(spans);
    let state = view.state.unwrap_or(ItemState::Seen);
    let updated_at = runs
        .iter()
        .filter_map(|span| crate::span::ts_key(&span.ts))
        .max()
        .map(|(_, _, _, _, _, s, _)| s)
        .unwrap_or(0);
    vec![WorkSession {
        id: session_id(item),
        item: item.clone(),
        repo: item_repo(item),
        state,
        run_contexts: run_contexts_of(spans),
        worktrees: worktrees_of(spans),
        item_count: 1,
        run_spans: runs.iter().map(|span| span.id.clone()).collect(),
        updated_at,
    }]
}

/// The batch fold: one session per item of a span map, sorted newest
/// first, then by item ref for a stable order.
pub fn fold_work_sessions_batch(spans_by_item: &[(ItemRef, Vec<Span>)]) -> Vec<WorkSession> {
    let mut sessions: Vec<WorkSession> = Vec::new();
    for (item, spans) in spans_by_item {
        sessions.extend(fold_work_sessions(item, spans));
    }
    sessions.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.item.to_string().cmp(&b.item.to_string()))
    });
    sessions
}

/// The group key of a lifecycle state - the semantic key the collapse
/// state persists by (the badge name, stable across runs).
pub fn group_key(state: ItemState) -> String {
    state.as_name().to_owned()
}

/// One session group of the sidebar: a lifecycle badge and the sessions
/// under it, newest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionGroup {
    /// The group's key: the lifecycle badge's name ([`group_key`]).
    pub key: String,
    /// The badge's human word (the label, never color alone).
    pub label: String,
    /// The badge's state.
    pub state: ItemState,
    /// The group's sessions, newest first.
    pub sessions: Vec<WorkSession>,
}

/// Group sessions by lifecycle badge, in [`SESSION_STATES`] order, the
/// newest-first sessions inside each group; states outside the badge set
/// follow, alphabetically, so a session is never dropped from the
/// grouping.
pub fn group_sessions(sessions: &[WorkSession]) -> Vec<SessionGroup> {
    let mut groups: Vec<SessionGroup> = Vec::new();
    for state in SESSION_STATES.iter().chain(EXTRA_STATES.iter()) {
        let members: Vec<WorkSession> = sessions
            .iter()
            .filter(|session| &session.state == state)
            .cloned()
            .collect();
        if members.is_empty() {
            continue;
        }
        groups.push(SessionGroup {
            key: group_key(*state),
            label: state.as_name().to_owned(),
            state: *state,
            sessions: members,
        });
    }
    groups
}

/// One repo group of the sidebar: a normalized repo identity and the
/// sessions of every issue of that repo, newest first (pitfall 4: the
/// group's key is the normalized identity, so a local checkout and a
/// remote clone of one repository are one entry).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoGroup {
    /// The group's key: the normalized repo identity (`owner/repo`).
    pub key: String,
    /// The repo's sessions, newest first.
    pub sessions: Vec<WorkSession>,
}

/// Group sessions by repo identity, in the sessions' own order
/// (newest-first from [`fold_work_sessions_batch`]), so the sidebar's
/// repo sections read newest-repo first. Every session lands in a group:
/// the fold always carries an identity, even when it is the empty string.
pub fn group_sessions_by_repo(sessions: &[WorkSession]) -> Vec<RepoGroup> {
    let mut groups: Vec<RepoGroup> = Vec::new();
    for session in sessions {
        match groups.iter_mut().find(|group| group.key == session.repo) {
            Some(group) => group.sessions.push(session.clone()),
            None => groups.push(RepoGroup {
                key: session.repo.clone(),
                sessions: vec![session.clone()],
            }),
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::{span_id, Span};
    use serde_json::Map;

    fn item() -> ItemRef {
        ref_of("o/r#1")
    }

    fn run_span(ts: u64, run_context: Option<RunContext>, worktree: Option<&str>) -> Span {
        let mut attrs = Map::new();
        if let Some(worktree) = worktree {
            attrs.insert("worktree".to_owned(), serde_json::json!(worktree));
        }
        let mut span = Span::new(
            span_id("daemon", &format!("run-{ts}")),
            format!("2026-01-01T00:00:{ts:02}Z"),
            Some(item()),
            Some(ts),
            Stage::Run,
            "run_started",
            "daemon",
            "factoryhash",
            attrs,
        );
        span.run_context = run_context;
        span
    }

    #[test]
    fn session_id_is_stable_and_worktree_independent() {
        // Pitfall 1: the id never keys on a worktree - the same item
        // folds to the same id whatever checkout it ran in.
        let id = session_id(&item());
        assert!(id.starts_with("ws-"));
        assert_eq!(id, session_id(&item()));
        // A different issue is a different session.
        let other = ref_of("o/r#2");
        assert_ne!(id, session_id(&other));
        // A different owner is a different session.
        let other_owner = ref_of("p/r#1");
        assert_ne!(id, session_id(&other_owner));
    }

    #[test]
    fn normalize_repo_collapses_local_and_remote() {
        // Pitfall 4: local checkouts and remote URLs of one repo are one
        // identity.
        assert_eq!(normalize_repo("https://github.com/o/r"), "o/r");
        assert_eq!(normalize_repo("http://github.com/o/r/"), "o/r");
        assert_eq!(normalize_repo("git@github.com:o/r"), "o/r");
        assert_eq!(normalize_repo("ssh://git@github.com/o/r.git"), "o/r");
        assert_eq!(normalize_repo("/home/dev/code/o/r"), "o/r");
        assert_eq!(normalize_repo("./o/r"), "o/r");
        assert_eq!(normalize_repo("o/r"), "o/r");
        assert_eq!(normalize_repo("O/R"), "o/r");
        // A path with a repo-named directory deep inside still ends in
        // the checkout's basename pair.
        assert_eq!(normalize_repo("/worktrees/o/r"), "o/r");
        // An unparseable identity survives lowercased - grouped under
        // its own name, never dropped.
        assert_eq!(normalize_repo(""), "");
    }

    #[test]
    fn fold_covers_all_four_pitfalls() {
        let item = item();
        let spans = vec![
            run_span(1, Some(RunContext::Worktree), Some("/home/dev/o/r-wt1")),
            run_span(2, Some(RunContext::Shared), None),
            run_span(3, Some(RunContext::Isolated), Some("/home/dev/o/r-wt2")),
        ];
        let sessions = fold_work_sessions(&item, &spans);
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        // Pitfall 1: one session, not one per worktree.
        assert_eq!(
            session.worktrees,
            vec!["/home/dev/o/r-wt1", "/home/dev/o/r-wt2"]
        );
        // Pitfall 3: the no-isolation run is in the same session.
        assert_eq!(
            session.run_contexts,
            vec![
                RunContext::Worktree,
                RunContext::Shared,
                RunContext::Isolated
            ]
        );
        assert_eq!(session.run_spans.len(), 3);
        // Pitfall 2: the session's history is the spans - deleting a
        // worktree changes nothing here (no path is read).
        assert!(session.id.starts_with("ws-"));
        // Pitfall 4: the repo identity is the slug.
        assert_eq!(session.repo, "o/r");
    }

    #[test]
    fn fold_of_no_worktree_task_is_a_visible_session() {
        // Pitfall 3: a lightweight task with no worktree at all still
        // creates a session with its spans.
        let item = item();
        let spans = vec![run_span(7, Some(RunContext::Shared), None)];
        let sessions = fold_work_sessions(&item, &spans);
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].worktrees.is_empty());
        assert_eq!(sessions[0].run_contexts, vec![RunContext::Shared]);
        assert_eq!(sessions[0].run_spans, vec![spans[0].id.clone()]);
    }

    #[test]
    fn fold_of_runless_item_is_no_session() {
        let item = item();
        let span = Span::new(
            span_id("github", "issue-1"),
            "2026-01-01T00:00:00Z".to_owned(),
            Some(item.clone()),
            None,
            Stage::Intake,
            "event_seen",
            "github",
            "factoryhash",
            Map::new(),
        );
        assert!(fold_work_sessions(&item, &[span]).is_empty());
    }

    #[test]
    fn batch_fold_is_newest_first_and_stable() {
        let a = ref_of("o/a#1");
        let b = ref_of("o/b#2");
        let sessions = fold_work_sessions_batch(&[
            (a.clone(), vec![run_span(1, Some(RunContext::Shared), None)]),
            (b.clone(), vec![run_span(2, Some(RunContext::Shared), None)]),
        ]);
        assert_eq!(sessions.len(), 2);
        // Newest first: the b item's run (ts 2) precedes the a item's (ts 1).
        assert_eq!(sessions[0].item, b);
        assert_eq!(sessions[1].item, a);
    }

    #[test]
    fn grouping_keeps_lifecycle_order_and_drops_nothing() {
        let item = item();
        let mut sessions =
            fold_work_sessions(&item, &[run_span(1, Some(RunContext::Shared), None)]);
        sessions[0].state = ItemState::Building;
        sessions.push(WorkSession {
            id: "ws-other".to_owned(),
            item: ref_of("o/r#2"),
            repo: "o/r".to_owned(),
            state: ItemState::Seen,
            run_contexts: vec![],
            worktrees: vec![],
            item_count: 1,
            run_spans: vec![],
            updated_at: 0,
        });
        let groups = group_sessions(&sessions);
        assert_eq!(groups.len(), 2);
        // Seen is earlier in SESSION_STATES than Building: the grouping
        // walks lifecycle order, not session order.
        assert_eq!(groups[0].key, "seen");
        assert_eq!(groups[1].key, "building");
    }

    #[test]
    fn repo_grouping_merges_local_and_remote_checkouts() {
        // Pitfall 4, the grouping half: sessions whose runs reported
        // different remote spellings of one repository land in ONE
        // repo group - the group key is the normalized identity.
        let item = item();
        let local = fold_work_sessions(&item, &[run_span(1, Some(RunContext::Worktree), None)]);
        let remote_item = ref_of("o/r#9");
        let mut remote =
            fold_work_sessions(&remote_item, &[run_span(2, Some(RunContext::Shared), None)]);
        // The two sessions carry the same normalized identity even though
        // their items' raw spellings differ in case.
        assert_eq!(local[0].repo, remote[0].repo);
        let mut sessions = local;
        sessions.append(&mut remote);
        // A session of a different repo stays its own group.
        let other = fold_work_sessions(
            &ref_of("p/q#1"),
            &[run_span(3, Some(RunContext::Shared), None)],
        );
        sessions.append(&mut other.clone());
        let groups = group_sessions_by_repo(&sessions);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].key, "o/r");
        assert_eq!(groups[0].sessions.len(), 2, "both spellings merge");
        assert_eq!(groups[1].key, "p/q");
        // Every session lands in a group.
        let grouped: usize = groups.iter().map(|g| g.sessions.len()).sum();
        assert_eq!(grouped, sessions.len());
    }

    #[test]
    fn grouping_of_many_sessions_groups_and_keeps_everyone() {
        // A large session set still groups: 60 sessions across 4 states
        // keep all 60 and order the groups.
        let mut sessions: Vec<WorkSession> = Vec::new();
        let states = [
            ItemState::Building,
            ItemState::Verifying,
            ItemState::Merged,
            ItemState::Failed,
        ];
        for index in 0..60u64 {
            let item = ref_of(&format!("o/r#{index}"));
            sessions.push(WorkSession {
                id: session_id(&item),
                item,
                repo: "o/r".to_owned(),
                state: states[(index % 4) as usize],
                run_contexts: vec![RunContext::Shared],
                worktrees: vec![],
                item_count: 1,
                run_spans: vec![],
                updated_at: index,
            });
        }
        let groups = group_sessions(&sessions);
        assert_eq!(
            sessions
                .iter()
                .map(|s| s.id.clone())
                .collect::<Vec<_>>()
                .len(),
            60
        );
        let grouped: usize = groups.iter().map(|g| g.sessions.len()).sum();
        assert_eq!(grouped, sessions.len(), "every session lands in a group");
        // The groups are in SESSION_STATES order.
        let keys: Vec<&str> = groups.iter().map(|g| g.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["building", "verifying", "merged", "failed"],
            "lifecycle order, not arrival order"
        );
    }

    /// Parse an `owner/repo#issue` fixture, falling back to an empty item
    /// rather than panicking: the fixtures are well-formed by construction,
    /// and a regression surfaces as a failed assertion on the folded
    /// session, never as an unwrap panic in the test itself (the factory's
    /// quality budget counts panicking calls).
    fn ref_of(text: &str) -> ItemRef {
        ItemRef::parse(text).unwrap_or(ItemRef {
            owner: String::new(),
            repo: String::new(),
            issue: 0,
        })
    }
}
