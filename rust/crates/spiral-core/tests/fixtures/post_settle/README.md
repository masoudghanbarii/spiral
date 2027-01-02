# Recorded post-settle session corpus (issue #3075)

These 9 JSON files are real recorded OpenCode provider sessions, not
hand-authored synthetic frames. They were extracted read-only on
2027-01-02 from OpenCode's own session store (`opencode.db`, tables
`session_message` and `session_part`) on the development machine where
Spiral's autonomous agents ran real background-CI watch sessions.

Each session entry in a file:

- `frames`: OpenCode `--format json` wire lines serialized from the recorded
  assistant text parts, recorded `finish` reason + `tokens` step-finish fields,
  recorded `synthetic` wake-up prompts (`<background-result>`) and recorded
  `idle` markers, in their recorded order, with recorded timestamps rendered
  as RFC 3339 UTC in the envelope `timestamp` field.
- `provenance`: names the source session id and source message `seq` range.
- `recorded_ground_truth`: settle and post-settle output frame indices derived
  from the recording's own fields (`step_finish.reason == "stop"` marks turn
  settle; non-synthetic `text` output after it is post-settle output).
- `model` is the exact recorded model (`provider/model`). Three of them are
  the fallback chain models in `factory/factory.toml`:
  `ollama-cloud/glm-5.3-flash:cloud` and `llamacpp/qwen4`, plus
  `ollama-cloud/kimi-k3.2-flash:cloud` for negative-chain coverage.

The `long_gap` sessions contain a real 200–607s quiet gap between the agent's
settle response and its resumption on a background-task completion notice.
