//! spiral_store::chat_store — the durable per-task chat store
//! (issue #187). One work item's conversation lives in one append-only
//! JSONL log beside its trace span file, and the thread's run-lifecycle
//! bookkeeping (the request ledger and the held questions) lives in one
//! versioned state artifact beside the log:
//!
//! ```text
//! <home>/chat/<owner>__<repo>/<issue>.jsonl         the message log
//! <home>/chat/<owner>__<repo>/<issue>-state.json    the state artifact
//! ```
//!
//! The log is the conversation's truth: append-only, ordered as
//! written, deduplicated by entry id (a re-send lands on the same id
//! and is reported, never written twice), modes `0700`/`0600` like the
//! trace store (ADR-0001 D4, D12). A daemon restart reopens the store
//! and replays the log in file order — order and content survive the
//! process, which is the issue's first requirement and the first
//! regression below.
//!
//! The state artifact is the optimistic-concurrency edge (issue #187,
//! pitfall 3): every write names the `expected_version` it was cut
//! against, the fresh version is read back, and a mismatch is an
//! explicit [`ChatStoreError::Conflict`] **before any rewrite** — a
//! stale writer never silently clobbers another operator's change. The
//! write is atomic (temp file + rename) and bumps the version, so the
//! next writer's snapshot is exactly one generation ahead.
//!
//! [`ChatStore::sync`] runs the question-expiry pass ([`review_questions`]
//! in `spiral-core::task_chat`): the expired holds are released, each
//! release is recorded as a `question_expired` system entry in the log,
//! and the state artifact is refreshed — under one CAS loop, so a
//! concurrent writer's bump re-arms the pass rather than losing one.
//!
//! The timeline mirror (every chat entry also folds into the work
//! item's trace as one `chat_message` span with the fold's chat write
//! barrier) is the serve edge's job — `spiral-cli::serve` appends both
//! edges with the deterministic span id the entry's id derives — so the
//! store stays one concern: the log, its state, and their files.

use serde::{Deserialize, Serialize};
use spiral_core::span::ItemRef;
use spiral_core::task_chat::{review_questions, PendingQuestion, RequestLedger};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The home's chat directory — a sibling of the trace store's
/// `traces/` (issue #187: "stored alongside the JSONL spans").
const CHAT_DIR: &str = "chat";

/// The status of one log append.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendStatus {
    /// The entry line was appended.
    Appended,
    /// The log already holds an entry with this id; not written.
    Duplicate,
}

/// One entry of a work item's chat log (issue #187): who said what,
/// when, and (for the typed edges) which request, class, lifecycle
/// status and question it rides. Serialized as one JSON line; a
/// re-send carries the same `id` and is deduplicated.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatEntry {
    /// The entry's stable id (never empty — the dedup key).
    pub id: String,
    /// The work item the conversation rides (`owner/repo#n`).
    pub item: String,
    /// The entry kind: `message`, `request`, `confirmation`, `answer`,
    /// `system` (question expiry and other machinery notes),
    /// `executed` (a confirmed command's execution record).
    pub kind: String,
    /// Who the entry speaks for (`human`, a login, `spiral`).
    pub author: String,
    /// The authenticated identity, when one presented itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// The entry's text (the question's prompt, the message, the
    /// system note).
    pub text: String,
    /// RFC 3339 UTC, the intake moment.
    pub ts: String,
    /// The request the entry belongs to (typed edges only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// The lifecycle class of the entry's request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// The request's lifecycle status at this entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The question the entry answers or expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_id: Option<String>,
    /// The run the entry's request or question binds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<u64>,
}

impl ChatEntry {
    /// A message entry, every required field in place.
    pub fn message(
        id: &str,
        item: &str,
        author: &str,
        identity: Option<&str>,
        text: &str,
        ts: &str,
    ) -> ChatEntry {
        ChatEntry {
            id: id.to_string(),
            item: item.to_string(),
            kind: "message".to_string(),
            author: author.to_string(),
            identity: identity.map(|text| text.to_string()),
            text: text.to_string(),
            ts: ts.to_string(),
            request_id: None,
            class: None,
            status: None,
            question_id: None,
            run: None,
        }
    }
}

/// The thread's run-lifecycle state (issue #187): the request ledger
/// and the held questions, persisted as one versioned artifact beside
/// the log. The `version` is the artifact's optimistic-concurrency
/// token ([`ChatStore::write_state`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChatState {
    /// The artifact's version — bumped on every write; fresh reads
    /// start at `0`.
    #[serde(default)]
    pub version: u64,
    /// The request id → record ledger, replayed on restart.
    #[serde(default)]
    pub ledger: RequestLedger,
    /// The held questions, live until answered or expired.
    #[serde(default)]
    pub questions: Vec<PendingQuestion>,
}

/// One expiry pass' effect: the questions whose holds were released.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncReport {
    /// The expired questions, in the order the pass released them.
    pub expired: Vec<PendingQuestion>,
    /// Whether the state artifact's version moved (a release or the
    /// pass's write happened).
    pub version: Option<u64>,
}

/// Everything the chat store can refuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatStoreError {
    /// The filesystem failed under the operation.
    Io(String),
    /// The mutation named a version other than the artifact's fresh
    /// one: the caller's snapshot is stale and was refused before any
    /// rewrite (issue #187, pitfall 3 — no silent overwrite).
    Conflict {
        /// The version the caller's snapshot was cut against.
        expected: u64,
        /// The artifact's fresh version.
        actual: u64,
    },
    /// The log line or artifact document is one this build does not
    /// read — fail-closed, never reinterpreted, never reset.
    Corrupt(String),
}

impl ChatStoreError {
    /// The JSON API error code for this refusal.
    pub fn code(&self) -> &'static str {
        match self {
            ChatStoreError::Io(_) => "chat_store",
            ChatStoreError::Conflict { .. } => "chat_state_conflict",
            ChatStoreError::Corrupt(_) => "chat_state_corrupt",
        }
    }
}

impl std::fmt::Display for ChatStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChatStoreError::Io(message) => write!(f, "chat store: {message}"),
            ChatStoreError::Conflict { expected, actual } => write!(
                f,
                "stale chat state: version {expected} named, state at {actual}"
            ),
            ChatStoreError::Corrupt(message) => write!(f, "unreadable chat state: {message}"),
        }
    }
}

impl std::error::Error for ChatStoreError {}

impl From<io::Error> for ChatStoreError {
    fn from(e: io::Error) -> ChatStoreError {
        ChatStoreError::Io(e.to_string())
    }
}

/// The per-task chat store (issue #187). `open` once per process; the
/// append mutex serializes this instance's dedup-scan + write step
/// (the same shape the trace store holds), and the state artifact's
/// version check serializes every writer.
pub struct ChatStore {
    home: PathBuf,
    append_lock: Arc<Mutex<()>>,
}

impl ChatStore {
    /// Open (or create) the store under `home`: creates `home` and
    /// `chat/` with mode `0700` as needed (ADR-0001 D4, D12), and
    /// tightens an existing lax directory back to `0700`.
    pub fn open(home: impl Into<PathBuf>) -> io::Result<ChatStore> {
        let home = home.into();
        for dir in [&home, &home.join(CHAT_DIR)] {
            if let Err(e) = fs::create_dir(dir) {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("could not create {}: {e}", dir.display()),
                    ));
                }
            }
            enforce_dir_mode(dir, 0o700)?;
        }
        Ok(ChatStore {
            home,
            append_lock: Arc::new(Mutex::new(())),
        })
    }

    /// The store home, under which `chat/` lives.
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The item directory: `chat/<owner>__<repo>/`.
    fn item_dir(&self, item: &ItemRef) -> PathBuf {
        self.home
            .join(CHAT_DIR)
            .join(format!("{}__{}", item.owner, item.repo))
    }

    /// The item directory: `chat/<owner>__<repo>/`, created with mode
    /// `0700` on first use and tightened if lax (ADR-0001 D12).
    fn ensure_item_dir(&self, item: &ItemRef) -> io::Result<PathBuf> {
        let dir = self.item_dir(item);
        fs::create_dir_all(&dir).map_err(|e| {
            io::Error::new(e.kind(), format!("could not create {}: {e}", dir.display()))
        })?;
        enforce_dir_mode(&dir, 0o700)?;
        Ok(dir)
    }

    /// The item's chat log: `chat/<owner>__<repo>/<issue>.jsonl`.
    fn log_path(&self, item: &ItemRef) -> PathBuf {
        self.item_dir(item).join(format!("{}.jsonl", item.issue))
    }

    /// The item's state artifact: `chat/<owner>__<repo>/<issue>-state.json`.
    fn state_path(&self, item: &ItemRef) -> PathBuf {
        self.item_dir(item)
            .join(format!("{}-state.json", item.issue))
    }

    /// Append one entry to the item's log. The entry must carry a
    /// non-empty `id` (the dedup key): an id-less entry is refused
    /// unread, so a later read can never count it as a malformed line.
    /// Under the append mutex, the log is scanned for the id; a repeat
    /// is reported as [`AppendStatus::Duplicate`] and nothing is
    /// written. The file and its directory take `0600`/`0700` on first
    /// write (ADR-0001 D12).
    pub fn append(&self, item: &ItemRef, entry: &ChatEntry) -> io::Result<AppendStatus> {
        if entry.id.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a chat entry must carry a non-empty id",
            ));
        }
        let path = self
            .ensure_item_dir(item)?
            .join(format!("{}.jsonl", item.issue));
        let mut line = serde_json::to_string(entry).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("entry serialises not: {e}"),
            )
        })?;
        line.push('\n');
        let bytes = line.into_bytes();
        let _guard = self.append_lock.lock().unwrap_or_else(|e| e.into_inner());
        if log_has_id(&path, &entry.id)? {
            return Ok(AppendStatus::Duplicate);
        }
        write_line(&path, &bytes)?;
        Ok(AppendStatus::Appended)
    }

    /// The item's log, in file (append) order. An item never seen
    /// returns an empty thread, so readers never fail on absence;
    /// malformed lines are skipped (they never match an id, so the
    /// dedup stays honest too).
    pub fn read(&self, item: &ItemRef) -> io::Result<Vec<ChatEntry>> {
        let content = match fs::read_to_string(self.log_path(item)) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut entries = Vec::new();
        for line in content.lines() {
            if line.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<ChatEntry>(line) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    /// Read the state artifact; a missing file reads as the fresh,
    /// version-`0` state (an item's thread always loads).
    pub fn load_state(&self, item: &ItemRef) -> Result<ChatState, ChatStoreError> {
        let content = match fs::read_to_string(self.state_path(item)) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ChatState::default()),
            Err(e) => return Err(e.into()),
        };
        serde_json::from_str::<ChatState>(&content)
            .map_err(|e| ChatStoreError::Corrupt(e.to_string()))
    }

    /// Write the state artifact under optimistic concurrency control
    /// (issue #187, pitfall 3): the artifact's fresh version is read
    /// and compared against `expected_version` — a mismatch returns
    /// [`ChatStoreError::Conflict`] **before any rewrite** — then the
    /// document is written atomically (temp file + rename) with its
    /// version bumped. Returns the version just written.
    pub fn write_state(
        &self,
        item: &ItemRef,
        expected_version: u64,
        state: &ChatState,
    ) -> Result<u64, ChatStoreError> {
        let fresh = self.load_state(item)?.version;
        if fresh != expected_version {
            return Err(ChatStoreError::Conflict {
                expected: expected_version,
                actual: fresh,
            });
        }
        let mut written = state.clone();
        written.version = expected_version + 1;
        let bytes = serde_json::to_vec_pretty(&written)
            .map_err(|e| ChatStoreError::Corrupt(format!("state serialises not: {e}")))?;
        self.ensure_item_dir(item)?;
        write_atomic(&self.state_path(item), &bytes)?;
        Ok(written.version)
    }

    /// One expiry pass (issue #187, pitfall 4): release the expired
    /// question holds, record each release as a `question_expired`
    /// system entry in the log, and refresh the state artifact — all
    /// under one CAS loop, so a concurrent writer's bump re-runs the
    /// pass (an expired question already released is gone from the
    /// artifact, and a clean pass writes nothing). Returns the
    /// questions released in this pass.
    pub fn sync(&self, item: &ItemRef, now: f64) -> Result<SyncReport, ChatStoreError> {
        let mut stale: Option<ChatStoreError> = None;
        for _ in 0..4 {
            let state = self.load_state(item)?;
            let mut questions = state.questions.clone();
            let review = review_questions(&mut questions, now);
            if review.released.is_empty() {
                return Ok(SyncReport::default());
            }
            // The released questions with their full records, in the
            // review's order.
            let mut by_id: BTreeMap<String, PendingQuestion> = state
                .questions
                .iter()
                .cloned()
                .map(|question| (question.question_id.clone(), question))
                .collect();
            let mut released = Vec::with_capacity(review.released.len());
            for question_id in &review.released {
                if let Some(question) = by_id.remove(question_id) {
                    released.push(question);
                }
            }
            // Record each release before the state commit, so the log
            // never loses one while the artifact survives a crash: the
            // entry ids are deterministic, so a re-run dedupes.
            for question in &released {
                let entry = release_entry(item, question, now);
                self.append(item, &entry)?;
            }
            let mut fresh = state.clone();
            fresh.questions = questions;
            match self.write_state(item, state.version, &fresh) {
                Ok(version) => {
                    return Ok(SyncReport {
                        expired: released,
                        version: Some(version),
                    });
                }
                Err(ChatStoreError::Conflict { expected, actual }) => {
                    // Another writer moved the artifact mid-pass: re-arm
                    // on the fresh version — the released questions are
                    // already logged (dedup handles the repeat).
                    stale = Some(ChatStoreError::Conflict { expected, actual });
                }
                Err(error) => return Err(error),
            }
        }
        Err(stale
            .unwrap_or_else(|| ChatStoreError::Io("the expiry pass failed to settle".to_string())))
    }
}

fn enforce_dir_mode(dir: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = fs::metadata(dir)?;
    let bits = metadata.permissions().mode() & 0o777;
    if bits != mode {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// One log write under the append contract: create-missing with mode
/// `0600`, append.
fn write_line(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| io::Error::new(e.kind(), format!("could not open {}: {e}", path.display())))?;
    file.write_all(bytes)
}

/// The atomic state-artifact write (temp file + rename): a crash
/// between the two leaves the old document, never a half one.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), ChatStoreError> {
    let temp = path.with_extension("json.tmp");
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
            .map_err(|e| ChatStoreError::Io(format!("could not open {}: {e}", temp.display())))?;
        file.write_all(bytes)
            .map_err(|e| ChatStoreError::Io(format!("could not write {}: {e}", temp.display())))?;
        file.sync_all()
            .map_err(|e| ChatStoreError::Io(format!("could not flush {}: {e}", temp.display())))?;
    }
    fs::rename(&temp, path).map_err(|e| ChatStoreError::Io(e.to_string()))?;
    Ok(())
}

/// Whether the log at `path` already holds an entry with this id.
/// Lines that do not parse cannot match: they are malformed, and
/// their id — if any — is not schema-valid enough to read.
fn log_has_id(path: &Path, id: &str) -> io::Result<bool> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        if let Ok(other) = serde_json::from_str::<ChatEntry>(line) {
            if other.id == id {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// The `question_expired` system entry of one release: a
/// deterministic id (a re-run of the pass dedupes), the run and its
/// fallback named in the text.
fn release_entry(item: &ItemRef, question: &PendingQuestion, now: f64) -> ChatEntry {
    let ts = spiral_core::lifecycle::iso(Some(now)).unwrap_or_default();
    let run = question
        .run
        .map_or_else(|| "the held work".to_string(), |run| format!("run {run}"));
    ChatEntry {
        id: spiral_core::task_chat::request_entry_id(&question.question_id, "expired"),
        item: item.to_string(),
        kind: "system".to_string(),
        author: spiral_core::chat::SOURCE.to_string(),
        identity: None,
        text: format!(
            "question {} expired: {run} released, its answer never arrived — resumes with the fallback {:?}",
            question.question_id, question.fallback
        ),
        ts,
        request_id: None,
        class: None,
        status: None,
        question_id: Some(question.question_id.clone()),
        run: question.run,
    }
}
