# Agent Harness Master Comparison - Features & Architecture

**Harnesses compared:** opencode · oh-my-pi · openclaw · jcode · spiral

Merged from source-level analysis of all five repositories.
Legend: ✅ available · ❌ not available · 🔶 partial / experimental

---

# PART 1: FEATURE INVENTORY

## 1. Core AI / Agent Runtime

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Multi-turn agent loop | Iterative LLM conversation with tool calling | ✅ | ✅ | ✅ | ✅ | ✅ |
| Streaming responses | Real-time token streaming | ✅ | ✅ | ✅ | ✅ | ✅ |
| Tool call execution (sequential) | Execute tool calls one at a time | ✅ | ✅ | ✅ | ✅ | ✅ |
| Tool call execution (parallel) | Execute multiple tool calls concurrently | ✅ | ✅ | ✅ | ✅ | ✅ |
| Native continuation metadata | Preserve reasoning signatures across turns | ✅ | ❌ | ❌ | ❌ | ❌ |
| Context epoch management | Baseline system context with compaction boundaries | ✅ | ❌ | ❌ | ❌ | ❌ |
| Mid-conversation system messages | Inject updated context mid-session | ✅ | ❌ | ❌ | ❌ | ❌ |
| System context registry | Pluggable context sources with stable keys | ✅ | ❌ | ❌ | ❌ | ❌ |
| Prompt promotion / admission | Durable input queue with deferred promotion | ✅ | ❌ | ❌ | ❌ | ❌ |
| Turn interruption | User can interrupt ongoing generation | ✅ | ✅ | ✅ | ✅ | ✅ |
| Soft interrupt | Interrupt without losing turn state | ❌ | ❌ | ❌ | ✅ | ❌ |
| Queue mode (all / one-at-a-time) | Control how queued messages are injected | ✅ | ❌ | ❌ | ✅ | ❌ |
| Interleaved input | Send input while agent is working | ❌ | ❌ | ❌ | ✅ | ❌ |
| Shift-enter queue send | Send input after turn completes | ❌ | ❌ | ❌ | ✅ | ❌ |
| Max steps / turn budget | Limit number of agent turns | ✅ | ✅ | ✅ | ✅ | ✅ |
| Loop limit | Maximum iteration count per session | ✅ | ✅ | ✅ | ✅ | ✅ |
| Agent loop critical detection | Detect and break tool loops | ❌ | ❌ | ✅ | ❌ | ❌ |
| Response recovery | Recover from truncated/malformed responses | ❌ | ❌ | ❌ | ✅ | ❌ |
| Trailing assistant repair | Fix duplicate trailing assistant content | ❌ | ✅ | ❌ | ❌ | ❌ |

## 2. Agents / Agent Modes

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Built-in build agent | Default full-access dev agent | ✅ | ✅ | ✅ | ✅ | ✅ |
| Built-in plan agent | Read-only analysis/planning agent | ✅ | ✅ | ❌ | ✅ | ✅ |
| Custom agents (markdown) | Define agents via `.md` files | ✅ | ✅ | ✅ | ❌ | ❌ |
| Agent modes (markdown) | Define modes via `.md` files | ✅ | ❌ | ❌ | ❌ | ❌ |
| Subagent spawning | Fan out to child agents | ✅ | ✅ | ✅ | ✅ | ✅ |
| Subagent typed results | Schema-validated subagent output | ❌ | ✅ | ❌ | ❌ | ❌ |
| Subagent worktree isolation | Each subagent gets isolated worktree | ❌ | ✅ | ❌ | ❌ | ❌ |
| Agent Hub (live subagent viewer) | View/manage live subagents | ❌ | ✅ | ❌ | ❌ | ❌ |
| Advisor model | Second model reviewing every turn | ❌ | ✅ | ❌ | ❌ | ❌ |
| Vibe mode | Director driving persistent worker sessions | ❌ | ✅ | ❌ | ❌ | ❌ |
| Swarm (multi-agent in same repo) | Agents collaborate in shared workspace | ❌ | ❌ | ❌ | ✅ | ❌ |
| Swarm messaging (DM/broadcast) | Agents message each other | ❌ | ❌ | ❌ | ✅ | ❌ |
| Swarm file-shift notifications | Notify agents of concurrent edits | ❌ | ❌ | ❌ | ✅ | ❌ |
| Agent-generated swarms | Agent autonomously spawns teammates | ❌ | ❌ | ❌ | ✅ | ❌ |
| Task tool (parallel fan-out) | Spawn parallel subagent tasks | ✅ | ✅ | ❌ | ✅ | ✅ |
| General subagent | Built-in complex search/multistep agent | ✅ | ❌ | ❌ | ❌ | ❌ |
| Triage agent | Built-in triage/dedup agent | ✅ | ❌ | ❌ | ❌ | ❌ |
| Magic keywords (ultrathink/orchestrate/workflowz) | Prose-triggered specialized behavior | ❌ | ✅ | ❌ | ❌ | ❌ |
| Reasoning / thinking mode | Extended thinking support | ✅ | ✅ | ✅ | ✅ | ✅ |
| Auto-thinking effort | Automatic thinking level selection | ❌ | ✅ | ❌ | ✅ | ❌ |

## 3. Model Provider Support

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Anthropic (Claude) | Direct API | ✅ | ✅ | ✅ | ✅ | ✅ |
| OpenAI | Direct API | ✅ | ✅ | ✅ | ✅ | ✅ |
| OpenAI Codex / Responses API | Codex-specific API | ✅ | ✅ | ✅ | ✅ | ❌ |
| Google Gemini | Direct API | ✅ | ✅ | ✅ | ✅ | ❌ |
| Google Vertex AI | Enterprise Google | ✅ | ✅ | ✅ | ❌ | ❌ |
| Google Antigravity | OAuth-based Google | ❌ | ✅ | ❌ | ✅ | ❌ |
| xAI (Grok) | Direct API | ✅ | ✅ | ✅ | ✅ | ❌ |
| SuperGrok | OAuth-based xAI | ❌ | ✅ | ❌ | ❌ | ❌ |
| Amazon Bedrock | AWS-hosted models | ✅ | ✅ | ✅ | ❌ | ❌ |
| Azure OpenAI | Microsoft-hosted OpenAI | ✅ | ✅ | ✅ | ✅ | ❌ |
| GitHub Copilot | Copilot subscription | ✅ | ✅ | ✅ | ✅ | ❌ |
| OpenRouter | Aggregator | ✅ | ✅ | ✅ | ✅ | ❌ |
| Cloudflare AI Gateway | Cloudflare-hosted | ✅ | ✅ | ✅ | ❌ | ❌ |
| Vercel AI Gateway | Vercel-hosted | ❌ | ✅ | ✅ | ❌ | ❌ |
| DeepSeek | Direct API | ✅ | ✅ | ✅ | ✅ | ❌ |
| Mistral | Direct API | ✅ | ✅ | ✅ | ✅ | ❌ |
| Groq | Fast inference | ✅ | ✅ | ✅ | ✅ | ❌ |
| Cerebras | Fast inference | ✅ | ✅ | ✅ | ❌ | ❌ |
| Fireworks | Serverless inference | ✅ | ✅ | ❌ | ✅ | ❌ |
| Together AI | Serverless inference | ✅ | ✅ | ✅ | ✅ | ❌ |
| Hugging Face | Model hub | ✅ | ✅ | ✅ | ✅ | ❌ |
| NVIDIA | NIM/NGC | ✅ | ✅ | ✅ | ❌ | ❌ |
| Ollama | Local models | ✅ | ✅ | ✅ | ✅ | ✅ |
| LM Studio | Local models | ✅ | ✅ | ✅ | ✅ | ✅ |
| vLLM | Local models | ✅ | ✅ | ✅ | ❌ | ❌ |
| LiteLLM | Proxy/gateway | ❌ | ✅ | ✅ | ❌ | ❌ |
| llama.cpp | Local models | ✅ | ✅ | ❌ | ❌ | ❌ |
| SiliconFlow | Chinese provider | ✅ | ❌ | ❌ | ❌ | ❌ |
| GMI Cloud | GPU cloud | ✅ | ❌ | ❌ | ❌ | ❌ |
| CoreWeave | GPU cloud | ✅ | ❌ | ❌ | ❌ | ❌ |
| Sakana AI | Japanese provider | ✅ | ❌ | ❌ | ❌ | ❌ |
| Cursor | Cursor subscription | ❌ | ✅ | ❌ | ✅ | ❌ |
| GitLab Duo | GitLab subscription | ❌ | ✅ | ❌ | ❌ | ❌ |
| Devin | Devin subscription | ❌ | ✅ | ❌ | ❌ | ❌ |
| Kimi Code | Kimi coding plan | ❌ | ✅ | ❌ | ✅ | ❌ |
| Moonshot | Moonshot API | ❌ | ✅ | ✅ | ✅ | ❌ |
| MiniMax | MiniMax coding plan | ❌ | ✅ | ✅ | ✅ | ❌ |
| Alibaba Coding Plan | Alibaba coding | ❌ | ✅ | ✅ | ✅ | ❌ |
| Qwen Portal / Z.AI / Zhipu | Qwen/ZAI coding | ❌ | ✅ | ✅ | ✅ | ❌ |
| Xiaomi MiMo | Xiaomi models | ❌ | ✅ | ❌ | ❌ | ❌ |
| Qianfan | Baidu Qianfan | ❌ | ✅ | ✅ | ❌ | ❌ |
| Umans | Umans coding plan | ❌ | ✅ | ❌ | ❌ | ❌ |
| NanoGPT | NanoGPT | ❌ | ✅ | ❌ | ❌ | ❌ |
| Venice | Venice | ❌ | ✅ | ✅ | ❌ | ❌ |
| Kilo | Kilo | ❌ | ✅ | ❌ | ❌ | ❌ |
| ZenMux | ZenMux | ❌ | ✅ | ❌ | ❌ | ❌ |
| OpenCode Go / Zen | OpenCode plans | ❌ | ✅ | ✅ | ✅ | ❌ |
| Baseten | Serverless | ✅ | ✅ | ✅ | ❌ | ❌ |
| Novita | Novita | ❌ | ✅ | ✅ | ❌ | ❌ |
| Synthetic | Synthetic | ❌ | ✅ | ✅ | ❌ | ❌ |
| 302ai | 302.ai | ❌ | ❌ | ❌ | ✅ | ❌ |
| Cortecs | Cortecs | ❌ | ❌ | ❌ | ✅ | ❌ |
| Scaleway | Scaleway | ❌ | ❌ | ❌ | ✅ | ❌ |
| StackIt | StackIt | ❌ | ❌ | ❌ | ✅ | ❌ |
| Firmware | Firmware | ❌ | ❌ | ❌ | ✅ | ❌ |
| Chutes | Chutes | ❌ | ❌ | ✅ | ❌ | ❌ |
| Featherless | Featherless | ❌ | ❌ | ✅ | ❌ | ❌ |
| Longcat | Longcat | ❌ | ❌ | ✅ | ❌ | ❌ |
| Arcee | Arcee | ❌ | ❌ | ✅ | ❌ | ❌ |
| Cohere | Cohere | ❌ | ❌ | ✅ | ❌ | ❌ |
| Meta (direct) | Meta Model API / Muse | ❌ | ✅ | ✅ | ✅ | ❌ |
| OpenAI-compatible (custom) | Any OpenAI-compatible endpoint | ✅ | ✅ | ✅ | ✅ | ✅ |
| Custom provider config | Define custom providers in config | ✅ | ✅ | ✅ | ✅ | ✅ |
| Model roles / routing | Route work by intent (default, smol, slow, plan, etc.) | ❌ | ✅ | ❌ | ✅ | ❌ |
| Fallback chains | Per-role or per-model retry chains | ❌ | ✅ | ❌ | ❌ | ❌ |
| Round-robin credentials | Rotate API keys per provider | ❌ | ✅ | ❌ | ❌ | ❌ |
| Path-scoped models | Scope models to project paths | ❌ | ✅ | ❌ | ❌ | ❌ |
| Multi-account switching | Switch between auth accounts | ❌ | ❌ | ❌ | ✅ | ❌ |
| Model variants | Per-model request variants | ✅ | ❌ | ❌ | ❌ | ❌ |
| Model cost tracking | Per-model input/output/cache cost | ✅ | ✅ | ✅ | ✅ | ✅ |
| Model capability metadata | Context window, output limits, capabilities | ✅ | ✅ | ✅ | ✅ | ✅ |
| Disabled models/providers | Mark models as disabled | ✅ | ✅ | ✅ | ✅ | ✅ |
| Provider auth via OAuth | OAuth login flow for providers | ✅ | ✅ | ✅ | ✅ | ✅ |
| Headless / no-browser auth | Auth without local browser | ❌ | ❌ | ❌ | ✅ | ❌ |
| Scriptable auth (print-auth-url, callback-url) | Two-step auth for remote/SSH | ❌ | ❌ | ❌ | ✅ | ❌ |
| Extra request body fields | Inject custom fields into API requests | ❌ | ❌ | ❌ | ✅ | ❌ |

## 4. Tools - File Operations

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Read file | Read file contents | ✅ | ✅ | ✅ | ✅ | ✅ |
| Write file | Create or overwrite files | ✅ | ✅ | ✅ | ✅ | ✅ |
| Edit file (str_replace / patch) | String replacement editing | ✅ | ✅ | ✅ | ✅ | ✅ |
| Multi-edit | Multiple edits in one call | ❌ | ❌ | ❌ | ✅ | ❌ |
| Apply patch | Apply unified diff patches | ✅ | ❌ | ❌ | ✅ | ❌ |
| Hashline edit | Content-hash anchored editing | ❌ | ✅ | ❌ | ❌ | ❌ |
| AST edit | Structural rewrites via ast-grep | ❌ | ✅ | ❌ | ❌ | ❌ |
| AST grep | Structural code queries | ❌ | ✅ | ❌ | ❌ | ❌ |
| Glob / file discovery | Find files by glob pattern | ✅ | ✅ | ❌ | ❌ | ❌ |
| LS / directory listing | List directory contents | ❌ | ❌ | ❌ | ✅ | ❌ |
| Grep / content search | Regex search across files | ✅ | ✅ | ✅ | ✅ | ✅ |
| Agent grep | Grep with file structure metadata | ❌ | ❌ | ❌ | ✅ | ❌ |
| Read summarized snippets | File reads return summaries, not full content | ❌ | ✅ | ❌ | ❌ | ❌ |
| Read selector | Smart file section selection | ❌ | ✅ | ❌ | ❌ | ❌ |
| Read SQLite | Read SQLite databases | ❌ | ✅ | ❌ | ❌ | ❌ |
| Read archives | Read files from archives (zip, tar, etc.) | ❌ | ✅ | ❌ | ❌ | ❌ |
| Read PDFs | Read PDF files | ❌ | ✅ | ✅ | ✅ | ❌ |
| Read notebooks (Jupyter) | Read .ipynb files | ❌ | ✅ | ❌ | ❌ | ❌ |
| Read URLs / remote | Read content from URLs | ✅ | ✅ | ✅ | ✅ | ❌ |
| Read SSH paths | Read files via SSH | ❌ | ✅ | ❌ | ❌ | ❌ |
| Read internal schemes (pr://, issue://, etc.) | Read from internal URL schemes | ❌ | ✅ | ❌ | ❌ | ❌ |
| Web fetch | Fetch web page content | ✅ | ✅ | ✅ | ✅ | ✅ |
| File watcher | Watch files for changes | ✅ | ❌ | ❌ | ❌ | ❌ |
| Protected files | Prevent writes to certain files | ✅ | ❌ | ❌ | ❌ | ❌ |
| Filesystem ignore rules | Respect .gitignore, etc. | ✅ | ✅ | ❌ | ❌ | ❌ |
| Open file in editor | Open file in external editor | ✅ | ❌ | ❌ | ✅ | ❌ |
| Side panel | Display file/content in side panel | ❌ | ❌ | ❌ | ✅ | ❌ |

## 5. Tools - Code Execution & Runtime

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Bash / shell execution | Run shell commands | ✅ | ✅ | ✅ | ✅ | ✅ |
| PTY shell | Persistent terminal session | ❌ | ✅ | ✅ | ❌ | ❌ |
| Background jobs | Run jobs in background | ✅ | ✅ | ✅ | ✅ | ✅ |
| Python eval (persistent) | Persistent Python kernel | ❌ | ✅ | ❌ | ❌ | ❌ |
| JavaScript eval (persistent) | Persistent JS/Bun worker | ❌ | ✅ | ❌ | ❌ | ❌ |
| Eval tool re-entry | Kernels call back into agent tools | ❌ | ✅ | ❌ | ❌ | ❌ |
| In-process coreutils | Built-in ls, sed, sort, xargs, jq, etc. | ❌ | ✅ | ❌ | ❌ | ❌ |
| In-process ripgrep | Linked ripgrep, no fork/exec | ❌ | ✅ | ❌ | ❌ | ❌ |
| In-process glob/find | Linked glob/find | ❌ | ✅ | ❌ | ❌ | ❌ |
| Embedded bash (brush) | In-process bash engine | ❌ | ✅ | ❌ | ❌ | ❌ |
| Code mode / sandbox | Sandboxed code execution | ✅ | ❌ | ❌ | ❌ | ❌ |

## 6. Tools - Code Intelligence

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| LSP integration | Language Server Protocol operations | ✅ | ✅ | ❌ | ❌ | ❌ |
| LSP diagnostics | Get code diagnostics | ✅ | ✅ | ❌ | ❌ | ❌ |
| LSP navigation | Go to definition, references | ✅ | ✅ | ❌ | ❌ | ❌ |
| LSP symbols | Document/workspace symbols | ✅ | ✅ | ❌ | ❌ | ❌ |
| LSP rename | Rename symbols across workspace | ✅ | ✅ | ❌ | ❌ | ❌ |
| LSP code actions | Quick fixes / refactorings | ✅ | ✅ | ❌ | ❌ | ❌ |
| LSP raw requests | Arbitrary LSP requests | ❌ | ✅ | ❌ | ❌ | ❌ |
| LSP will-rename-files | Update imports on file move | ❌ | ✅ | ❌ | ❌ | ❌ |
| DAP debugger | Debug Adapter Protocol sessions | ❌ | ✅ | ❌ | ❌ | ❌ |
| DAP breakpoints | Set/remove breakpoints | ❌ | ✅ | ❌ | ❌ | ❌ |
| DAP stepping | Step in/over/out | ❌ | ✅ | ❌ | ❌ | ❌ |
| DAP variables | Inspect variables | ❌ | ✅ | ❌ | ❌ | ❌ |
| DAP threads / stack | Inspect threads and call stack | ❌ | ✅ | ❌ | ❌ | ❌ |
| Security scan | Native security review / Codex Security | ❌ | ✅ | ❌ | ❌ | ❌ |

## 7. Tools - Web & Search

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Web search | Search the web | ✅ | ✅ | ✅ | ✅ | ✅ |
| Multi-provider search chain | 20+ search backends | ❌ | ✅ | ✅ | ❌ | ❌ |
| Site-aware extraction | Structured markdown from pages | ❌ | ✅ | ✅ | ❌ | ❌ |
| Code host extraction (GitHub/GitLab) | Structured from code hosts | ❌ | ✅ | ❌ | ❌ | ❌ |
| Package registry extraction | npm, PyPI, crates.io, etc. | ❌ | ✅ | ❌ | ❌ | ❌ |
| Research source extraction | arxiv, semantic scholar | ❌ | ✅ | ❌ | ❌ | ❌ |
| Forum extraction | Stack Overflow, Reddit, HN | ❌ | ✅ | ❌ | ❌ | ❌ |
| Docs extraction | MDN, readthedocs, docs.rs | ❌ | ✅ | ❌ | ❌ | ❌ |
| Security database lookup | NVD, OSV, CISA KEV | ❌ | ✅ | ❌ | ❌ | ❌ |
| Browser tool (Puppeteer/CDP) | Drive headless Chromium | ❌ | ✅ | ✅ | ✅ | ❌ |
| Browser relay extension | Drive existing Chrome tabs | ❌ | ✅ | ❌ | ❌ | ❌ |
| Firefox Agent Bridge | Drive Firefox | ❌ | ❌ | ❌ | ✅ | ❌ |
| Computer use (desktop) | Control host desktop (screenshots, input, AX tree) | ❌ | ✅ | ✅ | ✅ | ❌ |
| Image generation | Generate/edit images via AI | ❌ | ✅ | ✅ | ❌ | ❌ |
| Image inspection / vision | Analyze images with vision model | ❌ | ✅ | ✅ | ❌ | ❌ |
| TTS (text-to-speech) | Generate speech from text | ❌ | ✅ | ✅ | ❌ | ❌ |
| STT (speech-to-text) | Transcribe speech to text | ❌ | ✅ | ✅ | ✅ | ❌ |

## 8. Tools - GitHub / Git

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| GitHub CLI operations | Repo, PR, issues, code search, Actions | ❌ | ✅ | ✅ | ❌ | ❌ |
| GitHub as filesystem | Read PRs/issues as paths | ❌ | ✅ | ❌ | ❌ | ❌ |
| Git operations (diff, hunk, overview) | Read git state | ❌ | ✅ | ✅ | ✅ | ✅ |
| Agentic commit | Auto-split atomic commits | ❌ | ✅ | ❌ | ❌ | ❌ |
| Commit message generation | Generate conventional commit messages | ✅ | ✅ | ❌ | ❌ | ✅ |
| Code review (/review) | Dedicated reviewer subagents | ❌ | ✅ | ❌ | ✅ | ✅ |
| PR checkout | Checkout PR branch | ❌ | ✅ | ❌ | ❌ | ❌ |
| PR diff | Get PR diff | ❌ | ✅ | ❌ | ❌ | ❌ |
| Actions run-watch | Watch GitHub Actions runs | ❌ | ✅ | ❌ | ❌ | ❌ |
| Conflict resolution | Resolve merge conflicts via URLs | ❌ | ✅ | ❌ | ❌ | ❌ |

## 9. Tools - Memory

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Semantic memory (embedding) | Vector-based memory recall | ❌ | ❌ | ✅ | ✅ | ✅ |
| Memory retain | Store durable facts | ❌ | ✅ | ✅ | ✅ | ✅ |
| Memory recall | Search memory bank | ❌ | ✅ | ✅ | ✅ | ✅ |
| Memory reflect | Synthesize answer over memories | ❌ | ✅ | ✅ | ❌ | ✅ |
| Memory edit | Update/forget stored memories | ❌ | ✅ | ✅ | ✅ | ✅ |
| Memory consolidation | Reorganize, dedup, check staleness | ❌ | ❌ | ✅ | ✅ | ✅ |
| Memory sideagent | Dedicated memory extraction agent | ❌ | ❌ | ❌ | ✅ | ❌ |
| Passive memory injection | Auto-inject relevant memories per turn | ❌ | ❌ | ❌ | ✅ | ❌ |
| Memory backends (local, Hindsight, Mnemopi) | Pluggable memory engines | ❌ | ✅ | ✅ | ❌ | ❌ |
| Checkpoint | Mark conversation state for collapse | ❌ | ✅ | ❌ | ❌ | ❌ |
| Rewind | Prune exploratory context | ❌ | ✅ | ❌ | ❌ | ❌ |
| Learn | Capture reusable lessons | ❌ | ✅ | ❌ | ❌ | ❌ |
| Session search | RAG search over previous sessions | ❌ | ❌ | ❌ | ✅ | ❌ |
| Conversation search | Search within current conversation | ❌ | ❌ | ❌ | ✅ | ❌ |

## 10. Tools - Coordination & Planning

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Todo list | Ordered task list with phases | ✅ | ✅ | ❌ | ✅ | ✅ |
| Plan mode | Read-only planning with plan handoff | ✅ | ✅ | ❌ | ✅ | ✅ |
| Ask / question tool | Structured follow-up questions | ✅ | ✅ | ❌ | ❌ | ✅ |
| Skill tool | Invoke named skills | ✅ | ✅ | ✅ | ✅ | ✅ |
| Manage skill | Create/update/delete managed skills | ❌ | ✅ | ✅ | ✅ | ✅ |
| Goal / initiative tool | Set and track goals | ❌ | ❌ | ❌ | ✅ | ❌ |
| Hub tool | Message live agents, supervise jobs | ❌ | ✅ | ❌ | ❌ | ❌ |
| Batch tool | Execute multiple tool calls in one call | ❌ | ❌ | ❌ | ✅ | ❌ |
| Communicate / swarm tool | Agent-to-agent messaging | ❌ | ❌ | ❌ | ✅ | ❌ |
| Debug socket tool | Debug running processes | ❌ | ❌ | ❌ | ✅ | ❌ |
| Jcode docs tool | Access jcode documentation | ❌ | ❌ | ❌ | ✅ | ❌ |

## 11. MCP (Model Context Protocol)

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| MCP stdio servers | Local command-based MCP servers | ✅ | ✅ | ✅ | ✅ | ✅ |
| MCP remote (HTTP/SSE) servers | Remote MCP server support | ✅ | ✅ | ✅ | 🔶 | ✅ |
| MCP OAuth | OAuth for MCP servers | ✅ | ❌ | ❌ | ❌ | ❌ |
| MCP server config (global + project) | Config in global/project files | ✅ | ✅ | ✅ | ✅ | ✅ |
| MCP server timeouts | Startup + request timeouts | ✅ | ✅ | ❌ | ❌ | ❌ |
| MCP server disabled flag | Per-server disable toggle | ✅ | ❌ | ❌ | ❌ | ❌ |
| MCP Claude Code config compat | Read `.claude.json` / `.mcp.json` | ❌ | ✅ | ❌ | ✅ | ❌ |
| MCP Codex config import | Import from Codex config | ❌ | ❌ | ❌ | ✅ | ❌ |
| MCP shared servers | Share MCP servers across sessions | ❌ | ❌ | ❌ | ✅ | ❌ |
| MCP websearch tool | MCP-based web search | ✅ | ❌ | ❌ | ❌ | ❌ |

## 12. Configuration

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Config file (opencode.json/tui.json) | Project-level config | ✅ | ✅ | ✅ | ✅ | ❌ |
| Global config | User-level config | ✅ | ✅ | ✅ | ✅ | ✅ |
| Config via markdown frontmatter | Agent/command/skill config in .md | ✅ | ✅ | ❌ | ❌ | ❌ |
| Environment variable config | ENV-based config | ✅ | ✅ | ✅ | ✅ | ✅ |
| Plugin config | Plugin-defined config sections | ✅ | ✅ | ✅ | ❌ | ❌ |
| Experimental config | Experimental feature flags | ✅ | ❌ | ❌ | ❌ | ❌ |
| Policy / permission config | Authorization policies | ✅ | ❌ | ✅ | ❌ | ❌ |
| Custom themes | User-defined TUI themes | ✅ | ❌ | ❌ | ❌ | ❌ |
| Keybinding config | Custom keybindings | ✅ | ✅ | ❌ | ✅ | ❌ |
| Display config (emoji, alignment) | Control UI display options | ❌ | ❌ | ❌ | ✅ | ❌ |
| System prompt config | Custom system prompts | ✅ | ✅ | ✅ | ✅ | ✅ |
| Append-only context mode | Disable context pruning | ❌ | ✅ | ❌ | ❌ | ❌ |
| Inline tool descriptors | Inline tool descriptions in prompts | ❌ | ✅ | ❌ | ❌ | ❌ |

## 13. CLI / Interface

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Interactive TUI | Terminal user interface | ✅ | ✅ | ✅ | ✅ | ✅ |
| One-shot mode (`-p` / `run`) | Single prompt, then exit | ✅ | ✅ | ✅ | ✅ | ✅ |
| Serve / daemon mode | Background server | ✅ | ❌ | ✅ | ✅ | ❌ |
| Attach / connect to server | Connect to running server | ✅ | ❌ | ✅ | ✅ | ❌ |
| RPC mode | Drive over stdio (NDJSON) | ❌ | ✅ | ❌ | ❌ | ❌ |
| RPC-UI mode | RPC with UI extension frames | ❌ | ✅ | ❌ | ❌ | ❌ |
| ACP mode | Agent Client Protocol for editors | ❌ | ✅ | ✅ | ✅ | ❌ |
| Desktop app | Native desktop application | ✅ | ❌ | ✅ | 🔶 | ❌ |
| Web UI | Browser-based control UI | ✅ | ❌ | ✅ | ❌ | ❌ |
| Control UI / dashboard | Web dashboard | ✅ | ❌ | ✅ | ❌ | ❌ |
| TUI diff viewer | View diffs in terminal | ✅ | ✅ | ❌ | ✅ | ❌ |
| TUI markdown rendering | Render markdown in terminal | ✅ | ✅ | ❌ | ✅ | ❌ |
| TUI mermaid diagrams | Render mermaid inline | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI syntax highlighting | Code syntax highlighting | ✅ | ✅ | ❌ | ✅ | ❌ |
| TUI audio | Audio playback in terminal | ✅ | ❌ | ❌ | ❌ | ❌ |
| TUI notifications | Desktop notifications | ✅ | ✅ | ❌ | ✅ | ❌ |
| TUI animations | UI animations / transitions | ✅ | ✅ | ❌ | ✅ | ❌ |
| Info widgets | Non-intrusive info display | ❌ | ❌ | ❌ | ✅ | ❌ |
| Centered / left alignment | Toggle text alignment | ❌ | ❌ | ❌ | ✅ | ❌ |
| Emoji toggle | Disable emoji globally | ❌ | ❌ | ❌ | ✅ | ❌ |
| Shell completions | bash/zsh/fish completions | ❌ | ✅ | ❌ | ❌ | ❌ |
| Dictation / voice input | Voice input via STT | ❌ | ✅ | ✅ | ✅ | ❌ |
| Print mode | Print output without TUI | ❌ | ✅ | ❌ | ❌ | ❌ |

## 14. Session Management

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Session persistence | Durable conversation history | ✅ | ✅ | ✅ | ✅ | ✅ |
| Session resume | Resume previous sessions | ✅ | ✅ | ✅ | ✅ | ✅ |
| Cross-harness session resume | Resume sessions from other tools | ❌ | ❌ | ❌ | ✅ | ❌ |
| Session list / management | List, delete, manage sessions | ✅ | ✅ | ✅ | ✅ | ✅ |
| Session branching / fork | Branch a session | ❌ | ✅ | ❌ | ❌ | ❌ |
| Session export / share | Export or share session | ✅ | ✅ | ❌ | ❌ | ❌ |
| Session move | Move session between locations | ✅ | ❌ | ❌ | ❌ | ❌ |
| Session context (messages) | Retrieve session message history | ✅ | ✅ | ✅ | ✅ | ✅ |
| Session events (durable SSE) | Durable event stream | ✅ | ❌ | ✅ | ❌ | ❌ |
| Session events (live) | Live instance-wide event stream | ✅ | ❌ | ✅ | ❌ | ❌ |
| Session interrupt | Interrupt active session | ✅ | ✅ | ✅ | ✅ | ✅ |
| Session active status | Check active sessions | ✅ | ❌ | ✅ | ❌ | ❌ |
| Switch agent mid-session | Change agent during session | ✅ | ❌ | ✅ | ❌ | ❌ |
| Switch model mid-session | Change model during session | ✅ | ✅ | ✅ | ✅ | ✅ |
| Session URL scheme | Resume from URL | ❌ | ❌ | ✅ | ❌ | ❌ |
| Session catchup | Reconnect and replay missed messages | ❌ | ❌ | ❌ | ✅ | ❌ |
| Restart snapshot | Snapshot for hot reload | ❌ | ❌ | ❌ | ✅ | ❌ |
| Memorable session names | Name sessions for easy resume | ❌ | ❌ | ❌ | ✅ | ❌ |
| `/fresh` - reset stream state | Clear stale prompt cache without losing transcript | ❌ | ✅ | ❌ | ❌ | ❌ |

## 15. Context Management & Compaction

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Context compaction | Summarize old conversation | ✅ | ✅ | ✅ | ✅ | ✅ |
| Branch summarization | Summarize pruned branches | ✅ | ✅ | ✅ | ✅ | ✅ |
| Streaming compaction | Compact during streaming | ❌ | ✅ | ❌ | ❌ | ❌ |
| Compaction with image tokens | Account for image tokens in compaction | ❌ | ❌ | ✅ | ❌ | ❌ |
| Tool protection during compaction | Preserve tool results from pruning | ❌ | ✅ | ❌ | ❌ | ❌ |
| Message cache | Cache messages for efficient compaction | ❌ | ✅ | ❌ | ❌ | ❌ |
| Pruning strategies | Smart context pruning | ✅ | ✅ | ✅ | ✅ | ✅ |
| Tool output bounding | Limit tool output size in context | ✅ | ❌ | ✅ | ✅ | ✅ |
| Managed tool output files | Temp files for oversized output | ✅ | ❌ | ❌ | ❌ | ❌ |
| Context snapshot | Track context state for delta updates | ✅ | ❌ | ❌ | ❌ | ❌ |
| Append-only context mode | Disable all pruning | ❌ | ✅ | ❌ | ❌ | ❌ |
| Snapcompact (bitmap compression) | Visual context compression | ❌ | ✅ | ❌ | ❌ | ❌ |
| Semantic compression | Compress context semantically | ❌ | ✅ | ❌ | ❌ | ❌ |

## 16. Skills / Commands / Plugins

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Custom skills (SKILL.md) | Define skills in markdown | ✅ | ✅ | ✅ | ✅ | ✅ |
| Custom commands | Define slash commands | ✅ | ✅ | ✅ | ✅ | ✅ |
| Plugin system | Extensible plugin architecture | ✅ | ✅ | ✅ | ❌ | ❌ |
| Plugin SDK | Public SDK for building plugins | ✅ | ✅ | ✅ | ❌ | ❌ |
| Plugin marketplace | Install plugins from marketplace | ❌ | ✅ | ✅ | ❌ | ❌ |
| Plugin hot-reload | Reload plugins without restart | ✅ | ✅ | ✅ | ❌ | ❌ |
| External plugins | Plugins from npm/packages | ✅ | ✅ | ✅ | ❌ | ❌ |
| Slash commands (built-in) | Pre-defined slash commands | ✅ | ✅ | ✅ | ✅ | ✅ |
| Extensibility (TS modules) | Full TS extension API | ❌ | ✅ | ✅ | ❌ | ❌ |
| Multi-format rules inheritance | Read .claude, .cursor, .cline, etc. | ❌ | ✅ | ❌ | ❌ | ❌ |
| Autolearn | Promote lessons into managed skills | ❌ | ✅ | ❌ | ❌ | ❌ |
| Semantic skill injection | Auto-inject skills based on embedding hits | ❌ | ❌ | ❌ | ✅ | ❌ |
| Glossary / translation files | Per-locale glossary files | ✅ | ❌ | ✅ | ❌ | ❌ |

## 17. Integrations / Channels

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Discord | Discord channel integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Telegram | Telegram channel integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| WhatsApp | WhatsApp channel integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Slack | Slack channel integration | ✅ | ❌ | ✅ | ❌ | ❌ |
| Signal | Signal channel integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| iMessage | iMessage channel integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Google Chat | Google Chat integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Microsoft Teams | MS Teams integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Mattermost | Mattermost integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Matrix | Matrix integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| IRC | IRC integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Nostr | Nostr integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Line | LINE integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| SMS | SMS integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Twitch | Twitch integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| QQ Bot | QQ Bot integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Feishu | Feishu integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Webhooks | Webhook integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Nextcloud Talk | Nextcloud Talk integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Synology Chat | Synology Chat integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Zalo | Zalo integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Google Meet | Google Meet integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Zoom Meetings | Zoom integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| MS Teams Meetings | Teams meetings | ❌ | ❌ | ✅ | ❌ | ❌ |
| Voice calls | Voice call integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Collab (live session sharing) | Share live session via relay | ❌ | ✅ | ❌ | ❌ | ❌ |
| Email (notifications) | Email notifications | ❌ | ❌ | ❌ | ✅ | ❌ |
| Gmail tool | Gmail integration for agent | ❌ | ❌ | ❌ | ✅ | ❌ |

## 18. Platform / Device Support

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| macOS | macOS support | ✅ | ✅ | ✅ | ✅ | ✅ |
| Linux | Linux support | ✅ | ✅ | ✅ | ✅ | ✅ |
| Windows | Windows support | ✅ | ✅ | ✅ | ✅ | ✅ |
| Termux | Android Termux support | ❌ | ❌ | ❌ | ✅ | ❌ |
| iOS app | Native iOS application | ❌ | ❌ | ✅ | 🔶 | ❌ |
| Android app | Native Android application | ❌ | ❌ | ✅ | ❌ | ❌ |
| macOS companion app | Native macOS app | ❌ | ❌ | ✅ | ❌ | ❌ |
| Linux companion app | Native Linux app | ❌ | ❌ | ✅ | ❌ | ❌ |
| MLX TTS (macOS) | Apple Silicon TTS | ❌ | ❌ | ✅ | ❌ | ❌ |
| Canvas | HTML canvas presentation | ❌ | ❌ | ✅ | ❌ | ❌ |
| Node pairing | Device node pairing | ❌ | ❌ | ✅ | ❌ | ❌ |
| Bonjour / mDNS | Local network discovery | ❌ | ✅ | ✅ | ❌ | ❌ |
| Camera | Camera access | ❌ | ❌ | ✅ | ❌ | ❌ |
| Screen capture | Screen sharing | ❌ | ❌ | ✅ | ❌ | ❌ |
| File transfer | File transfer to/from devices | ❌ | ❌ | ✅ | ❌ | ❌ |
| Device-pair | Pair mobile devices | ❌ | ❌ | ✅ | ❌ | ❌ |
| Linux canvas | Canvas on Linux | ❌ | ❌ | ✅ | ❌ | ❌ |
| Linux node | Linux device node | ❌ | ❌ | ✅ | ❌ | ❌ |
| CUA computer (cross-platform) | Computer use agent | ❌ | ❌ | ✅ | ❌ | ❌ |
| Power management | Prevent system sleep | ❌ | ✅ | ❌ | ❌ | ❌ |

## 19. Security

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Permission system | Tool-level permissions | ✅ | ✅ | ✅ | ✅ | ✅ |
| Bash destructive gate | Block destructive bash commands | ❌ | ❌ | ❌ | ✅ | ❌ |
| Command risk assessment | Assess risk of shell commands | ❌ | ❌ | ❌ | ✅ | ❌ |
| Permission prompts | Ask before destructive actions | ✅ | ✅ | ✅ | ✅ | ✅ |
| Saved permissions | Remember permission decisions | ✅ | ❌ | ✅ | ❌ | ❌ |
| Pairing / approval | Approve unknown senders | ❌ | ❌ | ✅ | ❌ | ❌ |
| Sandboxing | Tool execution sandboxing | ✅ | ❌ | ✅ | ❌ | ❌ |
| Network policy | Network access controls | ❌ | ❌ | ✅ | ❌ | ❌ |
| Vault / secrets | Secret management | ❌ | ❌ | ✅ | ❌ | ❌ |
| 1Password integration | 1Password secret access | ❌ | ❌ | ✅ | ❌ | ❌ |
| Secret detection | Detect secrets in output | ❌ | ❌ | ❌ | ✅ | ❌ |
| OAuth credential storage | Secure credential storage | ✅ | ✅ | ✅ | ✅ | ❌ |
| Gitleaks ignore | Git secret scanning ignore | ✅ | ❌ | ❌ | ❌ | ❌ |
| Policy / authorization config | Declarative policy config | ✅ | ❌ | ✅ | ❌ | ❌ |

## 20. Telemetry / Observability

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Usage / cost tracking | Track API usage and costs | ✅ | ✅ | ✅ | ✅ | ✅ |
| OpenTelemetry / OTLP | OpenTelemetry export | ✅ | ❌ | ✅ | ❌ | ❌ |
| Prometheus metrics | Prometheus export | ❌ | ❌ | ✅ | ❌ | ❌ |
| Logging | Structured logging | ✅ | ✅ | ✅ | ✅ | ✅ |
| Session logs | Per-session log files | ✅ | ✅ | ✅ | ✅ | ✅ |
| Stats dashboard | Usage statistics UI | ✅ | ✅ | ✅ | ❌ | ❌ |
| Crash handler | Native crash capture | ❌ | ✅ | ❌ | ❌ | ❌ |
| Profiler | Circular buffer profiler / flamegraph | ❌ | ✅ | ❌ | ❌ | ❌ |
| Diagnostics | Diagnostic exports | ❌ | ❌ | ✅ | ❌ | ❌ |
| Cache miss warning | Warn on unexpected cache miss | ❌ | ❌ | ❌ | ✅ | ❌ |
| Cache cold warning | Warn when cache went cold (5 min) | ❌ | ❌ | ❌ | ✅ | ❌ |
| Telemetry worker | Remote telemetry pipeline | ❌ | ❌ | ❌ | ✅ | ❌ |

## 21. i18n / Localization

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Multi-language README | README in multiple languages | ✅ (20+) | ❌ | ❌ | ❌ | ❌ |
| UI i18n | Translated user interface | ✅ | ❌ | ✅ | ❌ | ❌ |
| Glossary files | Per-locale glossary | ✅ | ❌ | ✅ | ❌ | ❌ |
| Translation scripts | Auto-translation tooling | ✅ | ❌ | ❌ | ❌ | ❌ |

## 22. Self-Development / Meta

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Self-dev mode | Agent modifies its own source code | ❌ | ❌ | ❌ | ✅ | ❌ |
| Hot reload after self-dev | Rebuild and reload binary mid-session | ❌ | ❌ | ❌ | ✅ | ❌ |
| Build queue for self-dev | Managed build/test pipeline | ❌ | ❌ | ❌ | ✅ | ❌ |
| Agent self-test | Test own changes | ❌ | ❌ | ❌ | ✅ | ❌ |
| `/reload-plugins` | Hot-reload plugins | ✅ | ✅ | ✅ | ❌ | ❌ |
| `/debug` | Debug tools and reporting | ❌ | ✅ | ✅ | ✅ | ❌ |

## 23. Performance / Architecture

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Rust native core | Performance-critical code in Rust | ❌ | ✅ | ❌ | ✅ | ❌ |
| N-API bindings | Native addon bindings | ❌ | ✅ | ❌ | ❌ | ❌ |
| In-process tools (no fork/exec) | Tools run without spawning processes | ❌ | ✅ | ❌ | ❌ | ❌ |
| Tree-sitter integration | AST parsing via tree-sitter | ❌ | ✅ | ❌ | ❌ | ❌ |
| BPE token counting | Built-in tokenizer | ❌ | ✅ | ❌ | ❌ | ❌ |
| Sixel image rendering | Terminal image display | ❌ | ✅ | ❌ | ❌ | ❌ |
| ANSI-aware text processing | Unicode-aware terminal text | ❌ | ✅ | ❌ | ❌ | ❌ |
| Clipboard access | System clipboard read/write | ❌ | ✅ | ❌ | ❌ | ❌ |
| Process management | Cross-platform process kill/listing | ❌ | ✅ | ❌ | ❌ | ❌ |
| Worktree isolation (APFS/btrfs/zfs/overlayfs) | Filesystem-level worktree clones | ❌ | ✅ | ❌ | ❌ | ❌ |
| Effect framework | Effect-ts based architecture | ✅ | ❌ | ❌ | ❌ | ❌ |
| Turborepo | Monorepo build system | ✅ | ❌ | ❌ | ❌ | ❌ |
| pnpm workspace | pnpm monorepo | ❌ | ❌ | ✅ | ❌ | ❌ |
| Bun runtime | Bun-based runtime | ✅ | ✅ | ❌ | ❌ | ❌ |
| Cargo workspace | Rust monorepo | ❌ | ✅ | ❌ | ✅ | ❌ |
| Bazel build | Bazel monorepo support | ❌ | ✅ | ❌ | ❌ | ❌ |
| Custom terminal (Handterm) | Native terminal for better rendering | ❌ | ❌ | ❌ | ✅ | ❌ |
| High FPS rendering | 1000+ fps TUI rendering | ❌ | ❌ | ❌ | ✅ | ❌ |
| Low RAM footprint | Optimized memory usage | ❌ | ❌ | ❌ | ✅ | ❌ |
| Fast boot | Sub-50ms startup | ❌ | ❌ | ❌ | ✅ | ❌ |

## 24. Deployment / Installation

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Install script (curl) | One-line install | ✅ | ✅ | ✅ | ✅ | ✅ |
| npm install | Install via npm | ✅ | ✅ | ✅ | ❌ | ✅ |
| Homebrew | Install via Homebrew | ✅ | ✅ | ❌ | ✅ | ✅ |
| Scoop (Windows) | Install via Scoop | ✅ | ❌ | ❌ | ❌ | ❌ |
| Choco (Windows) | Install via Chocolatey | ✅ | ❌ | ❌ | ❌ | ❌ |
| Arch Linux (pacman/AUR) | Install via pacman/AUR | ✅ | ❌ | ❌ | ❌ | ❌ |
| Nix flake | Install via Nix | ✅ | ❌ | ❌ | ❌ | ❌ |
| mise | Install via mise | ✅ | ✅ | ❌ | ❌ | ❌ |
| Docker | Docker deployment | ✅ | ✅ | ✅ | ❌ | ✅ |
| Fly.io | Fly.io deployment | ❌ | ❌ | ✅ | ❌ | ❌ |
| From source (cargo build) | Build from source | ❌ | ❌ | ❌ | ✅ | ✅ |
| From source (bun setup) | Build from source | ✅ | ✅ | ❌ | ❌ | ✅ |
| Desktop app download | Pre-built desktop binaries | ✅ | ❌ | ✅ | ❌ | ❌ |
| SST infrastructure | SST-based deployment | ✅ | ❌ | ❌ | ❌ | ❌ |
| Pre-commit hooks | Git pre-commit setup | ❌ | ❌ | ✅ | ❌ | ❌ |

## 25. Ambient / Background

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Heartbeat / ambient mode | Periodic background checks | ❌ | ❌ | ✅ | ✅ | ✅ |
| Cron jobs | Scheduled tasks | ❌ | ❌ | ✅ | ❌ | ✅ |
| Overnight mode | Long-running autonomous work | ❌ | ❌ | ❌ | ✅ | ✅ |
| Background ambient scheduler | Schedule ambient runs | ❌ | ❌ | ❌ | ✅ | ❌ |
| Ambient memory consolidation | Auto-consolidate memories in background | ❌ | ❌ | ❌ | ✅ | ❌ |
| Background directives | Ambient mode directives | ❌ | ❌ | ❌ | ✅ | ❌ |

## 26. Additional / Misc Features

| Feature | Description | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|---|:---:|:---:|:---:|:---:|:---:|
| Time-traveling stream rules (TTSR) | Regex stream injection mid-token | ❌ | ✅ | ❌ | ❌ | ❌ |
| Rule injection surviving compaction | Rules persist through compaction | ❌ | ✅ | ❌ | ❌ | ❌ |
| Autoresearch | Autonomous web research | ❌ | ✅ | ❌ | ❌ | ❌ |
| Autolearn | Auto-promote lessons to skills | ❌ | ✅ | ❌ | ❌ | ❌ |
| Cleanse | Output cleansing / sanitization | ❌ | ✅ | ❌ | ❌ | ❌ |
| Hindsight mental models | Post-session mental model generation | ❌ | ✅ | ❌ | ❌ | ❌ |
| Plugin browser relay | Drive existing browser tabs | ❌ | ✅ | ❌ | ❌ | ❌ |
| Custom keyboard protocol | Kitty keyboard protocol support | ❌ | ✅ | ❌ | ❌ | ❌ |
| Dark/light mode detection | OS appearance detection | ❌ | ✅ | ❌ | ❌ | ❌ |
| Image references in TUI | Display images inline | ❌ | ✅ | ❌ | ❌ | ❌ |
| Gradient highlight | Gradient text highlighting | ❌ | ✅ | ❌ | ❌ | ❌ |
| GitHub ref autocomplete | Autocomplete GitHub refs | ❌ | ✅ | ❌ | ❌ | ❌ |
| Emoji autocomplete | Autocomplete emoji | ❌ | ✅ | ❌ | ❌ | ❌ |
| Internal URL autocomplete | Autocomplete internal:// URLs | ❌ | ✅ | ❌ | ❌ | ❌ |
| Prompt action autocomplete | Autocomplete slash commands | ❌ | ✅ | ❌ | ❌ | ❌ |
| Sponsored discovery | Sponsored content discovery | ❌ | ❌ | ❌ | ✅ | ❌ |
| Agentcard discovery | Agent card-based provider discovery | ❌ | ❌ | ❌ | ✅ | ❌ |
| Hooks system | Pre/post hooks for agent actions | ❌ | ❌ | ❌ | ✅ | ❌ |
| Spawn hook | Hook into agent spawn lifecycle | ❌ | ❌ | ❌ | ✅ | ❌ |
| Config edit notice | Warn when config is edited | ❌ | ❌ | ❌ | ✅ | ❌ |
| Provider doctor | Diagnose provider issues | ❌ | ❌ | ❌ | ✅ | ❌ |
| Auth test | Test provider authentication | ❌ | ❌ | ❌ | ✅ | ❌ |
| Web readability | Web readability extraction | ❌ | ❌ | ✅ | ❌ | ❌ |
| Document extraction | PDF/doc extraction | ❌ | ❌ | ✅ | ❌ | ❌ |
| Video generation | Generate videos via AI | ❌ | ❌ | ✅ | ❌ | ❌ |
| Music generation | Generate music/audio | ❌ | ❌ | ✅ | ❌ | ❌ |
| Image understanding | Vision model image analysis | ❌ | ❌ | ✅ | ❌ | ❌ |
| Media understanding | General media understanding | ❌ | ❌ | ✅ | ❌ | ❌ |
| Diff viewer | View file diffs | ✅ | ✅ | ✅ | ✅ | ✅ |
| Diff language pack | Language-specific diff support | ❌ | ❌ | ✅ | ❌ | ❌ |
| Workboard | Task/work tracking board | ❌ | ❌ | ✅ | ❌ | ❌ |
| Active memory | Active memory management | ❌ | ❌ | ✅ | ❌ | ❌ |
| Memory wiki | Wiki-style memory | ❌ | ❌ | ✅ | ❌ | ❌ |
| Memory LanceDB | LanceDB vector memory | ❌ | ❌ | ✅ | ❌ | ❌ |
| QA lab / channel | QA testing extensions | ❌ | ❌ | ✅ | ❌ | ❌ |
| Logbook | Session logbook | ❌ | ❌ | ✅ | ❌ | ❌ |
| Lobster | Lobster extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Vydra | Vydra extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Raft | Raft consensus extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Beam | Beam extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Buzz | Buzz extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Tlon | Tlon extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Clickclack | Clickclack extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Crabbox | Crabbox sandbox | ❌ | ❌ | ✅ | ❌ | ❌ |
| Comfy (ComfyUI) | ComfyUI integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| FAL | FAL.ai integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Runway | Runway video integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| Pixverse | Pixverse video | ❌ | ❌ | ✅ | ❌ | ❌ |
| Inworld | Inworld TTS | ❌ | ❌ | ✅ | ❌ | ❌ |
| Deepgram | Deepgram STT | ❌ | ❌ | ✅ | ❌ | ❌ |
| Senseaudio | Senseaudio STT | ❌ | ❌ | ✅ | ❌ | ❌ |
| Azure Speech | Azure TTS/STT | ❌ | ❌ | ✅ | ❌ | ❌ |
| Fish Audio Speech | Fish Audio TTS | ❌ | ❌ | ✅ | ❌ | ❌ |
| Voyage (voyageai) | Voyage embeddings | ❌ | ❌ | ✅ | ❌ | ❌ |
| Gradium | Gradium extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Microsoft Foundry | MS Foundry integration | ❌ | ❌ | ✅ | ❌ | ❌ |
| BytePlus | BytePlus models | ❌ | ❌ | ✅ | ❌ | ❌ |
| Volcengine | Volcengine models | ❌ | ❌ | ✅ | ❌ | ❌ |
| Tencent | Tencent models | ❌ | ❌ | ✅ | ❌ | ❌ |
| StepFun | StepFun models | ❌ | ❌ | ✅ | ❌ | ❌ |
| OpenProse | OpenProse extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Oc-Path | OpenClaw path extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| OpenShell | OpenShell extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Copilot proxy | Copilot proxy extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| ClawRouter | Router extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Kilocode | Kilocode extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Migrate Claude | Migration from Claude Code | ❌ | ❌ | ✅ | ❌ | ❌ |
| Migrate Hermes | Migration from Hermes | ❌ | ❌ | ✅ | ❌ | ❌ |
| Policy extension | Policy as extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| Admin HTTP RPC | Admin RPC interface | ❌ | ❌ | ✅ | ❌ | ❌ |
| Diagnostics OTel | OTel diagnostics | ❌ | ❌ | ✅ | ❌ | ❌ |
| Diagnostics Prometheus | Prometheus diagnostics | ❌ | ❌ | ✅ | ❌ | ❌ |
| LLM task | LLM task extension | ❌ | ❌ | ✅ | ❌ | ❌ |
| SGLang | SGLang provider | ❌ | ❌ | ✅ | ❌ | ❌ |
| Llama.cpp | Llama.cpp provider | ❌ | ❌ | ✅ | ❌ | ❌ |
| MNemopi | Local SQLite memory engine | ❌ | ✅ | ❌ | ❌ | ❌ |
| OmpRPC | RPC protocol for omp | ❌ | ✅ | ❌ | ❌ | ❌ |
| RoboMP | Python-based PR review bot | ❌ | ✅ | ❌ | ❌ | ❌ |
| Metaharness | Benchmark runners / Harbor | ❌ | ✅ | ❌ | ❌ | ❌ |
| TypeScript edit benchmark | Edit benchmark suite | ❌ | ✅ | ❌ | ❌ | ❌ |
| Session stats | Session statistics analysis | ❌ | ✅ | ❌ | ❌ | ❌ |
| Provider metadata crate | Provider model metadata | ❌ | ❌ | ❌ | ✅ | ❌ |
| Compaction core | Shared compaction logic | ❌ | ❌ | ❌ | ✅ | ❌ |
| Embedding crate | Local embedding models | ❌ | ❌ | ❌ | ✅ | ❌ |
| Fuzzy matching crate | Fuzzy search | ❌ | ❌ | ❌ | ✅ | ❌ |
| PDF crate | PDF processing | ❌ | ❌ | ❌ | ✅ | ❌ |
| Plan crate | Planning logic | ❌ | ❌ | ❌ | ✅ | ❌ |
| Productivity core | Productivity tracking | ❌ | ❌ | ❌ | ✅ | ❌ |
| Swarm core | Swarm coordination logic | ❌ | ❌ | ❌ | ✅ | ❌ |
| Notification email | Email notification system | ❌ | ❌ | ❌ | ✅ | ❌ |
| Terminal image | Terminal image rendering | ❌ | ❌ | ❌ | ✅ | ❌ |
| Terminal launch | Terminal launch utilities | ❌ | ❌ | ❌ | ✅ | ❌ |
| Update core | Self-update mechanism | ❌ | ❌ | ❌ | ✅ | ❌ |
| Visual debug | Visual debugging TUI | ❌ | ❌ | ❌ | ✅ | ❌ |
| Usage overlay | Usage display overlay | ❌ | ❌ | ❌ | ✅ | ❌ |
| Tool display | Tool call rendering | ❌ | ❌ | ❌ | ✅ | ❌ |
| Account picker | Account selection UI | ❌ | ❌ | ❌ | ✅ | ❌ |
| Session picker | Session selection UI | ❌ | ❌ | ❌ | ✅ | ❌ |
| Permissions UI | Permission prompt UI | ❌ | ❌ | ❌ | ✅ | ❌ |
| Workspace TUI | Workspace management UI | ❌ | ❌ | ❌ | ✅ | ❌ |
| Mermaid TUI | Mermaid diagram rendering | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI animation | TUI animation system | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI style | TUI styling system | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI render | Custom TUI renderer | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI messages | Message rendering | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI markdown | Markdown rendering | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI session picker | Session picker TUI | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI account picker | Account picker TUI | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI workspace | Workspace TUI | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI tool display | Tool call display TUI | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI usage overlay | Usage overlay TUI | ❌ | ❌ | ❌ | ✅ | ❌ |
| TUI visual debug | Visual debug TUI | ❌ | ❌ | ❌ | ✅ | ❌ |

---

## Summary Counts

| Category | opencode | oh-my-pi | openclaw | jcode | spiral |
|---|:---:|:---:|:---:|:---:|:---:|
| Model providers | ~25 | 60+ | ~50 | ~30 | 3 |
| Built-in tools | ~15 | 31 | ~20 | ~30 | 18 |
| Channel integrations | 1 (Slack) | 0 | 20+ | 0 | 0 |
| CLI subcommands | ~10 | ~35 | ~15 | ~15 | 8 |
| Config options | Extensive | Extensive | Extensive | Extensive | Limited |
| Extensions/plugins | Plugin system | Plugin + marketplace | 150+ extensions | N/A | N/A |
| Total features catalogued | ~120 | ~150 | ~200 | ~160 | ~40 |

---

## 23. Unique to Each Harness

### Only in jcode

| Feature | Description |
|---------|-------------|
| Blazing-fast Rust TUI | 27.8 MB RAM / 14 ms first frame / 1000+ fps, custom renderer, low flicker |
| Mermaid inline rendering | Custom `mermaid-rs-renderer`, ~1800× faster, no browser/TS dep |
| Single-server multi-client daemon | `jcode serve` + reconnect-on-reload clients over Unix socket |
| Hot reload (server exec) | Server execs new binary, clients auto-reconnect; `server reload` |
| Self-dev mode | Agent modifies/rebuilds/tests its own source, reloads binary live |
| Agent-native VCS (planned) | Lane-first VCS with draft patches, maintenance packets, anchors |
| Swarm (DAG task graph) | Coordinator + worktree managers, inter-agent DM/broadcast, conflict notify |
| Memory graph + cascade retrieval | Embedding graph, sidecar relevance verify, post-retrieval maintenance |
| Semantic skill injection | Skills auto-injected on embedding hit, no startup loading |
| Agentgrep with structure | Grep returns function displacement + adaptive truncation |
| Side panel + info widgets | Live files/widgets in negative space, mermaid, real-time updates |
| Foreign session resume | Resume codex/claude/opencode/pi sessions where they broke |
| Provider doctor + test coverage | Live E2E provider diagnosis + coverage ledger |
| Multi-account subscription switching | `/account` switch between ChatGPT/Claude subs |
| Cache warm/cold warnings | Warns on Anthropic 5-min cache expiry + unexpected miss |
| Interleaved input (KV-aware) | Sends input without breaking KV cache; Shift+Enter queues |
| Command-risk classification | `command-risk` crate gates destructive shell |
| Lifecycle + spawn hooks | turn_end/start/end, pre_tool gate, post_tool, spawn hook |
| Safety system (2-tier HITL) | Auto-allowed vs requires-permission, notification channels |
| TS SDK / harness API | `@1jehuang/jcode-sdk` over Unix socket |
| Replay sessions/video | Replay saved sessions, export as video |
| Cloud session sync | `cloud sessions` upload/sync/view to cloud storage |
| macOS menubar indicator | Live session count indicator |
| Reboot snapshot | `restart save/restore` window state across reboot |
| Extra-body injection | `extra_body` for backends needing non-standard fields |
| OpenAPI-compatible custom providers | ~34 named profiles + any custom endpoint |
| `extra_body`/stream-idle tuning | Provider edge-case workarounds |

### Only in OpenClaw

| Feature | Description |
|---------|-------------|
| Multi-channel messaging (15+ platforms) | Discord, Telegram, WhatsApp, Slack, Nostr, Synology Chat, Xiaomi, MS Teams, IRC, and more |
| Meeting bot | Google Meet, Zoom, Teams integration with STT + agent consult |
| Canvas (inline HTML widgets) | Agent-facing inline chat widget with pinning, sizing, capabilities |
| Boards/workboard | Widget sandboxing, data binding, action verbs, cron triggers |
| Fleet management | Docker/Podman container orchestration with port allocation |
| Daemon management | systemd, launchd, Windows Task Scheduler |
| Worker/cloud environments | Workspace rsync, remote inference, VNC view-only |
| Proxy capture | HTTP proxy recording for deterministic test fixtures |
| 24-language i18n | Control UI translated into 24 locales |
| ClawHub skill workshop | Proposals, evaluation, quarantine, self-learning |
| Link understanding | Auto-detect and understand links in messages |
| Polls | Poll creation and voting |
| Node host (Android/iOS/macOS) | Mobile device pairing with camera, screen, location, notifications |
| SSRF protection, TLS fingerprint, flood guard | Security infrastructure |
| Gateway server with WebSocket RPC | Full HTTP + WebSocket gateway |
| Operator approval system | Authorization with iOS push delivery |
| Exec approval system | Command approval with timeout and manager |
| Device pairing | Bluetooth/QR pairing with auto-approve |
| Audit system | Recorder, event store, identity resolution |
| Task flow registry | Coordinated multi-step task orchestration |
| Context engine | Delegate, init, registry, quarantine health, runtime settings |
| Pairing system | Setup codes, LAN/Tailscale URL resolution, bootstrap tokens |
| Routing system | Account ID, bindings, channel route targets, peer kind match |
| Model catalog with remote store | Remote overlay, pricing, manifest planner |

### Only in OpenCode

| Feature | Description |
|---------|-------------|
| Git-based snapshot revert | Undo any agent change via git stash, revert/unrevert at any message |
| Plan/Build mode transition | Plan agent creates plan file, build agent executes, plan_exit tool |
| GitHub App agent | Issues, PRs, workflow automation, mock event testing |
| VS Code extension | Editor-embedded agent sessions, auto-install |
| ACP server (IDE integration) | Full ACP with fork, setMode, setModel, profile/usage |
| OpenAPI spec auto-generation | Auto-generated from HTTP API |
| mDNS/Bonjour service discovery | Local network service advertisement |
| Enterprise sharing service | Custom URL sharing with extended storage backends |
| Managed preferences (MDM) | macOS enterprise MDM plist support |
| 9 code formatters | gofmt, mix, prettier, ruff, stylua, nixfmt, gleam, oxfmt, typstfmt |
| Variable substitution in config | `{env:VAR}` and `{file:path}` |
| models.dev registry integration | Fetch model metadata from models.dev |
| Control plane / multi-workspace | Workspace creation, listing, session moving, adapter runtimes |
| SDK & client libraries | Auto-generated TypeScript SDK from OpenAPI spec |
| DB query shell | `opencode db` SQLite shell |
| Session sharing (opncd.ai) | Public share URLs with incremental sync |

### Only in Oh My Pi

| Feature | Description |
|---------|-------------|
| Native Rust acceleration | grep, glob, AST, shell, clipboard, desktop, voice, image, snapcompact, tokens |
| 60+ site-specific web scrapers | GitHub, arXiv, Reddit, YouTube, npm, PyPI, MDN, etc. |
| Multi-language eval (Python/JS/Ruby/Julia) | Persistent kernels with streaming output |
| Browser automation | Headless, CMUX, ARIA snapshots, browser relay, screenshot |
| Snapcompact (bitmap compaction) | Archive context as PNG frames vision models read back |
| AST-level code editing | Structural code editing via Rust AST engine |
| Vibe mode (multi-agent) | Spawn/send/wait/kill/list persistent worker sessions |
| Goals system | Persistent, budgeted goal tracking |
| Autoresearch | Automated experiments with git branch management |
| Cleanse (auto-repair) | Diagnostic-driven bounded repair agents |
| Agentic commit | AI commit messages via map-reduce, split-commit, changelog |
| Hub (agent coordination) | IRC bus, peer messaging, process supervision |
| Internal URL protocols (15+) | omp://, agent://, artifact://, memory://, security://, etc. |
| Mnemopi (full memory system) | Vector index, episodic graph, entities, triples, beam search, polyphonic recall, Weibull decay |
| Hindsight memory backend | Bank, mental models, transcript, retention cache |
| Autolearn (auto skill creation) | Learn from sessions, create/enhance managed skills |
| 80+ shell builtins | bash-compatible shell with 80+ builtins + coreutils |
| Security scanning with SARIF | SARIF import/export, seeded repo, finding validation |
| Live collaboration (E2E encrypted) | AES-256-GCM, relay server, guest replication |
| Metaharness (benchmarks) | Harbor benchmark runner with live dashboard |
| RoboMP (GitHub automation) | Python webhook-driven issue/PR worker with sandbox |
| DAP debugger | Breakpoints, variables, stack traces, disassembly, profiling |
| Checkpoint/rewind | Save investigation checkpoints and rewind to them |
| Markit (document conversion) | PDF, DOCX, EPUB, PPTX, XLSX → markdown |
| Hashline (line-anchored edits) | Hash-based line identification, block resolution, streaming |
| Omptype (schema validation) | ArkType-compatible JIT runtime, JSON Schema emission |
| Auth gateway (account pooling) | HTTP gateway for routing AI provider requests |
| Provider dialects (12+) | Anthropic, Gemini, GLM, Kimi, MiniMax, Qwen3, DeepSeek, etc. |
| Cross-platform isolation (CoW) | APFS, OverlayFS, Btrfs, ZFS, FICLONE, ProjFS, Rcopy |

### Only in Spiral

| Feature | Description |
|---------|-------------|
| ADR-driven feature extraction | Parse Architecture Decision Records for features |
| 4-loop hill climbing architecture | agent → verifier → event → engine loops |
| Engine meta-analysis (self-improvement) | Meta-loop that analyzes and improves the engine |
| Verification loop (LLM-as-judge) | LLM verifies agent output quality |
| ADR section status tracking | Track status of ADR sections |
| Forever/continuous loop mode | `spiral forever` runs continuously |
| Init from ADR | `spiral init` initializes from ADRs |
| Safe mode (read-only) | `--behavior safe` read-only mode |
| run_tests tool | Built-in test runner tool |
| run_lint tool | Built-in linter tool |
| Hierarchical memory (project/session/feature) | Three-tier memory hierarchy |
| Failure pattern memory | Remember failure patterns |
| Live rate/ETA | Real-time rate and ETA in watch dashboard |
| Loop phase tracking | Track loop phases via status.json |
| Custom session IDs | `--session-id` for explicit session identification |
| Process timing per loop | Per-feature, per-loop (agent/verifier/engine) timing breakdown |
| 5 agent modes | normal, plan, bypass, safe, interactive |

---

## Grand Summary

| Dimension | jcode | OpenCode | OpenClaw | Oh My Pi | Spiral |
|-----------|:-----:|:--------:|:--------:|:-------:|:------:|
| **CLI Commands** | 30+ | 28 | 45+ | 35 | 8 |
| **Agent Modes** | 9 | 5 | 8 | 12+ | 5 |
| **Built-in Tools** | 31 | 15 | 40+ | 30+ | 18 |
| **LLM Providers** | ~50 | ~25 | ~60+ | ~75+ | 3 |
| **Memory Features** | 12+ | 7 | 9 | 9+ | 6 |
| **Permission/Security Features** | 10+ | 8 | 17+ | 10+ | 5 |
| **TUI Features** | 20+ | 14 | 14 | 18+ | 8 |
| **Config Features** | 10+ | 10 | 10 | 10 | 3 |
| **MCP Features** | 6+ | 7 | 8 | 8+ | 4 |
| **Git Features** | 5+ | 7 | 4 | 5+ | 6 |
| **Session Features** | 14+ | 10 | 11 | 15+ | 5 |
| **Streaming Features** | 5+ | 5 | 6 | 6 | 1 |
| **Subagent/Task Features** | 9+ | 6 | 7 | 8+ | 1 |
| **Diff/Edit Features** | 6+ | 9 | 7 | 11+ | 4 |
| **Search Features** | 8+ | 7 | 7 | 10+ | 2 |
| **Hook/Event Features** | 6+ | 6 | 6 | 10+ | 1 |
| **Skill/Plugin Features** | 6+ | 8 | 8 | 10+ | 1 |
| **Monitoring Features** | 8+ | 8 | 9 | 10+ | 5 |
| **Auth Features** | 10+ | 7 | 8 | 10+ | 1 |
| **Gateway/Remote** | 8+ | 4 | 9 | 2 | 0 |
| **Channel Features** | 4+ | 1 | 15+ | 0 | 0 |
| **Voice/Media Features** | 6+ | 1 | 10+ | 12+ | 0 |
| **Slash Commands** | ~126 | ~10 | ~20 | 80+ | 12 |
| **Unique Features** | 15+ | 4 | 2 | 8+ | 9 |

### Key Takeaways

**jcode** - The new leader on performance and multi-agent coordination. Blazing-fast Rust TUI (27.8 MB / 14 ms first frame, ~1000 fps), single-server multi-client daemon with hot reload, self-dev mode (agent modifies its own source), graph-based memory with cascade retrieval, DAG-driven swarm coordination with inter-agent messaging, semantic skill injection, provider doctor with live coverage, multi-account subscription switching, and ~50 providers. Best-in-class resource efficiency for scaling multi-session workflows. Weakest areas: no plugin marketplace (self-dev substitutes), no multi-channel chat/voice, no web UI yet (desktop + iOS in progress).

**OpenClaw** - The most feature-complete harness for always-on personal assistance. Richest channel system (15+ platforms), meeting bot, voice sessions, fleet/daemon management, security infrastructure, 24-language UI, ClawHub marketplace.

**OpenCode** - Best for IDE-integrated coding. Cleanest config system, ACP/VS Code integration, git-based revert, plan/build workflow, GitHub App agent, 9 code formatters, models.dev registry, enterprise features, OpenAPI spec generation, control plane.

**Oh My Pi** - Most technically advanced and broadest tool surface. Native Rust acceleration, 75+ providers, 60+ scrapers, multi-language eval, snapcompact compaction, Mnemopi memory, vibe mode, goals, agentic commit, hub, 80+ slash commands, live collab, DAP debugger, cross-platform isolation.

**Spiral** - Smallest feature surface but most autonomous. Unique 4-loop architecture (agent→verifier→event→engine), ADR-driven autonomy, self-improving meta-loop, hierarchical memory with failure patterns, forever mode, built-in test/lint tools. Focused on self-improving autonomous coding rather than interactive assistance.


---

# PART 2: ARCHITECTURE ANALYSIS

# Master Architecture Comparison - opencode, oh-my-pi, openclaw, jcode

> Exhaustive architectural analysis of four AI-agent codebases, written to inform a refactor of the `spiral` repo.
> Generated from direct source inspection (not READMEs).

---

## Table of Contents

1. [opencode](#1-opencode)
2. [oh-my-pi](#2-oh-my-pi)
3. [openclaw](#3-openclaw)
4. [jcode](#4-jcode)
5. [Side-by-Side Comparison](#5-side-by-side-comparison)
6. [Patterns Worth Adopting](#6-patterns-worth-adopting)

---

# 1. opencode

## 1.1 Language & Runtime

- **Language:** TypeScript (strict, ESM `"type": "module"`)
- **Runtime:** Bun (`packageManager: bun@1.3.14`), Node 22+ for some paths
- **Build:** `sst` (Serverless Stack) for infra, `turbo` for monorepo orchestration, `oxlint` for linting
- **Type system:** Heavy use of **Effect** (`effect@4.0.0-beta.83`) - a functional effect system (typed errors, dependency injection via `Layer`, `Context.Service`, `Effect.gen`)

## 1.2 Key Dependencies

| Dependency | Purpose |
|---|---|
| `effect` + `@effect/*` | Core functional runtime: `Layer` DI, `Effect` (typed errors/async), `Schema` (runtime validation), `Stream` (streaming), `@effect/sql-sqlite-bun` (DB) |
| `ai` (Vercel AI SDK `6.0.168`) | Model abstraction layer (`streamText`, `wrapLanguageModel`, `Tool`) |
| `@opencode-ai/llm` (internal) | Custom LLM protocol layer (see 1.5) |
| `drizzle-orm` + `drizzle-kit` | SQLite ORM + migrations |
| `hono` + `hono-openapi` | HTTP server + OpenAPI spec generation |
| `solid-js` + `@solidjs/start` | Web UI (SolidStart meta-framework) |
| `@opentui/*` | Terminal UI (TUI) framework |
| `@lydell/node-pty` | Pseudo-terminal for shell execution |
| `zod` | Schema validation (alongside Effect Schema) |
| `@modelcontextprotocol/sdk` | MCP client |
| `@octokit/rest` | GitHub API |
| `yargs` | CLI argument parsing |
| `remeda` | Functional utility library |
| `@sentry/*` | Error/observability reporting |

## 1.3 Architecture Pattern

**Monorepo + layered monolith with Effect-based dependency injection.**

- **Monorepo** (`packages/*`): ~30 packages split by concern.
- **Layered:** `core` (foundation) → `llm` (model protocol) → `opencode` (application) → `tui`/`ui`/`app`/`desktop` (presentation).
- **DI via Effect `Layer`:** Services are declared as `Context.Service` and composed via `Layer.effect(...)`. This is the single most distinctive architectural decision - everything is a typed service with explicit dependencies.

### Package map

```
packages/
├── core/          # Foundation: DB, config, session, tool, permission, plugin, pty, ripgrep
├── llm/           # Model protocol layer (providers, protocols, routing)
├── opencode/      # Application: agent, session, tool registry, provider, mcp, plugin, server
├── schema/        # Shared schema types
├── protocol/      # Wire protocol
├── plugin/        # Plugin SDK types
├── sdk/ sdk-next/ # Public SDKs
├── server/        # HTTP server
├── tui/           # Terminal UI
├── ui/            # Web UI (Solid)
├── app/           # Web app
├── desktop/       # Electron desktop
├── console/       # Console app
├── cli/           # CLI entry
├── client/        # Client
├── web/           # Web
├── slack/         # Slack integration
├── stats/         # Stats/analytics
├── enterprise/    # Enterprise features
├── function/      # Serverless function
├── identity/      # Auth/identity
├── containers/    # Container support
└── codemode/      # Code mode
```

## 1.4 Core Modules & Responsibilities

| Module | Responsibility |
|---|---|
| `packages/opencode/src/agent/` | Agent definitions, modes, prompts |
| `packages/opencode/src/session/` | Session lifecycle, message storage, compaction, LLM streaming, retry, revert, summary |
| `packages/opencode/src/tool/` | Tool definitions (`read`, `write`, `edit`, `shell`, `grep`, `glob`, `task`, `todo`, `webfetch`, `websearch`, `lsp`, `apply_patch`, `plan`, `question`, `skill`) + `registry.ts` |
| `packages/opencode/src/provider/` | Provider resolution, auth, model status, transform |
| `packages/opencode/src/mcp/` | MCP client, catalog, OAuth |
| `packages/opencode/src/plugin/` | Plugin loader, install, provider plugins |
| `packages/opencode/src/config/` | Config parsing, merging, paths, variables |
| `packages/opencode/src/server/` | HTTP server, auth, events, mdns |
| `packages/opencode/src/storage/` | SQLite storage (Drizzle) |
| `packages/opencode/src/permission/` | Permission system |
| `packages/opencode/src/lsp/` | Language Server Protocol integration |
| `packages/opencode/src/acp/` | Agent Client Protocol (ACP) support |
| `packages/opencode/src/git/` | Git operations |
| `packages/opencode/src/skill/` | Skills |
| `packages/opencode/src/snapshot/` | File snapshots for revert |
| `packages/opencode/src/worktree/` | Git worktrees |

## 1.5 AI Model Interaction

opencode has a **two-layer model abstraction**:

1. **`packages/llm`** - a custom, protocol-agnostic LLM layer. It defines:
   - **Protocols** (`protocols/`): `anthropic-messages`, `bedrock-converse`, `bedrock-event-stream`, `gemini`, `openai-chat`, `openai-compatible-chat`, `openai-responses`. Each protocol is a wire-format adapter.
   - **Providers** (`providers/`): `anthropic`, `openai`, `google`, `azure`, `amazon-bedrock`, `cloudflare`, `github-copilot`, `openrouter`, `xai`, `openai-compatible`.
   - **Routing** (`route/`): `client.ts`, `executor.ts`, `framing.ts`, `protocol.ts`, `endpoint.ts`, `auth.ts` - a routing layer that maps a model request to a provider+protocol+endpoint.
   - **Schema** (`schema/`): canonical `LLMRequest`, `LLMResponse`, `Message`, `ToolDefinition`, `GenerationOptions`, `LLMEvent`.

2. **`packages/opencode/src/session/llm.ts`** - the application-level streaming layer. It uses the Vercel AI SDK's `streamText` + `wrapLanguageModel`, but also has a **native runtime** (`session/llm/native-runtime.ts`, `native-request.ts`) that bypasses the AI SDK and talks to `LLMClient` directly.

**Streaming:** `Effect.Stream<LLMEvent>` - Effect's native streaming. Events flow through `EventV2Bridge` to the UI/TUI.

**Key pattern:** The `LLMClient` is itself an Effect `Service`, injected via `Layer`. Providers are resolved dynamically (`provider.getProvider(model.providerID)`), and each provider exposes a `LanguageModelV3` (AI SDK interface) or a native protocol handler.

## 1.6 Tool Registration & Execution

Tools are defined as `Tool.Def` objects with a **typed schema** (`Effect.Schema` or `zod`):

```ts
interface Def<Parameters, M> {
  id: string
  description: string
  parameters: Parameters          // Effect.Schema decoder
  jsonSchema?: JSONSchema7
  execute(args, ctx): Effect.Effect<ExecuteResult<M>>
  formatValidationError?(error): string
}
```

- **Registry** (`tool/registry.ts`): holds `custom` (plugin-provided) and `builtin` tools. Exposes `ids()`, `all()`, `named()`, `tools(model)`.
- **Execution context** (`Tool.Context`): `sessionID`, `messageID`, `agent`, `abort`, `callID`, `messages`, `metadata()`, `ask()` (permission request).
- **InvalidArgumentsError**: a typed error class whose `message` getter produces model-facing prose ("rewrite the input") - fed back to the model as the tool result.
- **Dynamic descriptions**: `DynamicDescription = (agent) => Effect.Effect<string>` - tool descriptions can vary per agent.

## 1.7 Configuration

- Config is **merged from multiple sources** with array concatenation (`mergeConfigConcatArrays`).
- Uses `jsonc-parser` (`applyEdits`, `modify`) for JSONC config files.
- Config is an Effect `Service` (`Config.Service`), loaded via `config.get()`.
- Paths resolved via `ConfigPaths`, variables via `ConfigVariable`, plugins via `ConfigPlugin`, agents via `ConfigAgent`, commands via `ConfigCommand`.
- `ConfigV1` (in `core`) is the legacy config layer; `Config` (in `opencode`) is the new one - a **migration in progress** (V1 → V2).

## 1.8 State / Session Management

- **SQLite** via Drizzle ORM (`@effect/sql-sqlite-bun`). Tables: `SessionTable`, `PartTable`, `ProjectTable`, `MessageV2`.
- Sessions have `SessionID`, `MessageID`, `PartID` (ULID-based).
- **Message parts** are granular (text, tool call, tool result, file, etc.).
- **Compaction** (`session/compaction.ts`), **overflow** (`session/overflow.ts`), **summary** (`session/summary.ts`), **revert** (`session/revert.ts`), **retry** (`session/retry.ts`).
- **Snapshots** (`snapshot/`) for file revert.
- **Sync** (`sync/schema.ts`) for cross-device sync.
- **Event bus** (`bus/global.ts`) + `EventV2Bridge` for event propagation.

## 1.9 MCP

- `mcp/index.ts`, `mcp/catalog.ts`, `mcp/auth.ts`, `mcp/oauth-provider.ts`, `mcp/oauth-callback.ts`, `mcp/browser.ts`.
- Uses `@modelcontextprotocol/sdk` (patched).
- MCP tools are surfaced through the tool registry as `mcp-websearch` and via `McpCatalog`.

## 1.10 Plugins / Extensions

- **Plugin system** (`plugin/loader.ts`, `plugin/install.ts`, `plugin/meta.ts`): plugins are npm packages or local dirs, resolved to an entrypoint, dynamically imported.
- Plugin kinds: providers, commands, skills, tools.
- `@opencode-ai/plugin` is the plugin SDK.
- `--pure` flag runs without external plugins.
- Provider plugins: `azure`, `cloudflare`, `digitalocean`, `github-copilot`, `openai/codex`, `snowflake-cortex`, `xai`, `modal`.

## 1.11 CLI / UI

- **CLI:** `yargs`-based (`packages/opencode/src/index.ts`), with subcommands: `run`, `generate`, `serve`, `web`, `tui`, `acp`, `mcp`, `agent`, `models`, `providers`, `session`, `db`, `export`, `import`, `attach`, `pr`, `github`, `debug`, `stats`, `upgrade`, `uninstall`, `console`, `plug`.
- **TUI:** `@opentui/*` (custom TUI framework).
- **Web UI:** SolidJS + SolidStart + Tailwind + Vite.
- **Desktop:** Electron.
- **Server:** Hono HTTP server with OpenAPI.

## 1.12 File Operations

- `tool/read.ts`, `tool/write.ts`, `tool/edit.ts`, `tool/apply_patch.ts`, `tool/glob.ts`, `tool/grep.ts`.
- `FSUtil` (in core) for filesystem utilities.
- `Ripgrep` (in core) for grep.
- `Glob` (in core) for globbing.
- `patch/` for patch application.
- `snapshot/` for file snapshots (revert support).

## 1.13 Code Execution

- `tool/shell.ts` - shell execution via `@lydell/node-pty` (PTY) and `ChildProcessSpawner` / `CrossSpawnSpawner`.
- `tool/shell/id.ts`, `tool/shell/prompt.ts` - shell session IDs and prompts.
- `packages/core/src/pty/` - PTY abstraction.

## 1.14 Context Management

- `session/compaction.ts` - context compaction.
- `session/overflow.ts` - context overflow handling.
- `session/summary.ts` - summarization.
- `session/system.ts` - system prompt assembly.
- `session/prompt.ts` - prompt building.
- `session/instruction.ts` - instructions.
- `tool/truncate.ts`, `tool/truncation-dir.ts` - output truncation.
- `util/local-context.ts` - local context.

## 1.15 Unique Architectural Decisions

1. **Effect everywhere** - typed errors, `Layer` DI, `Effect.gen` coroutines, `Effect.Stream` for streaming. This is the defining characteristic.
2. **Custom LLM protocol layer** (`packages/llm`) that abstracts over wire protocols (Anthropic Messages, OpenAI Chat/Responses, Bedrock Converse, Gemini) - not just providers.
3. **Dual LLM runtime** - AI SDK path + native path (`native-runtime.ts`).
4. **V1 → V2 migration** - legacy `core/v1/*` coexists with new `opencode/*` modules.
5. **Message parts** as first-class granular entities (not just whole messages).
6. **Dynamic tool descriptions** per agent.
7. **Typed tool errors** that produce model-facing prose.

## 1.16 Architecture Diagram

```
┌─────────────────────────────────────────────────────────────────────┐
│                        PRESENTATION LAYER                            │
│   TUI (@opentui)   Web UI (Solid)   Desktop (Electron)   CLI (yargs) │
└───────────────┬──────────────────────────────────────────────────────┘
                │  EventV2Bridge (Effect.Stream<LLMEvent>)
┌───────────────▼──────────────────────────────────────────────────────┐
│                    APPLICATION LAYER (packages/opencode)              │
│                                                                       │
│  ┌─────────┐ ┌─────────┐ ┌─────────┐ ┌─────────┐ ┌─────────┐        │
│  │ Session │ │  Agent  │ │  Tool   │ │Provider │ │  MCP    │        │
│  │ (SQLite)│ │ (modes) │ │Registry │ │(resolve)│ │(catalog)│        │
│  └────┬────┘ └────┬────┘ └────┬────┘ └────┬────┘ └────┬────┘        │
│       │           │           │           │           │              │
│  ┌────▼───────────▼───────────▼───────────▼───────────▼────┐        │
│  │              Effect Layer DI (Context.Service)           │        │
│  │   Config │ Permission │ Plugin │ Auth │ Snapshot │ Git   │        │
│  └───────────────────────────┬──────────────────────────────┘        │
└──────────────────────────────┼───────────────────────────────────────┘
                               │
┌──────────────────────────────▼───────────────────────────────────────┐
│                    LLM LAYER (packages/llm)                          │
│                                                                       │
│  ┌──────────────┐   ┌──────────────┐   ┌──────────────┐              │
│  │  Protocols   │   │  Providers   │   │   Routing    │              │
│  │ anthropic    │   │  anthropic   │   │ client/exec  │              │
│  │ openai-chat  │   │  openai      │   │ framing/auth │              │
│  │ openai-resp  │   │  google      │   │ endpoint     │              │
│  │ bedrock      │   │  azure       │   │ protocol     │              │
│  │ gemini       │   │  bedrock     │   │              │              │
│  └──────────────┘   └──────────────┘   └──────────────┘              │
│                                                                       │
│  ┌──────────────────────────────────────────────────────┐            │
│  │  AI SDK (streamText)  +  Native Runtime (LLMClient)  │            │
│  └──────────────────────────────────────────────────────┘            │
└──────────────────────────────┬───────────────────────────────────────┘
                               │
┌──────────────────────────────▼───────────────────────────────────────┐
│                    FOUNDATION LAYER (packages/core)                   │
│   Database (Drizzle/SQLite) │ PTY │ Ripgrep │ Filesystem │ OAuth     │
└───────────────────────────────────────────────────────────────────────┘

Data flow: User → CLI/TUI/Web → Session → Agent → Tool Registry → Tool.execute
           → (optional) LLM → Provider → Protocol → HTTP → Model
           → Stream<LLMEvent> → EventV2Bridge → UI
```

---

# 2. oh-my-pi

## 2.1 Language & Runtime

- **Language:** TypeScript (primary) + **Rust** (native modules) + **Python** (robomp, a separate robot/automation service)
- **Runtime:** Bun (`packageManager: bun@1.3.14`)
- **Build:** Bazel (`MODULE.bazel`, `BUILD.bazel`) + Bun workspaces + `biome` for lint/format
- **Native:** `@napi-rs/cli` for Rust native bindings (`packages/natives`)

## 2.2 Key Dependencies

| Dependency | Purpose |
|---|---|
| `@oh-my-pi/pi-*` (internal, ~15 packages) | Modular internal packages: `pi-agent-core`, `pi-ai`, `pi-catalog`, `pi-coding-agent`, `pi-mnemopi`, `pi-natives`, `pi-tui`, `pi-utils`, `pi-wire`, `snapcompact`, `hashline`, `omptype` |
| `@huggingface/transformers` | Local ML inference |
| `fastembed` + `onnxruntime-node` | Local embeddings |
| `sherpa-onnx` | Local speech (STT/TTS) |
| `mupdf` | PDF parsing |
| `puppeteer-core` | Browser automation |
| `@bufbuild/protobuf` | Protobuf wire format |
| `@opentelemetry/*` | Observability (traces, metrics, logs) |
| `react` + `react-dom` | Web UI (collab-web) |
| `solid-js` | Some UI |
| `ts-morph` | TypeScript AST manipulation |
| `@babel/*` | AST parsing/generation |
| `chart.js` | Charts |
| `ghostty-web` | Terminal web rendering |
| `diff` | Diffing |

## 2.3 Architecture Pattern

**Highly modular monorepo with a "core SDK + thin CLI" split, plus a separate Python service (robomp).**

- **Monorepo** (`packages/*`): ~18 packages.
- **Core SDK** (`packages/agent`, `packages/ai`, `packages/catalog`, `packages/wire`, `packages/utils`) - the reusable engine.
- **Thin CLI** (`packages/coding-agent`) - the CLI that consumes the SDK.
- **Native layer** (`packages/natives`) - Rust via N-API.
- **Python service** (`python/robomp`) - a separate robot/automation agent with its own worker/queue architecture.

### Package map

```
packages/
├── agent/          # Agent loop, compaction, tokenizer, replay-policy
├── ai/             # Model abstraction, dialects, auth-broker, event-stream
├── catalog/        # Model catalog
├── coding-agent/   # CLI + application (the big one)
├── collab-web/     # Web collaboration UI
├── hashline/       # Hashing
├── metaharness/    # Meta harness
├── mnemopi/        # Memory (mnemonic)
├── natives/        # Rust native bindings
├── omptype/        # Type system (zod-like)
├── snapcompact/    # Snapshot compaction
├── stats/          # Stats
├── tui/            # Terminal UI
├── typescript-edit-benchmark/  # Edit benchmark
├── utils/          # Utilities
└── wire/           # Wire protocol
```

## 2.4 Core Modules & Responsibilities

| Module | Responsibility |
|---|---|
| `packages/agent/src/agent.ts` | Agent class (uses agent-loop directly) |
| `packages/agent/src/agent-loop.ts` | Core agent loop (LLM call boundary, tool execution, dialect handling) |
| `packages/agent/src/compaction/` | Compaction (pruning, messages, branch-summarization, streaming compaction) |
| `packages/agent/src/append-only-context.ts` | Append-only context manager |
| `packages/agent/src/tokenizer.ts` | Token counting |
| `packages/agent/src/replay-policy.ts` | Message replay policy |
| `packages/agent/src/thinking.ts` | Thinking/reasoning handling |
| `packages/agent/src/telemetry.ts` | OpenTelemetry spans |
| `packages/ai/src/dialect/` | **Model dialects** (qwen3, harmony, gemma, deepseek, minimax, glm, gemini, anthropic, hermes, kimi, fenced-thinking) |
| `packages/ai/src/auth-broker/` | Auth broker (remote store, server, client, refresher) |
| `packages/ai/src/api-registry.ts` | API registry |
| `packages/coding-agent/src/` | CLI + app: `main.ts`, `cli.ts`, `cursor.ts`, `config.ts`, `sdk.ts` |
| `packages/coding-agent/src/tools/` | Tools (bash, browser, gh-*, image-gen, memory-reflect, checkpoint, debug, sqlite-reader) |
| `packages/coding-agent/src/mcp/` | MCP (client, manager, loader, oauth, smithery, transports) |
| `packages/coding-agent/src/extensibility/` | Extensions, custom-tools, custom-commands, hooks, plugins |
| `packages/coding-agent/src/session/` | Session (messages, memory, workspace, persistence, recovery) |
| `packages/coding-agent/src/edit/` | Edit operations |
| `packages/coding-agent/src/exec/` | Command execution |
| `packages/coding-agent/src/lsp/` | LSP integration |
| `packages/coding-agent/src/dap/` | Debug Adapter Protocol |
| `packages/coding-agent/src/memories/` + `memory-backend/` | Memory |
| `packages/coding-agent/src/mnemopi/` | Mnemonic memory |
| `packages/coding-agent/src/commit/` | Git commit |
| `packages/coding-agent/src/goals/` | Goals |
| `packages/coding-agent/src/plan-mode/` | Plan mode |
| `packages/coding-agent/src/autoresearch/` | Auto research |
| `packages/coding-agent/src/autolearn/` | Auto learning |
| `packages/coding-agent/src/advisor/` | Advisor |
| `packages/coding-agent/src/hindsight/` | Hindsight |
| `packages/coding-agent/src/cleanse/` | Cleanse |
| `packages/coding-agent/src/auto-thinking/` | Auto thinking |
| `packages/coding-agent/src/eval/` | Evaluation |
| `packages/coding-agent/src/export/` | Export |
| `packages/coding-agent/src/irc/` | IRC |
| `packages/coding-agent/src/ssh/` | SSH |
| `packages/coding-agent/src/stt/` + `tts/` | Speech |
| `packages/coding-agent/src/web/` | Web |
| `packages/coding-agent/src/live/` | Live |
| `packages/coding-agent/src/collab/` | Collaboration |
| `packages/coding-agent/src/jsonrpc/` | JSON-RPC |
| `packages/coding-agent/src/discovery/` | Discovery (plugins, extensions) |
| `packages/coding-agent/src/registry/` | Agent lifecycle registry |

## 2.5 AI Model Interaction

oh-my-pi has a **dialect-based model abstraction** - the most distinctive feature.

- **`packages/ai/src/dialect/`** - each model family has a "dialect" that handles its quirks:
  - `anthropic.ts`, `gemini.ts`, `deepseek.ts`, `qwen3.ts`, `glm.ts`, `kimi.ts`, `minimax.ts`, `gemma.ts`, `hermes.ts`, `harmony.ts`, `fenced-thinking.ts`, `thinking.ts`, `xml.ts`, `coercion.ts`, `rendering.ts`, `history.ts`, `demotion.ts`, `owned-stream.ts`.
  - Dialects handle: thinking/reasoning extraction, tool-call encoding (in-band vs native), history rendering, XML parsing, coercion.
- **`streamSimple`** (in `pi-ai`) - the core streaming function.
- **`agent-loop.ts`** - transforms `AgentMessage[]` to `Message[]` only at the LLM call boundary.
- **`auth-broker`** - a separate auth service (server/client) for OAuth token refresh, with a remote store and snapshot cache.
- **`EventStream`** - custom event stream type.

**Key pattern:** The agent loop works with `AgentMessage` throughout, and only converts to provider `Message[]` at the LLM boundary. Dialects handle the messy per-model differences (thinking blocks, tool-call formats).

## 2.6 Tool Registration & Execution

- Tools live in `packages/coding-agent/src/tools/` (bash, browser, gh-*, image-gen, memory-reflect, checkpoint, debug, sqlite-reader, etc.).
- **`capability/`** - capability system (`extension-module`, `hook`).
- **`extensibility/custom-tools/`** - custom tool loader + wrapper.
- **`extensibility/hooks/`** - hooks (loader, runner, tool-wrapper).
- **`extensibility/extensions/`** - extensions (loader, runner, wrapper, model-api, compact-handler, get-commands-handler).
- Tools are normalized via `normalizeTools` in agent-loop.
- `INTENT_FIELD` (from `pi-wire`) - every tool call carries an intent field.

## 2.7 Configuration

- `config.ts` + `config/` subdir: `config-file`, `model-registry`, `model-resolver`, `models-config`, `service-tier`, `settings`.
- **Priority list** for config dirs: `CONFIG_DIR_NAME` → `.claude` → `.codex` → `.gemini` (compatibility with other tools' config).
- `Settings` with `SettingPath`, `SettingValue`, `getDefault`.
- `ModelRegistry`, `resolveCliModel`, `resolveModelRoleValue`, `resolveModelScope`, `ScopedModel` - sophisticated model resolution.
- `serviceTierSettingToTier` - service tier mapping.

## 2.8 State / Session Management

- `session/` subdir: `agent-session.ts`, `messages.ts`, `session-memory.ts`, `session-workspace.ts`, `session-context.ts`, `session-paths.ts`, `session-entries.ts`, `session-maintenance.ts`, `session-handoff.ts`, `turn-persistence.ts`, `turn-recovery.ts`, `streaming-output.ts`, `artifacts.ts`, `yield-queue.ts`, `model-controls.ts`, `indexed-session-storage.ts`, `snapcompact-savings-journal.ts`.
- **`snapcompact`** - snapshot compaction (a dedicated package).
- **`mnemopi`** - mnemonic memory.
- **`memories/`** + `memory-backend/` - memory system.
- **`append-only-context.ts`** - append-only context manager (immutable context).

## 2.9 MCP

- `mcp/` subdir: `client.ts`, `manager.ts`, `loader.ts`, `config.ts`, `json-rpc.ts`, `tool-bridge.ts`, `tool-cache.ts`, `timeout.ts`, `oauth-flow.ts`, `oauth-discovery.ts`, `oauth-credentials.ts`, `smithery-connect.ts`, `smithery-registry.ts`, `smithery-auth.ts`, `transports/`, `startup-events.ts`, `render.ts`, `request-id.ts`.
- **Smithery** integration (MCP server registry).
- Multiple transports.

## 2.10 Plugins / Extensions

- **`extensibility/`** - the extension system:
  - `extensions/` - TypeScript extension modules loaded via native Bun import.
  - `custom-tools/` - custom tools.
  - `custom-commands/` - custom slash commands.
  - `hooks/` - lifecycle hooks.
  - `plugins/` - plugins (bun-git-cache, doctor, git-url, marketplace-auto-update, legacy-pi-compat).
  - `legacy-*` shims - backward compatibility shims (`legacy-pi-ai-shim`, `legacy-pi-coding-agent-shim`, `legacy-pi-tui-shim`, `legacy-typebox`).
- **`discovery/`** - plugin/extension discovery (helpers, omp-extension-roots).
- Extensions expose: `Extension`, `ExtensionAPI`, `ExtensionContext`, `ExtensionFactory`, `ExtensionRuntime`, `RegisteredCommand`, `ToolDefinition`, `ToolInfo`, `MessageRenderer`, `AssistantThinkingRenderer`, `ProviderConfig`.

## 2.11 CLI / UI

- **CLI:** `cli.ts` (18KB) + `cli-commands.ts` (11KB) + `cli/` subdir (args, file-processor, initial-message, session-picker, startup-cwd, extension-flags).
- **TUI:** `packages/tui` + `packages/coding-agent/src/tui/`.
- **Web:** `packages/collab-web` (React) + `python/robomp/web`.
- **Modes:** `modes/` (interactive-mode, print-mode, rpc, setup-version, theme, warp-events).
- **Slash commands:** `slash-commands/`.

## 2.12 File Operations

- `edit/` subdir - edit operations.
- `tools/` - bash, file-recorder, read-format, match-line-format.
- `typescript-edit-benchmark/` - edit benchmarking.

## 2.13 Code Execution

- `exec/exec.ts` - `execCommand`.
- `tools/bash.ts` - bash tool.
- `subprocess/` - subprocess management.
- `dap/` - Debug Adapter Protocol.

## 2.14 Context Management

- `packages/agent/src/compaction/` - extensive compaction (pruning, messages, branch-summarization, compaction-v2-streaming, shake, message-cache, entries, tool-protection, errors, utils).
- `append-only-context.ts` - append-only context.
- `snapcompact` - snapshot compaction.
- `tokenizer.ts` - token counting.
- `cleanse/` - context cleansing.

## 2.15 Unique Architectural Decisions

1. **Dialect system** - per-model-family dialects that handle thinking blocks, tool-call encoding, history rendering, XML parsing. This is the most sophisticated model-abstraction approach of the four.
2. **Core SDK + thin CLI split** - `pi-*` packages are the reusable engine; `coding-agent` is a thin consumer.
3. **Rust native modules** via N-API for performance-critical paths.
4. **Python robomp** - a separate robot/automation service with worker/queue architecture (Docker, proxy server, GitHub events, tasks, sandbox, permissions).
5. **Append-only context** - immutable context manager.
6. **Auth broker** - separate OAuth token refresh service.
7. **Config compatibility** - reads `.claude`, `.codex`, `.gemini` config dirs.
8. **Legacy shims** - extensive backward-compat layer.
9. **OpenTelemetry** - full observability (traces, metrics, logs).
10. **Local ML** - HuggingFace transformers, fastembed, onnxruntime, sherpa-onnx for local inference/embeddings/speech.

## 2.16 Architecture Diagram

```
┌─────────────────────────────────────────────────────────────────────┐
│                    PRESENTATION LAYER                                │
│   TUI (pi-tui)   Web (collab-web/React)   CLI (coding-agent)         │
└───────────────┬──────────────────────────────────────────────────────┘
                │
┌───────────────▼──────────────────────────────────────────────────────┐
│              APPLICATION LAYER (packages/coding-agent)               │
│                                                                       │
│  ┌─────────┐ ┌─────────┐ ┌─────────┐ ┌─────────┐ ┌─────────┐        │
│  │ Session │ │  Tools  │ │   MCP   │ │Extensib.│ │ Config  │        │
│  │(memory) │ │(bash,   │ │(client, │ │(ext,    │ │(model-  │        │
│  │         │ │ browser)│ │ smithery│ │ hooks,  │ │ resolver)│        │
│  └────┬────┘ └────┬────┘ └────┬────┘ │ plugins)│ └────┬────┘        │
│       │           │           │      └────┬────┘      │              │
│  ┌────▼───────────▼───────────▼───────────▼───────────▼────┐        │
│  │              SDK LAYER (pi-* packages)                  │        │
│  │  pi-agent-core │ pi-ai │ pi-catalog │ pi-wire │ pi-utils│        │
│  └───────────────────────────┬──────────────────────────────┘        │
└──────────────────────────────┼───────────────────────────────────────┘
                               │
┌──────────────────────────────▼───────────────────────────────────────┐
│                    AI LAYER (packages/ai)                             │
│                                                                       │
│  ┌──────────────────────────────────────────────────────┐            │
│  │              DIALECTS (per-model-family)             │            │
│  │ anthropic │ gemini │ deepseek │ qwen3 │ glm │ kimi  │            │
│  │ minimax │ gemma │ hermes │ harmony │ fenced-thinking │            │
│  └──────────────────────────────────────────────────────┘            │
│  ┌──────────────┐   ┌──────────────┐   ┌──────────────┐             │
│  │ streamSimple │   │ auth-broker  │   │ EventStream  │             │
│  └──────────────┘   └──────────────┘   └──────────────┘             │
└──────────────────────────────┬───────────────────────────────────────┘
                               │
┌──────────────────────────────▼───────────────────────────────────────┐
│              NATIVE LAYER (packages/natives, Rust/N-API)              │
│   Local embeddings (fastembed/onnx) │ Speech (sherpa-onnx) │ PDF      │
└───────────────────────────────────────────────────────────────────────┘

┌─────────────────────────────────────────────────────────────────────┐
│              PYTHON SERVICE (python/robomp)                          │
│   Worker │ Queue │ Proxy Server │ GitHub Events │ Tasks │ Sandbox    │
└─────────────────────────────────────────────────────────────────────┘

Data flow: User → CLI/TUI/Web → coding-agent → SDK (pi-*) → agent-loop
           → dialect → streamSimple → Model
           → AgentMessage[] → (LLM boundary) → Message[] → provider
```

---

# 3. openclaw

## 3.1 Language & Runtime

- **Language:** TypeScript (ESM)
- **Runtime:** Node.js (`>=22.22.3 <23 || >=24.15.0 <25 || >=25.9.0`)
- **Package manager:** pnpm (`pnpm@11.15.1`)
- **Build:** `tsdown`, `esbuild`, `vite` (UI), `tsx` (dev)
- **Lint:** `oxlint`, `oxfmt`

## 3.2 Key Dependencies

| Dependency | Purpose |
|---|---|
| `@anthropic-ai/sdk` | Anthropic API |
| `openai` | OpenAI API |
| `@google/genai` | Google Gemini API |
| `@mistralai/mistralai` | Mistral API |
| `@modelcontextprotocol/sdk` | MCP |
| `@agentclientprotocol/sdk` | ACP (Agent Client Protocol) |
| `grammy` + `@grammyjs/runner` + `@grammyjs/transformer-throttler` | Telegram bot |
| `express` | HTTP server |
| `ws` | WebSocket |
| `commander` | CLI |
| `croner` | Cron scheduling |
| `kysely` | SQL query builder (SQLite) |
| `sqlite-vec` | Vector search (SQLite extension) |
| `zod` | Schema validation |
| `typebox` | Schema validation (alternative) |
| `@lydell/node-pty` | PTY |
| `playwright-core` | Browser automation |
| `@trycua/cua-driver` | Computer-use agent driver |
| `quickjs-wasi` | Sandboxed JS execution |
| `tree-sitter-bash` + `web-tree-sitter` | Code parsing |
| `@mozilla/readability` | Web content extraction |
| `linkedom` | DOM parsing |
| `chokidar` | File watching |
| `execa` | Process execution |
| `@clack/prompts` + `@clack/core` | Interactive CLI prompts |
| `@earendil-works/pi-tui` | TUI |
| `lit` + `@lit/*` | Web UI (Web Components) |
| `@openclaw/ai` (internal) | AI abstraction |
| `@openclaw/fs-safe` | Safe filesystem |
| `@openclaw/proxyline` | Proxy |
| `@silvia-odwyer/photon-node` | Image processing |
| `clawpdf` | PDF |
| `rastermill` | Image rasterization |
| `node-edge-tts` | TTS |
| `web-push` | Push notifications |
| `qrcode` | QR codes |
| `@homebridge/ciao` | mDNS/Bonjour |
| `jiti` | Runtime TS loading (plugins) |
| `partial-json` | Partial JSON parsing (streaming) |
| `tslog` | Logging |
| `undici` | HTTP client |
| `yaml` | YAML parsing |
| `dotenv` | Env vars |

## 3.3 Architecture Pattern

**Multi-channel AI gateway with a plugin/extension architecture.**

- **Gateway** - a central server that routes messages from multiple channels (Telegram, Discord, WhatsApp, Signal, Slack, etc.) to AI agents.
- **Plugin-based** - `extensions/*` (~100+ extensions) for providers, channels, and capabilities.
- **Monorepo** - `src/` (core) + `packages/*` (shared libs) + `extensions/*` (plugins) + `ui/` (web UI).
- **Node-host / daemon** - runs as a daemon with a gateway server, node hosts, and a control UI.

### Structure map

```
src/                          # Core
├── agents/                   # Agent loop, tools, sessions, subagents, sandbox, harness
├── channels/                 # Channel abstraction (message, turn, transport, plugins)
├── gateway/                  # Gateway server (HTTP, WebSocket, methods, sessions)
├── llm/                      # LLM types, model registry, streaming
├── provider-runtime/         # Provider runtime
├── mcp/                      # MCP
├── plugins/                  # Plugin loader, registry, install
├── plugin-sdk/               # Plugin SDK
├── config/                   # Config (zod schema, defaults)
├── memory/                   # Memory (embeddings, search)
├── memory-host-sdk/          # Memory host SDK
├── sessions/                 # Session store
├── transcripts/              # Transcripts
├── context-engine/           # Context engine
├── skills/                   # Skills
├── tools/                    # Tools
├── commands/                 # Commands
├── cron/                     # Cron
├── daemon/                   # Daemon
├── fleet/                    # Fleet (multi-node)
├── node-host/                # Node host
├── pairing/                  # Device pairing
├── canvas/                   # Canvas
├── boards/                   # Boards
├── hooks/                    # Hooks
├── flows/                    # Flows
├── tasks/                    # Tasks
├── media/                    # Media
├── media-generation/         # Image/video/music generation
├── media-understanding/      # Media understanding
├── image-generation/         # Image generation
├── video-generation/         # Video generation
├── music-generation/         # Music generation
├── tts/                      # TTS
├── realtime-transcription/   # Realtime transcription
├── web/                      # Web
├── web-fetch/                # Web fetch
├── web-search/               # Web search
├── link-understanding/       # Link understanding
├── meeting-bot/              # Meeting bot
├── auto-reply/               # Auto reply
├── routing/                  # Routing
├── security/                 # Security
├── secrets/                  # Secrets
├── audit/                    # Audit
├── state/                    # State
├── status/                   # Status
├── snapshot/                 # Snapshot
├── trajectory/               # Trajectory
├── system-agent/             # System agent
├── worker/                   # Worker
├── interactive/              # Interactive
├── tui/                      # TUI
├── cli/                      # CLI
├── wizard/                   # Setup wizard
├── bootstrap/                # Bootstrap
├── infra/                    # Infra
├── logging/                  # Logging
├── utils/                    # Utils
├── types/                    # Types
├── shared/                   # Shared
├── compat/                   # Compat
├── docs/                     # Docs
├── scripts/                  # Scripts
├── test-helpers/             # Test helpers
└── test-utils/               # Test utils

packages/                     # Shared libs
├── agent-core/               # Agent loop, compaction, session context
├── ai/                       # AI abstraction
├── llm-core/                 # LLM types, validation, event-stream
├── acp-core/                 # ACP
├── gateway-client/           # Gateway client
├── gateway-protocol/         # Gateway protocol
├── markdown-core/            # Markdown
├── media-core/               # Media
├── media-generation-core/    # Media generation
├── media-understanding-common/ # Media understanding
├── memory-host-sdk/          # Memory host SDK
├── model-catalog-core/       # Model catalog
├── net-policy/               # Network policy
├── normalization-core/       # Normalization
├── plugin-package-contract/  # Plugin package contract
├── plugin-sdk/               # Plugin SDK
├── retry/                    # Retry
├── sdk/                      # SDK
└── session-url-contract/     # Session URL contract

extensions/                   # Plugins (~100+)
├── anthropic/ openai/ google/ mistral/ deepseek/ ...  # Providers
├── discord/ telegram/ slack/ whatsapp/ signal/ ...   # Channels
├── browser/ canvas/ codex/ copilot/ ...              # Capabilities
└── ...

ui/                           # Web UI (Lit Web Components)
```

## 3.4 Core Modules & Responsibilities

| Module | Responsibility |
|---|---|
| `src/agents/` | Agent loop, tools, sessions, subagents, sandbox, harness, modes, templates, worktrees |
| `src/channels/` | Channel abstraction: message receive/send, turn execution, transport, plugins, allowlists |
| `src/gateway/` | Gateway server: HTTP/WebSocket, methods registry, session sharing, exec approval, cron notifications |
| `src/llm/` | LLM types, model registry, streaming, OAuth |
| `src/provider-runtime/` | Provider runtime, operation retry |
| `src/mcp/` | MCP |
| `src/plugins/` | Plugin loader, registry, install, update |
| `src/plugin-sdk/` | Plugin SDK (the public API for extensions) |
| `src/config/` | Config (zod schema, defaults, includes, agent-dirs) |
| `src/memory/` | Memory (embeddings, search, curated) |
| `src/context-engine/` | Context engine |
| `src/skills/` | Skills |
| `src/tools/` | Tools |
| `src/commands/` | Commands |
| `src/cron/` | Cron scheduling |
| `src/daemon/` | Daemon lifecycle |
| `src/fleet/` | Multi-node fleet |
| `src/node-host/` | Node host (device pairing) |
| `src/pairing/` | Device pairing |
| `src/canvas/` | Canvas (HTML rendering) |
| `src/boards/` | Boards |
| `src/hooks/` | Hooks |
| `src/flows/` | Flows |
| `src/tasks/` | Tasks |
| `src/media*/` | Media generation/understanding |
| `src/tts/` | TTS |
| `src/security/` | Security (SSRF, sandbox) |
| `src/secrets/` | Secrets |
| `src/audit/` | Audit |
| `src/state/` | State |
| `src/snapshot/` | Snapshot |
| `src/trajectory/` | Trajectory |
| `src/system-agent/` | System agent |
| `src/worker/` | Worker |
| `src/wizard/` | Setup wizard |

## 3.5 AI Model Interaction

- **`packages/llm-core`** - shared LLM type contracts (`types.ts`, `validation.ts`, `event-stream.ts`, `model-contracts/anthropic.ts`).
- **`src/llm/`** - model registry, model-runtime-binding, OAuth, ai-transport-host, streaming.
- **`packages/ai`** - AI abstraction (`@openclaw/ai`).
- **Providers** are **extensions** (`extensions/anthropic`, `extensions/openai`, `extensions/google`, etc.) - each provider is a plugin.
- **Streaming** via `event-stream.ts` (SSE parsing).
- **`partial-json`** for streaming partial JSON.
- **Model registry** (`model-registry.ts`) - dynamic model resolution.
- **OAuth** (`llm/oauth.ts`, `llm/utils/oauth/`) - OAuth flows for providers (openai-chatgpt, anthropic).

**Key pattern:** Providers are plugins (extensions), not hardcoded. The LLM layer is a thin type contract (`llm-core`) + a registry + streaming utilities.

## 3.6 Tool Registration & Execution

- `src/agents/tools/` - tools (conversation-tools, session-status, sessions-search, cron-tool, goal-tools, web-fetch, web-search, image-tool, video-generate, skill-workshop, agent-step, system-agent-tool, mobile-ui-tool).
- `src/tools/` - core tools.
- Tools are registered via the plugin system and the agent harness.
- `src/agents/harness/` - agent harness (task runtime, tool runtime, exec review).
- `src/agents/runtime/` - agent runtime (proxy, internal-hooks).

## 3.7 Configuration

- `src/config/` - zod schema (`zod-schema.*`), defaults, types, includes, agent-dirs, commands, mutation-types, issue-location.
- Config is **zod-validated** with a large schema.
- `config/defaults.ts` - defaults.
- `config/includes.test.ts` - config includes (multi-file config).
- `config/plugin-auto-enable.channels.test.ts` - plugin auto-enable.

## 3.8 State / Session Management

- `src/sessions/` - session store.
- `src/transcripts/` - transcripts.
- `src/state/` - state (schema version 6).
- `src/agents/sessions/` - agent sessions.
- `src/agents/subagents/` - subagents.
- `src/snapshot/` - snapshot.
- `src/trajectory/` - trajectory.
- SQLite via `kysely` + `sqlite-vec` (vector search).
- `src/gateway/sessions-history-http.ts` - session history HTTP.

## 3.9 MCP

- `src/mcp/` - MCP.
- `@modelcontextprotocol/sdk` (1.30.0).
- `extensions/codex/` - Codex MCP projection.
- `src/agents/tools/` - MCP tools surfaced.

## 3.10 Plugins / Extensions

- **The plugin system is the core of openclaw.**
- `src/plugins/` - loader (`loader.ts`, `loader-runtime-load.ts`, `loader-runtime-registry.ts`, `loader-cli-registry.ts`, `loader-cache.ts`), registry, install, update, manifest-registry, runtime-state.
- `src/plugin-sdk/` - the public plugin SDK (a huge surface: `agent-core`, `channel-*`, `provider-*`, `memory-*`, `session-*`, `tool-*`, `tts-*`, `image-generation`, `video-generation`, `music-generation`, `speech`, `sandbox`, `sqlite`, `cron`, `heartbeat`, `web-search`, `web-fetch`, etc.).
- `extensions/*` - ~100+ extensions (providers, channels, capabilities).
- `packages/plugin-package-contract/` - plugin package contract.
- Plugins loaded via `jiti` (runtime TS loading).
- Plugin activation: `loadAndActivateRootPluginRegistry`.

## 3.11 CLI / UI

- **CLI:** `commander`-based (`src/cli/`), with subcommands: `gateway`, `daemon`, `node`, `nodes`, `fleet`, `cron`, `send`, `update`, `capability`, `program`.
- **TUI:** `@earendil-works/pi-tui` + `src/tui/`.
- **Web UI:** `ui/` (Lit Web Components + Vite).
- **Interactive:** `src/interactive/` + `@clack/prompts`.
- **Wizard:** `src/wizard/` (setup wizard).

## 3.12 File Operations

- `@openclaw/fs-safe` - safe filesystem operations.
- `src/agents/tools/` - file tools.
- `src/agents/worktrees/` - git worktrees.
- `src/snapshot/` - snapshots.

## 3.13 Code Execution

- `@lydell/node-pty` - PTY.
- `execa` - process execution.
- `quickjs-wasi` - sandboxed JS execution.
- `src/agents/sandbox/` - sandbox.
- `src/security/` - security (SSRF, sandbox).
- `src/agents/harness/` - exec review.

## 3.14 Context Management

- `src/context-engine/` - context engine.
- `packages/agent-core/` - compaction (`harness/compaction/compaction.ts`, `branch-summarization.ts`), `buildSessionContext`, `estimateContextTokens`, `shouldCompact`, `prepareCompaction`.
- `src/agents/` - context visibility, session context.
- `src/memory/` - memory (embeddings, search).

## 3.15 Unique Architectural Decisions

1. **Multi-channel gateway** - the core abstraction is "channels" (Telegram, Discord, WhatsApp, etc.), not a single CLI. Messages flow through channels → agents.
2. **Everything is a plugin** - providers, channels, capabilities are all extensions.
3. **Plugin SDK** - a massive, well-defined public API surface for extensions.
4. **Node-host / fleet** - multi-node architecture (device pairing, fleet management).
5. **Media generation** - image, video, music generation as first-class tools.
6. **Memory host SDK** - memory with embeddings (sqlite-vec).
7. **Sandbox** - quickjs-wasi for sandboxed execution.
8. **SSRF protection** - `ssrf-dispatcher`, `net-policy`.
9. **Durable delivery** - `channels/turn/durable-delivery.ts`.
10. **Schema versioning** - `schemaVersions: { state: 6, agent: 16 }`.

## 3.16 Architecture Diagram

```
┌─────────────────────────────────────────────────────────────────────┐
│                    CHANNELS (multi-channel ingress)                  │
│  Telegram │ Discord │ WhatsApp │ Signal │ Slack │ Web │ CLI │ TUI   │
└───────────────┬──────────────────────────────────────────────────────┘
                │  inbound messages
┌───────────────▼──────────────────────────────────────────────────────┐
│                    GATEWAY SERVER (src/gateway)                       │
│   HTTP/WebSocket │ Methods Registry │ Session Sharing │ Exec Approval │
└───────────────┬──────────────────────────────────────────────────────┘
                │  turn dispatch
┌───────────────▼──────────────────────────────────────────────────────┐
│                    CHANNEL TURN (src/channels/turn)                   │
│   run-channel-turn │ lifecycle │ durable-delivery │ history-window    │
└───────────────┬──────────────────────────────────────────────────────┘
                │
┌───────────────▼──────────────────────────────────────────────────────┐
│                    AGENT LAYER (src/agents)                          │
│   Agent Loop │ Tools │ Sessions │ Subagents │ Sandbox │ Harness       │
└───────────────┬──────────────────────────────────────────────────────┘
                │
┌───────────────▼──────────────────────────────────────────────────────┐
│                    LLM LAYER (src/llm + packages/llm-core)           │
│   Model Registry │ Streaming │ OAuth │ AI Transport Host              │
└───────────────┬──────────────────────────────────────────────────────┘
                │
┌───────────────▼──────────────────────────────────────────────────────┐
│                    PROVIDERS (extensions/*)                          │
│   anthropic │ openai │ google │ mistral │ deepseek │ ... (plugins)   │
└───────────────────────────────────────────────────────────────────────┘

┌─────────────────────────────────────────────────────────────────────┐
│                    PLUGIN SYSTEM (src/plugins + src/plugin-sdk)      │
│   Loader │ Registry │ Install │ Update │ Manifest │ Runtime State    │
└─────────────────────────────────────────────────────────────────────┘

┌─────────────────────────────────────────────────────────────────────┐
│                    MEMORY (src/memory + sqlite-vec)                  │
│   Embeddings │ Search │ Curated │ Host SDK                            │
└─────────────────────────────────────────────────────────────────────┘

Data flow: Channel → Gateway → Turn → Agent → LLM → Provider (plugin)
           → Stream → Turn → Channel → outbound message
```

---

# 4. jcode

## 4.1 Language & Runtime

- **Language:** Rust (100%)
- **Runtime:** Native binary (compiled), `tokio` async runtime
- **Build:** Cargo workspace (~90 crates)
- **Memory:** `tikv-jemallocator` (optional, tuned for long-running server)
- **Edition:** Rust 2024

## 4.2 Key Dependencies

| Dependency | Purpose |
|---|---|
| `tokio` | Async runtime (fs, io, net, process, rt-multi-thread, signal, sync, time) |
| `futures` + `async-trait` | Async abstractions |
| `reqwest` | HTTP client (rustls-tls, http2, system-proxy) |
| `rustls` | TLS |
| `tokio-tungstenite` | WebSocket |
| `serde` + `serde_json` | Serialization (with `raw_value`) |
| `toml` | TOML config |
| `clap` | CLI (derive) |
| `ratatui` + `crossterm` | TUI |
| `dirs` | Home directory |
| `anyhow` | Error handling |
| `libc` | Unix syscalls (flock) |
| `chrono` | Time |
| `sha2` + `hex` | OAuth (PKCE) |
| `open` | Open URLs in browser |
| `tempfile` | Temp files |
| `tikv-jemallocator` | Memory allocator |
| `windows-sys` | Windows (conditional) |
| `objc2` + `block2` + `global-hotkey` | macOS (conditional) |
| `cosmic-text` + `rustybuzz` + `ttf-parser` + `swash` + `yazi` | Text shaping (desktop) |
| `image` + `png` + `zune-jpeg` | Image processing |
| `compact_str` | Compact strings |
| `unicode-*` | Unicode handling |

## 4.3 Architecture Pattern

**Layered monolith with a Cargo workspace of ~90 crates, split by compile-unit boundaries.**

- **Workspace** - ~90 crates, each a focused module.
- **Layered:** `jcode-base` (foundation) → `jcode-app-core` (application) → `jcode-tui` (presentation) → root crate (CLI + entrypoint).
- **Compile-unit optimization** - crates are split specifically to reduce compile time and peak memory (the `jcode-base` / `jcode-app-core` split "roughly halves" the largest compilation unit).
- **Provider crates** - each provider is a separate crate (`jcode-provider-anthropic`, `jcode-provider-openai`, etc.), with `-runtime` variants that sit downstream of `jcode-base` so provider edits don't rebuild the base spine.

### Crate map (key crates)

```
crates/
├── jcode-base/              # Foundation: provider, auth, config, session, message, memory, mcp, skill
├── jcode-app-core/          # Application core (re-exports jcode-base)
├── jcode-tui/               # Presentation (re-exports jcode-app-core)
├── jcode-core/              # Core utilities (terminal print)
├── jcode-agent-runtime/     # Agent runtime (interrupt signals, soft interrupts)
├── jcode-tool-core/         # Tool core (intent schema, accept_large_output)
├── jcode-tool-types/        # Tool types
├── jcode-provider-core/     # Provider core (failover, selection, transport, pricing)
├── jcode-provider-*/        # Individual providers (anthropic, openai, gemini, bedrock, copilot, cursor, openrouter, antigravity, claude-cli, grok)
├── jcode-provider-*-runtime/ # Provider runtimes (downstream of base)
├── jcode-provider-doctor/   # Provider diagnostics
├── jcode-mcp/               # (in jcode-base/src/mcp)
├── jcode-memory-types/      # Memory types
├── jcode-session-types/     # Session types
├── jcode-message-types/     # Message types
├── jcode-compaction-core/   # Compaction
├── jcode-embedding/         # Embeddings (ONNX)
├── jcode-pdf/               # PDF
├── jcode-fuzzy/             # Fuzzy matching
├── jcode-swarm-core/        # Swarm coordination
├── jcode-plan/              # Plan
├── jcode-overnight-core/    # Overnight tasks
├── jcode-productivity-core/ # Productivity
├── jcode-harness-api/       # Harness API
├── jcode-harness-api-server/ # Harness API server (Unix socket)
├── jcode-sdk/               # SDK
├── jcode-desktop2/          # Desktop
├── jcode-storage/           # Storage
├── jcode-transport/         # Transport
├── jcode-protocol/          # Protocol
├── jcode-telemetry-core/    # Telemetry
├── jcode-logging/           # Logging
├── jcode-command-risk/      # Command risk assessment
├── jcode-config-types/      # Config types
├── jcode-auth-types/        # Auth types
├── jcode-azure-auth/        # Azure auth
├── jcode-notify-email/      # Email notifications
├── jcode-setup-hints/       # Setup hints
├── jcode-update-core/       # Auto-update
├── jcode-terminal-launch/   # Terminal launch
├── jcode-terminal-image/    # Terminal image
├── jcode-render-core/       # Render core
├── jcode-tui-*/             # TUI sub-crates (markdown, messages, mermaid, render, style, anim, etc.)
└── jcode-build-*/           # Build support
```

## 4.4 Core Modules & Responsibilities

| Module | Responsibility |
|---|---|
| `jcode-base/src/provider/` | Provider abstraction: `mod.rs` (MultiProvider), `registry.rs`, `dispatch.rs`, `routing.rs`, `selection.rs`, `failover.rs`, `account_failover.rs`, `models.rs`, `pricing.rs`, `state.rs`, `startup.rs`, individual providers (anthropic, openai, gemini, bedrock, copilot, cursor, openrouter, claude, antigravity, jcode) |
| `jcode-base/src/session/` | Session: `model.rs`, `persistence.rs`, `journal.rs`, `crash.rs`, `maintenance.rs`, `render.rs`, `storage_paths.rs`, `memory_profile.rs`, `load_telemetry.rs` |
| `jcode-base/src/mcp/` | MCP: `client.rs`, `manager.rs`, `pool.rs` (shared pool), `protocol.rs`, `tool.rs`, `schema_cache.rs` |
| `jcode-base/src/memory/` | Memory: `cache.rs`, `pending.rs`, `activity.rs` |
| `jcode-base/src/config/` | Config: `config_file.rs`, `default_file.rs`, `env_overrides.rs`, `change_report.rs`, `display_summary.rs` |
| `jcode-base/src/auth/` | Auth |
| `jcode-base/src/background/` | Background tasks |
| `jcode-base/src/compaction.rs` | Compaction |
| `jcode-base/src/skill/` | Skills |
| `jcode-base/src/prompt/` | Prompts |
| `jcode-base/src/transport/` | Transport |
| `jcode-base/src/gateway/` | Gateway |
| `jcode-base/src/registry.rs` | Server registry (multi-server) |
| `jcode-base/src/bus.rs` | Event bus |
| `jcode-base/src/hooks.rs` | Hooks |
| `jcode-base/src/goal.rs` | Goals |
| `jcode-base/src/plan.rs` | Plan |
| `jcode-base/src/todo.rs` | Todo |
| `jcode-base/src/sidecar.rs` | Memory sidecar |
| `jcode-base/src/embedding.rs` | Embeddings (ONNX) |
| `jcode-base/src/browser.rs` | Browser |
| `jcode-base/src/github.rs` | GitHub |
| `jcode-base/src/gmail.rs` | Gmail |
| `jcode-base/src/telegram.rs` | Telegram |
| `jcode-base/src/claude_live.rs` | Claude live |
| `jcode-base/src/dictation.rs` | Dictation |
| `jcode-base/src/console.rs` | Console |
| `jcode-base/src/secret_input.rs` | Secret input |
| `jcode-base/src/process_memory.rs` | Process memory |
| `jcode-base/src/runtime_memory_log.rs` | Runtime memory log |
| `jcode-base/src/memory_agent.rs` | Memory agent |
| `jcode-base/src/memory_graph.rs` | Memory graph |
| `jcode-base/src/memory_rerank.rs` | Memory rerank |
| `jcode-base/src/memory_judge_metrics.rs` | Memory judge metrics |
| `jcode-base/src/safety.rs` | Safety |
| `jcode-base/src/soft_interrupt_store.rs` | Soft interrupt store |
| `jcode-base/src/stdin_detect.rs` | Stdin detection |
| `jcode-base/src/power_inhibit.rs` | Power inhibit |
| `jcode-base/src/process_title.rs` | Process title |
| `jcode-base/src/login_qr.rs` | Login QR |
| `jcode-base/src/copilot_usage.rs` | Copilot usage |
| `jcode-base/src/subscription_api.rs` | Subscription API |
| `jcode-base/src/subscription_catalog.rs` | Subscription catalog |
| `jcode-base/src/cache_invalidation.rs` | Cache invalidation |
| `jcode-base/src/cache_tracker.rs` | Cache tracker |
| `jcode-base/src/client_input.rs` | Client input |
| `jcode-base/src/generated_image.rs` | Generated image |
| `jcode-base/src/model_pricing.rs` | Model pricing |
| `jcode-base/src/output_style.rs` | Output style |
| `jcode-base/src/platform.rs` | Platform |
| `jcode-base/src/protocol.rs` | Protocol |
| `jcode-base/src/provider_activity.rs` | Provider activity |
| `jcode-base/src/provider_catalog.rs` | Provider catalog |
| `jcode-base/src/session_list_cache.rs` | Session list cache |
| `jcode-base/src/session_metrics.rs` | Session metrics |
| `jcode-base/src/sponsors/` | Sponsors |
| `jcode-base/src/terminal_launch.rs` | Terminal launch |
| `jcode-base/src/usage.rs` | Usage |
| `jcode-base/src/util.rs` | Utilities |
| `jcode-base/src/env.rs` | Env |
| `jcode-base/src/id.rs` | IDs |
| `jcode-base/src/logging.rs` | Logging |
| `jcode-base/src/import.rs` | Import |
| `jcode-base/src/live_tests.rs` | Live tests |

## 4.5 AI Model Interaction

- **`jcode-provider-core`** - provider core: `transport.rs`, `selection.rs`, `failover.rs`, `fallback_pick.rs`, `attempt_tracker.rs`, `auth_mode.rs`, `catalog_refresh.rs`, `fingerprint.rs`, `model_id.rs`, `models.rs`, `openai_schema.rs`, `pricing.rs`, `reasoning.rs`, `retry_after.rs`.
- **`jcode-base/src/provider/`** - the `MultiProvider` abstraction with individual providers.
- **`Provider` trait** - `async_trait`-based, with `complete_simple` for simple completions.
- **`ACTIVE_PROVIDER`** - a process-wide `RwLock<Option<Arc<dyn Provider>>>` for the active provider (used by the memory sidecar).
- **`ProviderRegistry`** - centralizes runtime lookup for provider slots (e.g., OpenRouter vs OpenAI-compatible profiles).
- **Failover** - `account_failover.rs`, `failover.rs`, `fallback_pick.rs` - sophisticated multi-account failover.
- **Streaming** - `EventStream` (from `jcode-provider-core`), `stream_timeout.rs`.
- **Model catalog** - `models_catalog.rs`, `model_catalog_service.rs`, `catalog_scheduler.rs`, `catalog_routes.rs`.

**Key pattern:** Providers are Rust traits (`async_trait`), registered in a `MultiProvider` struct with `RwLock` fields. Failover and account management are first-class. The `ACTIVE_PROVIDER` global allows background helpers (memory sidecar) to reach the active provider.

## 4.6 Tool Registration & Execution

- `jcode-tool-core` - tool core: `intent_schema_property()`, `accept_large_output_schema_property()`, `ensure_intent_in_schema()`.
- **Intent field** - every tool schema gets an `intent` property (why the call is being made) and an `accept_large_output` escape hatch.
- `jcode-tool-types` - `ToolDefinition`, `ToolOutput`.
- Tools are converted to provider definitions centrally (`ensure_intent_in_schema`).
- `jcode-agent-runtime` - `InterruptSignal`, `SoftInterruptMessage`, `SoftInterruptQueue`, `BackgroundToolSignal`, `GracefulShutdownSignal`.

## 4.7 Configuration

- `jcode-base/src/config/` - `config_file.rs`, `default_file.rs`, `env_overrides.rs`, `change_report.rs`, `display_summary.rs`.
- TOML config (`toml` crate).
- Env var overrides (`env_overrides.rs`).
- Config change reporting (`change_report.rs`).

## 4.8 State / Session Management

- `jcode-base/src/session/` - `model.rs`, `persistence.rs`, `journal.rs` (append-only journal with crash recovery), `crash.rs`, `maintenance.rs`, `render.rs`, `storage_paths.rs`, `memory_profile.rs`, `load_telemetry.rs`.
- **Journal-based persistence** - sessions are persisted as append-only JSONL journals (`SessionJournalEntry`), with crash recovery (`salvage_glued_journal_entries` for torn writes).
- **Server registry** - `registry.rs` tracks running servers in `~/.jcode/servers.json` (multi-server architecture).
- **Storage** - `jcode-storage` crate, `storage_paths.rs`.

## 4.9 MCP

- `jcode-base/src/mcp/` - `client.rs`, `manager.rs`, `pool.rs` (shared pool), `protocol.rs`, `tool.rs`, `schema_cache.rs`.
- **Shared MCP pool** - a global pool of MCP server processes shared across all sessions (N sessions × M servers = N×M processes → M processes). Sessions get `McpHandle` clones.
- **Schema cache** - `schema_cache.rs` with `fingerprint_config`.
- **Connect retry cooldown** - 30s cooldown for failed connections.

## 4.10 Plugins / Extensions

- jcode has **no plugin system** in the openclaw/opencode sense. Extensibility is via:
  - **Provider crates** - new providers are added as new crates.
  - **MCP** - external tools via MCP.
  - **Skills** - `skill/` module.
  - **Hooks** - `hooks.rs`.

## 4.11 CLI / UI

- **CLI:** `clap` (derive) - `src/cli/` (args, commands, dispatch, startup, login, auth_test, terminal, acp, debug, proctitle, macos_notification_broker, provider_init, provider_doctor, hot_exec, selfdev, tui_launch, output, account).
- **TUI:** `ratatui` + `crossterm` - `jcode-tui` + `jcode-tui-*` sub-crates (markdown, messages, mermaid, render, style, anim, session-picker, account-picker, permissions, tool-display, usage-overlay, visual-debug, workspace).
- **Desktop:** `jcode-desktop2` (cosmic-text, rustybuzz for text shaping).
- **Harness API:** `jcode-harness-api-server` (Unix socket) + `jcode-sdk` (TypeScript SDK).

## 4.12 File Operations

- `jcode-base/src/storage/` - storage.
- `jcode-base/src/session/storage_paths.rs` - session storage paths.
- `jcode-base/src/import.rs` - import.
- `libc` (flock) - file locking.

## 4.13 Code Execution

- `tokio::process` - process execution.
- `jcode-command-risk` - command risk assessment.
- `jcode-base/src/safety.rs` - safety.
- `jcode-base/src/secret_input.rs` - secret input (PTY).

## 4.14 Context Management

- `jcode-compaction-core` - compaction.
- `jcode-base/src/compaction.rs` - compaction.
- `jcode-base/src/memory/` - memory (cache, pending, activity).
- `jcode-base/src/memory_agent.rs` - memory agent.
- `jcode-base/src/memory_graph.rs` - memory graph.
- `jcode-base/src/memory_rerank.rs` - memory rerank.
- `jcode-embedding` - embeddings (ONNX).
- `jcode-base/src/sidecar.rs` - memory sidecar (separate process for memory operations).

## 4.15 Unique Architectural Decisions

1. **Rust monolith with ~90 crates** - split by compile-unit boundaries for compile-time optimization.
2. **Compile-unit optimization** - crates split specifically to reduce compile time and peak memory (`jcode-base` / `jcode-app-core` split "roughly halves" the largest unit). Provider `-runtime` crates sit downstream so provider edits don't rebuild the base spine.
3. **Per-dependency opt-level pinning** - `[profile.dev.package.ratatui] opt-level = 3` etc. - stable third-party crates are pinned to opt-level 3 even in dev builds to avoid input lag.
4. **Journal-based session persistence** - append-only JSONL with crash recovery (torn-write salvage).
5. **Shared MCP pool** - global MCP server process pool shared across sessions.
6. **Multi-server architecture** - `registry.rs` tracks running servers in `~/.jcode/servers.json`.
7. **Memory sidecar** - a separate process for memory operations (rerank, relevance, extraction).
8. **`ACTIVE_PROVIDER` global** - process-wide handle to the active provider for background helpers.
9. **Intent field on every tool** - every tool call carries an `intent` (why) and `accept_large_output` escape hatch.
10. **jemalloc tuning** - `malloc_conf` with `dirty_decay_ms`, `muzzy_decay_ms`, `narenas` for long-running server.
11. **Swarm coordination** - `jcode-swarm-core`.
12. **Overnight tasks** - `jcode-overnight-core`.
13. **Harness API** - Unix socket bridge for TypeScript SDK.
14. **Provider failover** - multi-account failover, fallback picking, attempt tracking.

## 4.16 Architecture Diagram

```
┌─────────────────────────────────────────────────────────────────────┐
│                    PRESENTATION LAYER                                │
│   TUI (ratatui) │ Desktop (cosmic-text) │ CLI (clap) │ Harness API   │
└───────────────┬──────────────────────────────────────────────────────┘
                │
┌───────────────▼──────────────────────────────────────────────────────┐
│              jcode-tui (presentation crate)                          │
│   re-exports jcode-app-core (which re-exports jcode-base)            │
└───────────────┬──────────────────────────────────────────────────────┘
                │
┌───────────────▼──────────────────────────────────────────────────────┐
│              jcode-app-core (application core)                       │
│   server │ tool │ agent │ swarm │ plan │ overnight │ productivity    │
└───────────────┬──────────────────────────────────────────────────────┘
                │
┌───────────────▼──────────────────────────────────────────────────────┐
│              jcode-base (foundation)                                 │
│                                                                       │
│  ┌─────────┐ ┌─────────┐ ┌─────────┐ ┌─────────┐ ┌─────────┐        │
│  │Provider │ │ Session │ │   MCP   │ │ Memory  │ │ Config  │        │
│  │(Multi-  │ │(journal)│ │(shared  │ │(sidecar)│ │(TOML)   │        │
│  │Provider)│ │         │ │ pool)   │ │         │ │         │        │
│  └────┬────┘ └────┬────┘ └────┬────┘ └────┬────┘ └────┬────┘        │
│       │           │           │           │           │              │
│  ┌────▼───────────▼───────────▼───────────▼───────────▼────┐        │
│  │  auth │ background │ compaction │ skill │ prompt │ bus  │        │
│  └───────────────────────────┬──────────────────────────────┘        │
└──────────────────────────────┼───────────────────────────────────────┘
                               │
┌──────────────────────────────▼───────────────────────────────────────┐
│              PROVIDER CRATES (jcode-provider-*)                      │
│   anthropic │ openai │ gemini │ bedrock │ copilot │ cursor │ ...     │
│   (each a separate crate, with -runtime variants downstream)         │
└───────────────────────────────────────────────────────────────────────┘

┌─────────────────────────────────────────────────────────────────────┐
│              SIDECAR (memory) + SWARM + OVERNIGHT                    │
│   Memory sidecar (rerank/relevance) │ Swarm coordination │ Overnight │
└─────────────────────────────────────────────────────────────────────┘

Data flow: User → TUI/CLI → jcode-tui → jcode-app-core → jcode-base
           → Provider (MultiProvider) → HTTP → Model
           → Stream → TUI
```

---

# 5. Side-by-Side Comparison

## 5.1 Technology Choices

| Dimension | opencode | oh-my-pi | openclaw | jcode |
|---|---|---|---|---|
| **Language** | TypeScript | TypeScript + Rust + Python | TypeScript | Rust |
| **Runtime** | Bun | Bun | Node.js | Native binary (tokio) |
| **Package mgr** | Bun workspaces | Bun + Bazel | pnpm | Cargo |
| **Type system** | Effect (typed errors, DI) | omptype (zod-like) | zod + typebox | Rust type system |
| **Async** | Effect | native async | native async | tokio |
| **DB** | SQLite (Drizzle) | file-based + SQLite | SQLite (kysely + sqlite-vec) | file-based (JSONL journal) |
| **UI** | TUI + Solid web + Electron | TUI + React web | TUI + Lit web | TUI (ratatui) + desktop |
| **CLI** | yargs | custom | commander | clap |
| **Model abstraction** | custom LLM protocol layer | dialect system | thin type contract + plugin providers | Provider trait + MultiProvider |
| **Streaming** | Effect.Stream | EventStream | SSE event-stream | EventStream (tokio) |
| **MCP** | @modelcontextprotocol/sdk | custom + smithery | @modelcontextprotocol/sdk | custom (shared pool) |
| **Observability** | Sentry | OpenTelemetry | tslog | custom telemetry |

## 5.2 Architecture Patterns

| Dimension | opencode | oh-my-pi | openclaw | jcode |
|---|---|---|---|---|
| **Overall** | Layered monolith + Effect DI | Modular monorepo + SDK/CLI split | Multi-channel gateway + plugins | Layered monolith + ~90 crates |
| **Extensibility** | Plugins (npm) | Extensions + hooks + custom tools | Plugins (extensions) | Provider crates + MCP |
| **Provider model** | Protocol + provider layers | Dialects | Plugin extensions | Trait + MultiProvider |
| **Session** | SQLite + message parts | file + snapcompact | SQLite + transcripts | JSONL journal + crash recovery |
| **Context** | compaction + overflow + summary | compaction + append-only | compaction + context-engine | compaction + memory sidecar |
| **Code exec** | node-pty | exec + subprocess | node-pty + quickjs-wasi | tokio::process |
| **Multi-agent** | task tool | agent + robomp | subagents + fleet | swarm + overnight |

## 5.3 PROS and CONS

### opencode

**PROS:**
- Effect gives typed errors, DI, and streaming as first-class - very robust.
- Custom LLM protocol layer is clean and provider-agnostic.
- Message parts granularity is powerful.
- Dual LLM runtime (AI SDK + native) is flexible.
- Strong tool typing with model-facing error prose.

**CONS:**
- Effect is a steep learning curve and heavy abstraction.
- V1 → V2 migration creates complexity.
- Monorepo is large (~30 packages).
- Bun-only runtime limits portability.

### oh-my-pi

**PROS:**
- Dialect system is the most sophisticated model abstraction - handles per-model quirks elegantly.
- Core SDK + thin CLI split is clean and reusable.
- Rust native modules for performance.
- Append-only context is elegant.
- Auth broker is a clean separation.
- Config compatibility with other tools (.claude, .codex, .gemini).

**CONS:**
- Three languages (TS + Rust + Python) increase complexity.
- Bazel + Bun dual build system is heavy.
- Legacy shims add cruft.
- Very large `coding-agent` package (many subdirs).

### openclaw

**PROS:**
- Multi-channel gateway is a unique and powerful abstraction.
- Everything-is-a-plugin is extremely extensible.
- Plugin SDK is well-defined and comprehensive.
- Media generation (image/video/music) as first-class.
- Memory with vector search (sqlite-vec).
- Sandbox (quickjs-wasi) + SSRF protection.

**CONS:**
- Very large surface area (~100+ extensions).
- Node.js runtime (heavier than Bun/Rust).
- Plugin system complexity.
- Schema versioning (state 6, agent 16) suggests migration churn.

### jcode

**PROS:**
- Rust performance and memory safety.
- Compile-unit optimization is sophisticated (per-dependency opt-level pinning).
- Journal-based persistence with crash recovery is robust.
- Shared MCP pool is efficient.
- Memory sidecar is a clean separation.
- Provider failover is first-class.
- Intent field on every tool is a nice UX touch.

**CONS:**
- Rust development velocity is slower.
- ~90 crates is a lot to manage.
- No plugin system (extensibility via crates + MCP only).
- Compile times (mitigated but still present).
- Single-language (no easy scripting for users).

## 5.4 Which Architectural Decisions Are Worth Adopting

### From opencode
1. **Effect-style typed errors + DI** - if the target is TypeScript, Effect (or a lighter equivalent) gives robust error handling and testability.
2. **Custom LLM protocol layer** - abstracting over wire protocols (not just providers) is cleaner than provider-only abstraction.
3. **Message parts granularity** - storing messages as parts (text, tool call, tool result) enables better compaction and rendering.
4. **Typed tool errors with model-facing prose** - `InvalidArgumentsError` with a `message` getter that produces model-facing text.

### From oh-my-pi
1. **Dialect system** - the single most valuable pattern. Per-model-family dialects that handle thinking blocks, tool-call encoding, and history rendering. This is worth adopting in any multi-model agent.
2. **Core SDK + thin CLI split** - separating the reusable engine from the CLI consumer.
3. **Append-only context** - immutable context manager.
4. **Auth broker** - separate OAuth token refresh service.
5. **Config compatibility** - reading other tools' config dirs.

### From openclaw
1. **Channel abstraction** - if the target needs multi-channel (Telegram, Discord, etc.), the channel/turn abstraction is clean.
2. **Plugin SDK** - a well-defined public API for extensions.
3. **Memory with vector search** - sqlite-vec for embeddings.
4. **Sandbox** - quickjs-wasi for sandboxed execution.

### From jcode
1. **Journal-based persistence with crash recovery** - append-only JSONL with torn-write salvage is robust and simple.
2. **Shared MCP pool** - global MCP server process pool shared across sessions (avoids N×M process explosion).
3. **Memory sidecar** - separate process for memory operations.
4. **Provider failover** - multi-account failover, fallback picking, attempt tracking.
5. **Intent field on every tool** - a small but valuable UX improvement.
6. **Compile-unit optimization** - if using Rust, the crate-splitting and per-dependency opt-level pinning patterns are excellent.

---

## Summary Recommendation

For a refactor of `spiral`, the highest-value patterns to adopt, in priority order:

1. **Dialect-based model abstraction** (oh-my-pi) - handles the messy reality of multi-model support.
2. **Effect-style typed errors + DI** (opencode) - if TypeScript, for robustness.
3. **Journal-based session persistence with crash recovery** (jcode) - simple, robust, debuggable.
4. **Shared MCP pool** (jcode) - avoids process explosion.
5. **Core SDK + thin CLI split** (oh-my-pi) - clean separation of concerns.
6. **Message parts granularity** (opencode) - better compaction and rendering.
7. **Typed tool errors with model-facing prose** (opencode) - better model feedback loops.
8. **Append-only context** (oh-my-pi) - elegant context management.
9. **Intent field on every tool** (jcode) - small UX win.
10. **Provider failover** (jcode) - resilience for multi-account setups.
