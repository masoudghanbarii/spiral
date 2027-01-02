//! spiral_core::post_settle_wire — per-model wire settle/post-settle detection
//! and the recorded real-provider session corpus harness (issue #3075).
//!
//! Two rules keep continuation detection honest:
//!
//! 1. **Wire behavior differs per model/dialect and is never copied blindly.**
//!    OpenCode settles on `step_finish` with `reason == "stop"` (`tool-calls` is
//!    a tool pause inside the turn, not a settle), Claude Code settles on
//!    `type == "result"`, and Codex settles on `type == "turn.completed"`.
//!    [`WireDialect::for_model`] resolves a model's dialect explicitly and
//!    returns `None` for unknown providers rather than guessing another
//!    vendor's settle semantics. [`verify_chain`] checks every model in the
//!    fallback chain against its own recorded sessions.
//! 2. **Replay fixtures come from recorded real-provider sessions only.**
//!    [`RecordedCorpus`] validates provenance and refuses any replay frame
//!    that is not verbatim in that model's recorded corpus
//!    ([`RecordedCorpus::replay`]), so a test cannot inject a synthetic frame
//!    the real provider never emitted and get a false green.
//!
//! The bundled fixtures under `tests/fixtures/post_settle/` are real OpenCode
//! sessions (recorded in OpenCode's session database, read-only extraction),
//! including real background-task self-resumes after settle for the models in
//! `factory/factory.toml`'s chain.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The wire dialect an agent program speaks on its JSON stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireDialect {
    /// OpenCode `--format json` (`step_finish` parts with `reason`, `text` parts).
    OpenCode,
    /// Claude Code stream JSON (`assistant` messages, `result` at turn end).
    ClaudeCode,
    /// Codex JSONL events (`turn.completed`, `item.completed`).
    Codex,
}

impl WireDialect {
    /// The wire dialect of a chain model entry (`provider/model`, or an
    /// explicit `program:provider/model` / `program:model` prefix), or `None`
    /// when the model's wire dialect is not established. Never falls back to
    /// another vendor's dialect by assumption.
    pub fn for_model(model: &str) -> Option<WireDialect> {
        let m = model.trim().to_ascii_lowercase();
        if m.is_empty() {
            return None;
        }
        for (prefix, dialect) in [
            ("opencode:", WireDialect::OpenCode),
            ("claude:", WireDialect::ClaudeCode),
            ("claude-code:", WireDialect::ClaudeCode),
            ("codex:", WireDialect::Codex),
        ] {
            if let Some(rest) = m.strip_prefix(prefix) {
                if rest.is_empty() {
                    return None;
                }
                return Some(dialect);
            }
        }
        let provider = m.split('/').next().unwrap_or(m.as_str());
        let model_part = m.split('/').nth(1).unwrap_or(m.as_str());
        match provider {
            "ollama-cloud" | "ollama" | "llamacpp" | "opencode" | "opencode-go" => {
                Some(WireDialect::OpenCode)
            }
            "anthropic" | "claude" | "claude-code" => Some(WireDialect::ClaudeCode),
            "openai" | "codex" => Some(WireDialect::Codex),
            _ => {
                // Bare model ids (no `provider/`): only named families whose
                // wire dialect is established here.
                if provider == model_part {
                    if model_part.starts_with("claude-") {
                        Some(WireDialect::ClaudeCode)
                    } else if model_part.starts_with("gpt-") || model_part.starts_with("o3") {
                        Some(WireDialect::Codex)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        }
    }
}

/// Classification of one wire frame line for continuation detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// The agent's turn settle frame for this dialect.
    Settle,
    /// Agent-produced output (text, tool call, command, file change).
    Output,
    /// A prompt or new-turn input (not agent output).
    Prompt,
    /// Lifecycle/telemetry frame that is neither settle nor output.
    Other,
}

fn part_of<'a>(v: &'a Value) -> &'a Value {
    match v.get("part") {
        Some(p) if p.is_object() => p,
        _ => v,
    }
}

/// Classify one frame according to `dialect` ONLY — never applying another
/// vendor's settle semantics to this model's stream.
pub fn classify_frame(dialect: WireDialect, line: &str) -> FrameKind {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return FrameKind::Other;
    };
    let Some(obj) = v.as_object() else {
        return FrameKind::Other;
    };
    let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match dialect {
        WireDialect::OpenCode => {
            let part = part_of(&v);
            let pty = part.get("type").and_then(Value::as_str).unwrap_or(ty);
            let is_step_finish = ty == "step_finish"
                || ty == "step-finish"
                || pty == "step_finish"
                || pty == "step-finish";
            if is_step_finish {
                // `reason == "stop"` is turn settle; `tool-calls` (or missing
                // reason on legacy tool-step finishes) is not an end-of-turn
                // settle when a tool call follows — only `stop` settles.
                let reason = part
                    .get("reason")
                    .and_then(Value::as_str)
                    .or_else(|| obj.get("reason").and_then(Value::as_str));
                return if reason == Some("stop") {
                    FrameKind::Settle
                } else {
                    FrameKind::Other
                };
            }
            let is_output = matches!(ty, "text" | "tool_use" | "tool")
                || (matches!(pty, "text" | "tool_use" | "tool") && ty != "session.idle");
            if is_output && !ty.starts_with("session.") {
                if part.get("synthetic").and_then(Value::as_bool) == Some(true)
                    || obj.get("synthetic").and_then(Value::as_bool) == Some(true)
                {
                    // OpenCode's own synthetic wake-up prompt (e.g. a background
                    // task completion notice): a prompt, NOT agent output.
                    return FrameKind::Prompt;
                }
                return FrameKind::Output;
            }
            FrameKind::Other
        }
        WireDialect::ClaudeCode => match ty {
            "result" => FrameKind::Settle,
            "assistant" => {
                let has_out = obj
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts.iter().any(|p| {
                            matches!(
                                p.get("type").and_then(Value::as_str),
                                Some("text") | Some("tool_use")
                            )
                        })
                    })
                    .unwrap_or(false);
                if has_out {
                    FrameKind::Output
                } else {
                    FrameKind::Other
                }
            }
            "user" => FrameKind::Prompt,
            _ => FrameKind::Other,
        },
        WireDialect::Codex => match ty {
            "turn.completed" => FrameKind::Settle,
            "turn.started" => FrameKind::Prompt,
            "item.completed" | "item.started" => {
                let ity = obj
                    .get("item")
                    .and_then(|i| i.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if matches!(
                    ity,
                    "agent_message" | "command_execution" | "file_change" | "mcp_tool_call"
                ) {
                    FrameKind::Output
                } else {
                    FrameKind::Other
                }
            }
            _ => FrameKind::Other,
        },
    }
}

/// The result of scanning one session's wire frames for post-settle activity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostSettleDetection {
    /// Number of settle frames seen.
    pub settle_count: usize,
    /// Indices of agent-output frames that arrived after a settle frame.
    pub post_settle_indices: Vec<usize>,
}

impl PostSettleDetection {
    pub fn resumed(&self) -> bool {
        !self.post_settle_indices.is_empty()
    }
}

/// Detect post-settle agent output in a recorded or live frame sequence for
/// `dialect`. OpenCode synthetic wake-up prompts do not clear the settle mark:
/// background work waking the agent IS post-settle work of the same run.
/// Claude Code `user` turns and Codex `turn.started` begin a genuinely new
/// human-initiated turn and do clear the previous turn's settle mark.
pub fn detect_post_settle(dialect: WireDialect, frames: &[String]) -> PostSettleDetection {
    let mut out = PostSettleDetection::default();
    let mut settled = false;
    for (idx, line) in frames.iter().enumerate() {
        match classify_frame(dialect, line) {
            FrameKind::Settle => {
                settled = true;
                out.settle_count += 1;
            }
            FrameKind::Output => {
                if settled {
                    out.post_settle_indices.push(idx);
                }
            }
            FrameKind::Prompt => {
                let clears = match dialect {
                    // Synthetic OpenCode wake-up prompts never clear settle;
                    // non-synthetic prompts on OpenCode are not emitted on the
                    // assistant JSON stream anyway.
                    WireDialect::OpenCode => false,
                    WireDialect::ClaudeCode | WireDialect::Codex => true,
                };
                if clears {
                    settled = false;
                }
            }
            FrameKind::Other => {}
        }
    }
    out
}

/// Provenance proving a session was recorded from a real provider session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedProvenance {
    pub kind: String,
    pub store: String,
    pub source_session_id: String,
    pub source_message_seq_range: Vec<u64>,
    pub wire_format: String,
    pub note: String,
}

/// Ground-truth indices derived from the recording's own recorded fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedGroundTruth {
    pub settle_frame_indices: Vec<usize>,
    pub post_settle_output_indices: Vec<usize>,
}

/// One recorded real-provider session in the replay corpus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedSession {
    pub schema: String,
    pub model: String,
    pub program: String,
    pub session_id: String,
    pub provenance: RecordedProvenance,
    pub recorded_gap_after_settle_s: f64,
    pub frames: Vec<String>,
    pub recorded_ground_truth: RecordedGroundTruth,
}

/// Errors from the recorded corpus harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorpusError {
    InvalidJson(String),
    InvalidSession(String),
    NotRecordedProvenance(String),
    UnknownModel(String),
    /// A candidate replay frame is not in `model`'s recorded corpus.
    UnrecordedFrame {
        model: String,
        index: usize,
    },
    Io(String),
}

impl fmt::Display for CorpusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CorpusError::InvalidJson(e) => write!(f, "corpus json error: {e}"),
            CorpusError::InvalidSession(e) => write!(f, "invalid recorded session: {e}"),
            CorpusError::NotRecordedProvenance(m) => {
                write!(
                    f,
                    "session {m} is not marked as a recorded real-provider session"
                )
            }
            CorpusError::UnknownModel(m) => {
                write!(
                    f,
                    "no recorded real-provider sessions for model {m} in corpus"
                )
            }
            CorpusError::UnrecordedFrame { model, index } => write!(
                f,
                "frame {index} rejected: not present in recorded corpus for model {model}"
            ),
            CorpusError::Io(e) => write!(f, "corpus io error: {e}"),
        }
    }
}

impl std::error::Error for CorpusError {}

/// Schema tag every recorded session fixture carries.
pub const CORPUS_SCHEMA: &str = "spiral-post-settle-corpus/v1";

/// The fixture harness's corpus of recorded real-provider sessions.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordedCorpus {
    pub sessions: Vec<RecordedSession>,
}

impl RecordedCorpus {
    /// Build a corpus from recorded sessions, refusing any session that lacks
    /// real-provider provenance, a session id, or valid JSON object frames.
    pub fn from_sessions(sessions: Vec<RecordedSession>) -> Result<Self, CorpusError> {
        for s in &sessions {
            if s.schema != CORPUS_SCHEMA {
                return Err(CorpusError::InvalidSession(format!(
                    "unsupported schema {:?} for session {}",
                    s.schema, s.session_id
                )));
            }
            if s.provenance.kind != "real_provider_session"
                || s.provenance.source_session_id != s.session_id
            {
                return Err(CorpusError::NotRecordedProvenance(s.session_id.clone()));
            }
            if s.session_id.is_empty() || s.frames.is_empty() {
                return Err(CorpusError::InvalidSession(
                    "session needs an id and at least one recorded frame".into(),
                ));
            }
            for line in &s.frames {
                match serde_json::from_str::<Value>(line) {
                    Ok(Value::Object(_)) => {}
                    _ => {
                        return Err(CorpusError::InvalidSession(format!(
                            "non-object frame in recorded session {}",
                            s.session_id
                        )))
                    }
                }
            }
        }
        Ok(Self { sessions })
    }

    /// Parse one recorded session JSON document.
    pub fn session_from_json(text: &str) -> Result<RecordedSession, CorpusError> {
        serde_json::from_str(text).map_err(|e| CorpusError::InvalidJson(e.to_string()))
    }

    /// Load every `.json` recorded session file in a directory (sorted by file name).
    pub fn load_dir(path: &Path) -> Result<Self, CorpusError> {
        let mut entries: Vec<_> = std::fs::read_dir(path)
            .map_err(|e| CorpusError::Io(e.to_string()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        entries.sort();
        let mut sessions = Vec::new();
        for p in entries {
            let text = std::fs::read_to_string(&p).map_err(|e| CorpusError::Io(e.to_string()))?;
            sessions.push(Self::session_from_json(&text)?);
        }
        Self::from_sessions(sessions)
    }

    /// The committed corpus of real recorded OpenCode provider sessions.
    pub fn bundled() -> Result<Self, CorpusError> {
        const FILES: [&str; 9] = [
            include_str!("../tests/fixtures/post_settle/glm-5-3-flash-clean.json"),
            include_str!("../tests/fixtures/post_settle/glm-5-3-flash-resume.json"),
            include_str!("../tests/fixtures/post_settle/glm-5-3-flash-long_gap.json"),
            include_str!("../tests/fixtures/post_settle/qwen4-clean.json"),
            include_str!("../tests/fixtures/post_settle/qwen4-resume.json"),
            include_str!("../tests/fixtures/post_settle/qwen4-long_gap.json"),
            include_str!("../tests/fixtures/post_settle/kimi-k3-2-flash-clean.json"),
            include_str!("../tests/fixtures/post_settle/kimi-k3-2-flash-resume.json"),
            include_str!("../tests/fixtures/post_settle/kimi-k3-2-flash-long_gap.json"),
        ];
        let mut sessions = Vec::new();
        for text in FILES {
            sessions.push(Self::session_from_json(text)?);
        }
        Self::from_sessions(sessions)
    }

    pub fn sessions_for_model(&self, model: &str) -> Vec<&RecordedSession> {
        self.sessions.iter().filter(|s| s.model == model).collect()
    }

    /// Whether `line` is verbatim one of `model`'s recorded frames.
    pub fn contains_frame(&self, model: &str, line: &str) -> bool {
        let candidate = line.trim_end_matches(['\r', '\n']);
        self.sessions_for_model(model)
            .iter()
            .any(|s| s.frames.iter().any(|f| f == candidate))
    }

    /// Replay candidate frames for `model`, rejecting any frame not present in
    /// `model`'s recorded corpus. This is what stops synthetic hand-authored
    /// frames from producing false greens in replay tests.
    pub fn replay(
        &self,
        model: &str,
        candidate_lines: &[String],
    ) -> Result<Vec<String>, CorpusError> {
        if self.sessions_for_model(model).is_empty() {
            return Err(CorpusError::UnknownModel(model.to_string()));
        }
        let recorded: BTreeSet<&str> = self
            .sessions_for_model(model)
            .iter()
            .flat_map(|s| s.frames.iter().map(String::as_str))
            .collect();
        let mut out = Vec::with_capacity(candidate_lines.len());
        for (index, line) in candidate_lines.iter().enumerate() {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if !recorded.contains(trimmed) {
                return Err(CorpusError::UnrecordedFrame {
                    model: model.to_string(),
                    index,
                });
            }
            out.push(trimmed.to_string());
        }
        Ok(out)
    }

    /// Verify continuation detection for one model against its own recorded
    /// sessions, using `dialect` explicitly.
    pub fn verify_model_with_dialect(
        &self,
        model: &str,
        dialect: Option<WireDialect>,
    ) -> ModelWireVerification {
        let mut problems = Vec::new();
        let Some(dialect) = dialect else {
            problems.push("model has no established wire dialect".to_string());
            return ModelWireVerification {
                model: model.to_string(),
                dialect: None,
                sessions_checked: 0,
                verified: false,
                problems,
            };
        };
        let sessions = self.sessions_for_model(model);
        if sessions.is_empty() {
            problems.push("no recorded session for model in corpus".to_string());
        }
        for session in &sessions {
            let det = detect_post_settle(dialect, &session.frames);
            if det.post_settle_indices != session.recorded_ground_truth.post_settle_output_indices {
                problems.push(format!(
                    "session {}: post-settle detection {:?} != recorded ground truth {:?}",
                    session.session_id,
                    det.post_settle_indices,
                    session.recorded_ground_truth.post_settle_output_indices
                ));
            }
            // The dialect must also recognise the recorded settle frames:
            // every ground-truth settle index must classify as Settle.
            for &idx in &session.recorded_ground_truth.settle_frame_indices {
                if session
                    .frames
                    .get(idx)
                    .map(|line| classify_frame(dialect, line) != FrameKind::Settle)
                    .unwrap_or(true)
                {
                    problems.push(format!(
                        "session {}: frame {idx} is a recorded settle but dialect did not classify it as settle",
                        session.session_id
                    ));
                }
            }
        }
        ModelWireVerification {
            model: model.to_string(),
            dialect: Some(dialect),
            sessions_checked: sessions.len(),
            verified: problems.is_empty(),
            problems,
        }
    }

    /// Verify continuation detection per model across `chain`, resolving each
    /// model's own dialect (never borrowing the first model's).
    pub fn verify_chain(&self, chain: &[String]) -> ChainWireVerification {
        self.verify_chain_with(chain, |model| WireDialect::for_model(model))
    }

    /// Like [`Self::verify_chain`], with the caller's explicit dialect mapping
    /// (for runners whose agent program is chosen independently of model name).
    pub fn verify_chain_with<F>(&self, chain: &[String], dialect_of: F) -> ChainWireVerification
    where
        F: Fn(&str) -> Option<WireDialect>,
    {
        let models: Vec<ModelWireVerification> = chain
            .iter()
            .map(|m| self.verify_model_with_dialect(m, dialect_of(m)))
            .collect();
        ChainWireVerification { models }
    }
}

/// Per-model wire verification outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelWireVerification {
    pub model: String,
    pub dialect: Option<WireDialect>,
    pub sessions_checked: usize,
    pub verified: bool,
    pub problems: Vec<String>,
}

/// Verification outcome across a model fallback chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainWireVerification {
    pub models: Vec<ModelWireVerification>,
}

impl ChainWireVerification {
    pub fn all_verified(&self) -> bool {
        !self.models.is_empty() && self.models.iter().all(|m| m.verified)
    }

    pub fn unverified_models(&self) -> Vec<&str> {
        self.models
            .iter()
            .filter(|m| !m.verified)
            .map(|m| m.model.as_str())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAIN_A: &str = "ollama-cloud/glm-5.3-flash:cloud";
    const CHAIN_B: &str = "llamacpp/qwen4";

    fn chain() -> Vec<String> {
        vec![CHAIN_A.to_string(), CHAIN_B.to_string()]
    }

    #[test]
    fn harness_rejects_frames_not_in_recorded_corpus() {
        let corpus = RecordedCorpus::bundled().expect("bundled corpus");
        let real: Vec<String> = corpus.sessions_for_model(CHAIN_A)[0].frames.clone();
        // Replaying verbatim recorded frames passes.
        assert!(corpus.replay(CHAIN_A, &real).is_ok());

        // A hand-authored synthetic frame is rejected even if well-shaped.
        let mut synthetic = real.clone();
        synthetic.push(
            r#"{"type":"text","sessionID":"ses_fake","part":{"type":"text","text":"done"}}"#.into(),
        );
        let err = corpus
            .replay(CHAIN_A, &synthetic)
            .expect_err("synthetic rejected");
        assert!(matches!(
            err,
            CorpusError::UnrecordedFrame { ref model, index }
                if model == CHAIN_A && index == real.len()
        ));

        // A frame recorded for a DIFFERENT model cannot be injected either.
        let other_model_frame = corpus.sessions_for_model(CHAIN_B)[0].frames[0].clone();
        let mut cross = real.clone();
        cross.push(other_model_frame);
        assert!(matches!(
            corpus.replay(CHAIN_A, &cross),
            Err(CorpusError::UnrecordedFrame { index, .. }) if index == real.len()
        ));

        // An unrecorded model has no corpus at all.
        assert!(matches!(
            corpus.replay("unknown/model", &real),
            Err(CorpusError::UnknownModel(_))
        ));
    }

    #[test]
    fn corpus_rejects_unprovenanced_sessions() {
        let mut s = RecordedCorpus::session_from_json(include_str!(
            "../tests/fixtures/post_settle/glm-5-3-flash-clean.json"
        ))
        .expect("parse");
        s.provenance.kind = "hand_authored".into();
        assert!(matches!(
            RecordedCorpus::from_sessions(vec![s]),
            Err(CorpusError::NotRecordedProvenance(_))
        ));
    }

    #[test]
    fn continuation_detection_verified_for_each_model_in_factory_chain() {
        let corpus = RecordedCorpus::bundled().expect("corpus");
        // The real factory chain from factory/factory.toml.
        let factory =
            crate::factory::Factory::parse(include_str!("../../../../factory/factory.toml"))
                .expect("parse factory/factory.toml");
        assert!(factory.models.chain.contains(&CHAIN_A.to_string()));
        assert!(factory.models.chain.contains(&CHAIN_B.to_string()));

        let report = corpus.verify_chain(&factory.models.chain);
        assert!(
            report.all_verified(),
            "chain verification failed: {report:?}"
        );
        for m in &report.models {
            assert!(
                m.sessions_checked >= 3,
                "expected clean+resume+long_gap sessions"
            );
        }

        // An added chain model with no recorded sessions fails verification —
        // it never inherits the first model's verified status.
        let mut extended = factory.models.chain.clone();
        extended.push("openai/gpt-unrecorded".to_string());
        let report = corpus.verify_chain(&extended);
        assert!(!report.all_verified());
        assert_eq!(report.unverified_models(), vec!["openai/gpt-unrecorded"]);

        // Partial chain verification (only model 1 present in a tiny corpus)
        // must not verify model 2.
        let only_first = RecordedCorpus::from_sessions(
            corpus
                .sessions_for_model(CHAIN_A)
                .into_iter()
                .cloned()
                .collect(),
        )
        .expect("subset corpus");
        let partial = only_first.verify_chain(&chain());
        assert!(!partial.all_verified());
        assert_eq!(partial.unverified_models(), vec![CHAIN_B]);
    }

    #[test]
    fn wire_rules_differ_by_dialect_and_never_copy_vendor() {
        let corpus = RecordedCorpus::bundled().expect("corpus");
        // Verifying OpenCode-recorded sessions under Claude's `result` settle
        // rule fails: vendor settle semantics are not interchangeable.
        let wrong = corpus.verify_model_with_dialect(CHAIN_B, Some(WireDialect::ClaudeCode));
        assert!(!wrong.verified);

        // OpenCode `reason == "tool-calls"` is NOT a settle; `reason == "stop"` is.
        let tool_step = r#"{"type":"step_finish","sessionID":"s","part":{"type":"step-finish","reason":"tool-calls"}}"#;
        let stop_step = r#"{"type":"step_finish","sessionID":"s","part":{"type":"step-finish","reason":"stop"}}"#;
        let out = r#"{"type":"text","sessionID":"s","part":{"type":"text","text":"late output"}}"#;
        let tool_pause = detect_post_settle(
            WireDialect::OpenCode,
            &[tool_step.to_string(), out.to_string()],
        );
        assert!(!tool_pause.resumed(), "tool-calls pause is not settle");

        // Synthetic wake-up prompt between settle and resumed output does not
        // hide the resumed output.
        let synth = r#"{"type":"text","sessionID":"s","part":{"type":"text","text":"<background-result/>","synthetic":true}}"#;
        let det = detect_post_settle(
            WireDialect::OpenCode,
            &[stop_step.to_string(), synth.to_string(), out.to_string()],
        );
        assert_eq!(det.post_settle_indices, vec![2]);

        // Claude settles on `result`, Codex on `turn.completed` — each detects
        // its own dialect's post-settle output and not the other's.
        let claude_frames = vec![
            r#"{"type":"result","subtype":"success","is_error":false}"#.to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"late"}]}}"#
                .to_string(),
        ];
        assert!(detect_post_settle(WireDialect::ClaudeCode, &claude_frames).resumed());
        assert!(!detect_post_settle(WireDialect::OpenCode, &claude_frames).resumed());

        let codex_frames = vec![
            r#"{"type":"turn.completed","usage":{"input_tokens":10}}"#.to_string(),
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"late"}}"#
                .to_string(),
        ];
        assert!(detect_post_settle(WireDialect::Codex, &codex_frames).resumed());
        assert!(!detect_post_settle(WireDialect::OpenCode, &codex_frames).resumed());

        // Unknown provider returns None rather than copying a vendor's rule.
        assert_eq!(WireDialect::for_model("unknown-vendor/some-model"), None);
    }

    #[test]
    fn recorded_long_gap_session_replays_with_post_settle_output() {
        let corpus = RecordedCorpus::bundled().expect("corpus");
        let long_gap = corpus
            .sessions_for_model(CHAIN_A)
            .into_iter()
            .find(|s| s.recorded_gap_after_settle_s > 300.0)
            .expect("long gap recorded session for chain model");
        let replayed = corpus
            .replay(CHAIN_A, &long_gap.frames)
            .expect("recorded replay");
        let det = detect_post_settle(WireDialect::OpenCode, &replayed);
        assert!(det.resumed(), "recorded session resumed after settle");
        assert!(long_gap.recorded_gap_after_settle_s > 120.0);
    }
}
