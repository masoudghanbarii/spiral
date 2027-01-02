# Master Feature Inventory - All Four Harnesses

Exhaustive feature inventory compiled from source-level analysis of opencode, oh-my-pi, openclaw, and jcode repositories. Every tool, CLI subcommand, config option, provider, and capability has been catalogued.

**Legend:** ✅ available · ❌ not available · 🔶 partial / experimental / limited

---

## 1. Core AI / Agent Runtime

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Multi-turn agent loop | Iterative LLM conversation with tool calling | ✅ | ✅ | ✅ | ✅ |
| Streaming responses | Real-time token streaming | ✅ | ✅ | ✅ | ✅ |
| Tool call execution (sequential) | Execute tool calls one at a time | ✅ | ✅ | ✅ | ✅ |
| Tool call execution (parallel) | Execute multiple tool calls concurrently | ✅ | ✅ | ✅ | ✅ |
| Native continuation metadata | Preserve reasoning signatures across turns | ✅ | ❌ | ❌ | ❌ |
| Context epoch management | Baseline system context with compaction boundaries | ✅ | ❌ | ❌ | ❌ |
| Mid-conversation system messages | Inject updated context mid-session | ✅ | ❌ | ❌ | ❌ |
| System context registry | Pluggable context sources with stable keys | ✅ | ❌ | ❌ | ❌ |
| Prompt promotion / admission | Durable input queue with deferred promotion | ✅ | ❌ | ❌ | ❌ |
| Turn interruption | User can interrupt ongoing generation | ✅ | ✅ | ✅ | ✅ |
| Soft interrupt | Interrupt without losing turn state | ❌ | ❌ | ❌ | ✅ |
| Queue mode (all / one-at-a-time) | Control how queued messages are injected | ✅ | ❌ | ❌ | ✅ |
| Interleaved input | Send input while agent is working | ❌ | ❌ | ❌ | ✅ |
| Shift-enter queue send | Send input after turn completes | ❌ | ❌ | ❌ | ✅ |
| Max steps / turn budget | Limit number of agent turns | ✅ | ✅ | ✅ | ✅ |
| Loop limit | Maximum iteration count per session | ✅ | ✅ | ✅ | ✅ |
| Agent loop critical detection | Detect and break tool loops | ❌ | ❌ | ✅ | ❌ |
| Response recovery | Recover from truncated/malformed responses | ❌ | ❌ | ❌ | ✅ |
| Trailing assistant repair | Fix duplicate trailing assistant content | ❌ | ✅ | ❌ | ❌ |

## 2. Agents / Agent Modes

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Built-in build agent | Default full-access dev agent | ✅ | ✅ | ✅ | ✅ |
| Built-in plan agent | Read-only analysis/planning agent | ✅ | ✅ | ❌ | ✅ |
| Custom agents (markdown) | Define agents via `.md` files | ✅ | ✅ | ✅ | ❌ |
| Agent modes (markdown) | Define modes via `.md` files | ✅ | ❌ | ❌ | ❌ |
| Subagent spawning | Fan out to child agents | ✅ | ✅ | ✅ | ✅ |
| Subagent typed results | Schema-validated subagent output | ❌ | ✅ | ❌ | ❌ |
| Subagent worktree isolation | Each subagent gets isolated worktree | ❌ | ✅ | ❌ | ❌ |
| Agent Hub (live subagent viewer) | View/manage live subagents | ❌ | ✅ | ❌ | ❌ |
| Advisor model | Second model reviewing every turn | ❌ | ✅ | ❌ | ❌ |
| Vibe mode | Director driving persistent worker sessions | ❌ | ✅ | ❌ | ❌ |
| Swarm (multi-agent in same repo) | Agents collaborate in shared workspace | ❌ | ❌ | ❌ | ✅ |
| Swarm messaging (DM/broadcast) | Agents message each other | ❌ | ❌ | ❌ | ✅ |
| Swarm file-shift notifications | Notify agents of concurrent edits | ❌ | ❌ | ❌ | ✅ |
| Agent-generated swarms | Agent autonomously spawns teammates | ❌ | ❌ | ❌ | ✅ |
| Task tool (parallel fan-out) | Spawn parallel subagent tasks | ✅ | ✅ | ❌ | ✅ |
| General subagent | Built-in complex search/multistep agent | ✅ | ❌ | ❌ | ❌ |
| Triage agent | Built-in triage/dedup agent | ✅ | ❌ | ❌ | ❌ |
| Magic keywords (ultrathink/orchestrate/workflowz) | Prose-triggered specialized behavior | ❌ | ✅ | ❌ | ❌ |
| Reasoning / thinking mode | Extended thinking support | ✅ | ✅ | ✅ | ✅ |
| Auto-thinking effort | Automatic thinking level selection | ❌ | ✅ | ❌ | ✅ |

## 3. Model Provider Support

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Anthropic (Claude) | Direct API | ✅ | ✅ | ✅ | ✅ |
| OpenAI | Direct API | ✅ | ✅ | ✅ | ✅ |
| OpenAI Codex / Responses API | Codex-specific API | ✅ | ✅ | ✅ | ✅ |
| Google Gemini | Direct API | ✅ | ✅ | ✅ | ✅ |
| Google Vertex AI | Enterprise Google | ✅ | ✅ | ✅ | ❌ |
| Google Antigravity | OAuth-based Google | ❌ | ✅ | ❌ | ✅ |
| xAI (Grok) | Direct API | ✅ | ✅ | ✅ | ✅ |
| SuperGrok | OAuth-based xAI | ❌ | ✅ | ❌ | ❌ |
| Amazon Bedrock | AWS-hosted models | ✅ | ✅ | ✅ | ❌ |
| Azure OpenAI | Microsoft-hosted OpenAI | ✅ | ✅ | ✅ | ✅ |
| GitHub Copilot | Copilot subscription | ✅ | ✅ | ✅ | ✅ |
| OpenRouter | Aggregator | ✅ | ✅ | ✅ | ✅ |
| Cloudflare AI Gateway | Cloudflare-hosted | ✅ | ✅ | ✅ | ❌ |
| Vercel AI Gateway | Vercel-hosted | ❌ | ✅ | ✅ | ❌ |
| DeepSeek | Direct API | ✅ | ✅ | ✅ | ✅ |
| Mistral | Direct API | ✅ | ✅ | ✅ | ✅ |
| Groq | Fast inference | ✅ | ✅ | ✅ | ✅ |
| Cerebras | Fast inference | ✅ | ✅ | ✅ | ❌ |
| Fireworks | Serverless inference | ✅ | ✅ | ❌ | ✅ |
| Together AI | Serverless inference | ✅ | ✅ | ✅ | ✅ |
| Hugging Face | Model hub | ✅ | ✅ | ✅ | ✅ |
| NVIDIA | NIM/NGC | ✅ | ✅ | ✅ | ❌ |
| Ollama | Local models | ✅ | ✅ | ✅ | ✅ |
| LM Studio | Local models | ✅ | ✅ | ✅ | ✅ |
| vLLM | Local models | ✅ | ✅ | ✅ | ❌ |
| LiteLLM | Proxy/gateway | ❌ | ✅ | ✅ | ❌ |
| llama.cpp | Local models | ✅ | ✅ | ❌ | ❌ |
| SiliconFlow | Chinese provider | ✅ | ❌ | ❌ | ❌ |
| GMI Cloud | GPU cloud | ✅ | ❌ | ❌ | ❌ |
| CoreWeave | GPU cloud | ✅ | ❌ | ❌ | ❌ |
| Sakana AI | Japanese provider | ✅ | ❌ | ❌ | ❌ |
| Cursor | Cursor subscription | ❌ | ✅ | ❌ | ✅ |
| GitLab Duo | GitLab subscription | ❌ | ✅ | ❌ | ❌ |
| Devin | Devin subscription | ❌ | ✅ | ❌ | ❌ |
| Kimi Code | Kimi coding plan | ❌ | ✅ | ❌ | ✅ |
| Moonshot | Moonshot API | ❌ | ✅ | ✅ | ✅ |
| MiniMax | MiniMax coding plan | ❌ | ✅ | ✅ | ✅ |
| Alibaba Coding Plan | Alibaba coding | ❌ | ✅ | ✅ | ✅ |
| Qwen Portal / Z.AI / Zhipu | Qwen/ZAI coding | ❌ | ✅ | ✅ | ✅ |
| Xiaomi MiMo | Xiaomi models | ❌ | ✅ | ❌ | ❌ |
| Qianfan | Baidu Qianfan | ❌ | ✅ | ✅ | ❌ |
| Umans | Umans coding plan | ❌ | ✅ | ❌ | ❌ |
| NanoGPT | NanoGPT | ❌ | ✅ | ❌ | ❌ |
| Venice | Venice | ❌ | ✅ | ✅ | ❌ |
| Kilo | Kilo | ❌ | ✅ | ❌ | ❌ |
| ZenMux | ZenMux | ❌ | ✅ | ❌ | ❌ |
| OpenCode Go / Zen | OpenCode plans | ❌ | ✅ | ✅ | ✅ |
| Baseten | Serverless | ✅ | ✅ | ✅ | ❌ |
| Novita | Novita | ❌ | ✅ | ✅ | ❌ |
| Synthetic | Synthetic | ❌ | ✅ | ✅ | ❌ |
| 302ai | 302.ai | ❌ | ❌ | ❌ | ✅ |
| Cortecs | Cortecs | ❌ | ❌ | ❌ | ✅ |
| Scaleway | Scaleway | ❌ | ❌ | ❌ | ✅ |
| StackIt | StackIt | ❌ | ❌ | ❌ | ✅ |
| Firmware | Firmware | ❌ | ❌ | ❌ | ✅ |
| Chutes | Chutes | ❌ | ❌ | ✅ | ❌ |
| Featherless | Featherless | ❌ | ❌ | ✅ | ❌ |
| Longcat | Longcat | ❌ | ❌ | ✅ | ❌ |
| Arcee | Arcee | ❌ | ❌ | ✅ | ❌ |
| Cohere | Cohere | ❌ | ❌ | ✅ | ❌ |
| Meta (direct) | Meta Model API / Muse | ❌ | ✅ | ✅ | ✅ |
| OpenAI-compatible (custom) | Any OpenAI-compatible endpoint | ✅ | ✅ | ✅ | ✅ |
| Custom provider config | Define custom providers in config | ✅ | ✅ | ✅ | ✅ |
| Model roles / routing | Route work by intent (default, smol, slow, plan, etc.) | ❌ | ✅ | ❌ | ✅ |
| Fallback chains | Per-role or per-model retry chains | ❌ | ✅ | ❌ | ❌ |
| Round-robin credentials | Rotate API keys per provider | ❌ | ✅ | ❌ | ❌ |
| Path-scoped models | Scope models to project paths | ❌ | ✅ | ❌ | ❌ |
| Multi-account switching | Switch between auth accounts | ❌ | ❌ | ❌ | ✅ |
| Model variants | Per-model request variants | ✅ | ❌ | ❌ | ❌ |
| Model cost tracking | Per-model input/output/cache cost | ✅ | ✅ | ✅ | ✅ |
| Model capability metadata | Context window, output limits, capabilities | ✅ | ✅ | ✅ | ✅ |
| Disabled models/providers | Mark models as disabled | ✅ | ✅ | ✅ | ✅ |
| Provider auth via OAuth | OAuth login flow for providers | ✅ | ✅ | ✅ | ✅ |
| Headless / no-browser auth | Auth without local browser | ❌ | ❌ | ❌ | ✅ |
| Scriptable auth (print-auth-url, callback-url) | Two-step auth for remote/SSH | ❌ | ❌ | ❌ | ✅ |
| Extra request body fields | Inject custom fields into API requests | ❌ | ❌ | ❌ | ✅ |

## 4. Tools - File Operations

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Read file | Read file contents | ✅ | ✅ | ✅ | ✅ |
| Write file | Create or overwrite files | ✅ | ✅ | ✅ | ✅ |
| Edit file (str_replace / patch) | String replacement editing | ✅ | ✅ | ✅ | ✅ |
| Multi-edit | Multiple edits in one call | ❌ | ❌ | ❌ | ✅ |
| Apply patch | Apply unified diff patches | ✅ | ❌ | ❌ | ✅ |
| Hashline edit | Content-hash anchored editing | ❌ | ✅ | ❌ | ❌ |
| AST edit | Structural rewrites via ast-grep | ❌ | ✅ | ❌ | ❌ |
| AST grep | Structural code queries | ❌ | ✅ | ❌ | ❌ |
| Glob / file discovery | Find files by glob pattern | ✅ | ✅ | ❌ | ❌ |
| LS / directory listing | List directory contents | ❌ | ❌ | ❌ | ✅ |
| Grep / content search | Regex search across files | ✅ | ✅ | ✅ | ✅ |
| Agent grep | Grep with file structure metadata | ❌ | ❌ | ❌ | ✅ |
| Read summarized snippets | File reads return summaries, not full content | ❌ | ✅ | ❌ | ❌ |
| Read selector | Smart file section selection | ❌ | ✅ | ❌ | ❌ |
| Read SQLite | Read SQLite databases | ❌ | ✅ | ❌ | ❌ |
| Read archives | Read files from archives (zip, tar, etc.) | ❌ | ✅ | ❌ | ❌ |
| Read PDFs | Read PDF files | ❌ | ✅ | ✅ | ✅ |
| Read notebooks (Jupyter) | Read .ipynb files | ❌ | ✅ | ❌ | ❌ |
| Read URLs / remote | Read content from URLs | ✅ | ✅ | ✅ | ✅ |
| Read SSH paths | Read files via SSH | ❌ | ✅ | ❌ | ❌ |
| Read internal schemes (pr://, issue://, etc.) | Read from internal URL schemes | ❌ | ✅ | ❌ | ❌ |
| Web fetch | Fetch web page content | ✅ | ✅ | ✅ | ✅ |
| File watcher | Watch files for changes | ✅ | ❌ | ❌ | ❌ |
| Protected files | Prevent writes to certain files | ✅ | ❌ | ❌ | ❌ |
| Filesystem ignore rules | Respect .gitignore, etc. | ✅ | ✅ | ❌ | ❌ |
| Open file in editor | Open file in external editor | ✅ | ❌ | ❌ | ✅ |
| Side panel | Display file/content in side panel | ❌ | ❌ | ❌ | ✅ |

## 5. Tools - Code Execution & Runtime

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Bash / shell execution | Run shell commands | ✅ | ✅ | ✅ | ✅ |
| PTY shell | Persistent terminal session | ❌ | ✅ | ✅ | ❌ |
| Background jobs | Run jobs in background | ✅ | ✅ | ✅ | ✅ |
| Python eval (persistent) | Persistent Python kernel | ❌ | ✅ | ❌ | ❌ |
| JavaScript eval (persistent) | Persistent JS/Bun worker | ❌ | ✅ | ❌ | ❌ |
| Eval tool re-entry | Kernels call back into agent tools | ❌ | ✅ | ❌ | ❌ |
| In-process coreutils | Built-in ls, sed, sort, xargs, jq, etc. | ❌ | ✅ | ❌ | ❌ |
| In-process ripgrep | Linked ripgrep, no fork/exec | ❌ | ✅ | ❌ | ❌ |
| In-process glob/find | Linked glob/find | ❌ | ✅ | ❌ | ❌ |
| Embedded bash (brush) | In-process bash engine | ❌ | ✅ | ❌ | ❌ |
| Code mode / sandbox | Sandboxed code execution | ✅ | ❌ | ❌ | ❌ |

## 6. Tools - Code Intelligence

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| LSP integration | Language Server Protocol operations | ✅ | ✅ | ❌ | ❌ |
| LSP diagnostics | Get code diagnostics | ✅ | ✅ | ❌ | ❌ |
| LSP navigation | Go to definition, references | ✅ | ✅ | ❌ | ❌ |
| LSP symbols | Document/workspace symbols | ✅ | ✅ | ❌ | ❌ |
| LSP rename | Rename symbols across workspace | ✅ | ✅ | ❌ | ❌ |
| LSP code actions | Quick fixes / refactorings | ✅ | ✅ | ❌ | ❌ |
| LSP raw requests | Arbitrary LSP requests | ❌ | ✅ | ❌ | ❌ |
| LSP will-rename-files | Update imports on file move | ❌ | ✅ | ❌ | ❌ |
| DAP debugger | Debug Adapter Protocol sessions | ❌ | ✅ | ❌ | ❌ |
| DAP breakpoints | Set/remove breakpoints | ❌ | ✅ | ❌ | ❌ |
| DAP stepping | Step in/over/out | ❌ | ✅ | ❌ | ❌ |
| DAP variables | Inspect variables | ❌ | ✅ | ❌ | ❌ |
| DAP threads / stack | Inspect threads and call stack | ❌ | ✅ | ❌ | ❌ |
| Security scan | Native security review / Codex Security | ❌ | ✅ | ❌ | ❌ |

## 7. Tools - Web & Search

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Web search | Search the web | ✅ | ✅ | ✅ | ✅ |
| Multi-provider search chain | 20+ search backends | ❌ | ✅ | ✅ | ❌ |
| Site-aware extraction | Structured markdown from pages | ❌ | ✅ | ✅ | ❌ |
| Code host extraction (GitHub/GitLab) | Structured from code hosts | ❌ | ✅ | ❌ | ❌ |
| Package registry extraction | npm, PyPI, crates.io, etc. | ❌ | ✅ | ❌ | ❌ |
| Research source extraction | arxiv, semantic scholar | ❌ | ✅ | ❌ | ❌ |
| Forum extraction | Stack Overflow, Reddit, HN | ❌ | ✅ | ❌ | ❌ |
| Docs extraction | MDN, readthedocs, docs.rs | ❌ | ✅ | ❌ | ❌ |
| Security database lookup | NVD, OSV, CISA KEV | ❌ | ✅ | ❌ | ❌ |
| Browser tool (Puppeteer/CDP) | Drive headless Chromium | ❌ | ✅ | ✅ | ✅ |
| Browser relay extension | Drive existing Chrome tabs | ❌ | ✅ | ❌ | ❌ |
| Firefox Agent Bridge | Drive Firefox | ❌ | ❌ | ❌ | ✅ |
| Computer use (desktop) | Control host desktop (screenshots, input, AX tree) | ❌ | ✅ | ✅ | ✅ |
| Image generation | Generate/edit images via AI | ❌ | ✅ | ✅ | ❌ |
| Image inspection / vision | Analyze images with vision model | ❌ | ✅ | ✅ | ❌ |
| TTS (text-to-speech) | Generate speech from text | ❌ | ✅ | ✅ | ❌ |
| STT (speech-to-text) | Transcribe speech to text | ❌ | ✅ | ✅ | ✅ |

## 8. Tools - GitHub / Git

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| GitHub CLI operations | Repo, PR, issues, code search, Actions | ❌ | ✅ | ✅ | ❌ |
| GitHub as filesystem | Read PRs/issues as paths | ❌ | ✅ | ❌ | ❌ |
| Git operations (diff, hunk, overview) | Read git state | ❌ | ✅ | ✅ | ✅ |
| Agentic commit | Auto-split atomic commits | ❌ | ✅ | ❌ | ❌ |
| Commit message generation | Generate conventional commit messages | ✅ | ✅ | ❌ | ❌ |
| Code review (/review) | Dedicated reviewer subagents | ❌ | ✅ | ❌ | ✅ |
| PR checkout | Checkout PR branch | ❌ | ✅ | ❌ | ❌ |
| PR diff | Get PR diff | ❌ | ✅ | ❌ | ❌ |
| Actions run-watch | Watch GitHub Actions runs | ❌ | ✅ | ❌ | ❌ |
| Conflict resolution | Resolve merge conflicts via URLs | ❌ | ✅ | ❌ | ❌ |

## 9. Tools - Memory

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Semantic memory (embedding) | Vector-based memory recall | ❌ | ❌ | ✅ | ✅ |
| Memory retain | Store durable facts | ❌ | ✅ | ✅ | ✅ |
| Memory recall | Search memory bank | ❌ | ✅ | ✅ | ✅ |
| Memory reflect | Synthesize answer over memories | ❌ | ✅ | ✅ | ❌ |
| Memory edit | Update/forget stored memories | ❌ | ✅ | ✅ | ✅ |
| Memory consolidation | Reorganize, dedup, check staleness | ❌ | ❌ | ✅ | ✅ |
| Memory sideagent | Dedicated memory extraction agent | ❌ | ❌ | ❌ | ✅ |
| Passive memory injection | Auto-inject relevant memories per turn | ❌ | ❌ | ❌ | ✅ |
| Memory backends (local, Hindsight, Mnemopi) | Pluggable memory engines | ❌ | ✅ | ✅ | ❌ |
| Checkpoint | Mark conversation state for collapse | ❌ | ✅ | ❌ | ❌ |
| Rewind | Prune exploratory context | ❌ | ✅ | ❌ | ❌ |
| Learn | Capture reusable lessons | ❌ | ✅ | ❌ | ❌ |
| Session search | RAG search over previous sessions | ❌ | ❌ | ❌ | ✅ |
| Conversation search | Search within current conversation | ❌ | ❌ | ❌ | ✅ |

## 10. Tools - Coordination & Planning

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Todo list | Ordered task list with phases | ✅ | ✅ | ❌ | ✅ |
| Plan mode | Read-only planning with plan handoff | ✅ | ✅ | ❌ | ✅ |
| Ask / question tool | Structured follow-up questions | ✅ | ✅ | ❌ | ❌ |
| Skill tool | Invoke named skills | ✅ | ✅ | ✅ | ✅ |
| Manage skill | Create/update/delete managed skills | ❌ | ✅ | ✅ | ✅ |
| Goal / initiative tool | Set and track goals | ❌ | ❌ | ❌ | ✅ |
| Hub tool | Message live agents, supervise jobs | ❌ | ✅ | ❌ | ❌ |
| Batch tool | Execute multiple tool calls in one call | ❌ | ❌ | ❌ | ✅ |
| Communicate / swarm tool | Agent-to-agent messaging | ❌ | ❌ | ❌ | ✅ |
| Debug socket tool | Debug running processes | ❌ | ❌ | ❌ | ✅ |
| Jcode docs tool | Access jcode documentation | ❌ | ❌ | ❌ | ✅ |

## 11. MCP (Model Context Protocol)

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| MCP stdio servers | Local command-based MCP servers | ✅ | ✅ | ✅ | ✅ |
| MCP remote (HTTP/SSE) servers | Remote MCP server support | ✅ | ✅ | ✅ | 🔶 |
| MCP OAuth | OAuth for MCP servers | ✅ | ❌ | ❌ | ❌ |
| MCP server config (global + project) | Config in global/project files | ✅ | ✅ | ✅ | ✅ |
| MCP server timeouts | Startup + request timeouts | ✅ | ✅ | ❌ | ❌ |
| MCP server disabled flag | Per-server disable toggle | ✅ | ❌ | ❌ | ❌ |
| MCP Claude Code config compat | Read `.claude.json` / `.mcp.json` | ❌ | ✅ | ❌ | ✅ |
| MCP Codex config import | Import from Codex config | ❌ | ❌ | ❌ | ✅ |
| MCP shared servers | Share MCP servers across sessions | ❌ | ❌ | ❌ | ✅ |
| MCP websearch tool | MCP-based web search | ✅ | ❌ | ❌ | ❌ |

## 12. Configuration

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Config file (opencode.json/tui.json) | Project-level config | ✅ | ✅ | ✅ | ✅ |
| Global config | User-level config | ✅ | ✅ | ✅ | ✅ |
| Config via markdown frontmatter | Agent/command/skill config in .md | ✅ | ✅ | ❌ | ❌ |
| Environment variable config | ENV-based config | ✅ | ✅ | ✅ | ✅ |
| Plugin config | Plugin-defined config sections | ✅ | ✅ | ✅ | ❌ |
| Experimental config | Experimental feature flags | ✅ | ❌ | ❌ | ❌ |
| Policy / permission config | Authorization policies | ✅ | ❌ | ✅ | ❌ |
| Custom themes | User-defined TUI themes | ✅ | ❌ | ❌ | ❌ |
| Keybinding config | Custom keybindings | ✅ | ✅ | ❌ | ✅ |
| Display config (emoji, alignment) | Control UI display options | ❌ | ❌ | ❌ | ✅ |
| System prompt config | Custom system prompts | ✅ | ✅ | ✅ | ✅ |
| Append-only context mode | Disable context pruning | ❌ | ✅ | ❌ | ❌ |
| Inline tool descriptors | Inline tool descriptions in prompts | ❌ | ✅ | ❌ | ❌ |

## 13. CLI / Interface

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Interactive TUI | Terminal user interface | ✅ | ✅ | ✅ | ✅ |
| One-shot mode (`-p` / `run`) | Single prompt, then exit | ✅ | ✅ | ✅ | ✅ |
| Serve / daemon mode | Background server | ✅ | ❌ | ✅ | ✅ |
| Attach / connect to server | Connect to running server | ✅ | ❌ | ✅ | ✅ |
| RPC mode | Drive over stdio (NDJSON) | ❌ | ✅ | ❌ | ❌ |
| RPC-UI mode | RPC with UI extension frames | ❌ | ✅ | ❌ | ❌ |
| ACP mode | Agent Client Protocol for editors | ❌ | ✅ | ✅ | ✅ |
| Desktop app | Native desktop application | ✅ | ❌ | ✅ | 🔶 |
| Web UI | Browser-based control UI | ✅ | ❌ | ✅ | ❌ |
| Control UI / dashboard | Web dashboard | ✅ | ❌ | ✅ | ❌ |
| TUI diff viewer | View diffs in terminal | ✅ | ✅ | ❌ | ✅ |
| TUI markdown rendering | Render markdown in terminal | ✅ | ✅ | ❌ | ✅ |
| TUI mermaid diagrams | Render mermaid inline | ❌ | ❌ | ❌ | ✅ |
| TUI syntax highlighting | Code syntax highlighting | ✅ | ✅ | ❌ | ✅ |
| TUI audio | Audio playback in terminal | ✅ | ❌ | ❌ | ❌ |
| TUI notifications | Desktop notifications | ✅ | ✅ | ❌ | ✅ |
| TUI animations | UI animations / transitions | ✅ | ✅ | ❌ | ✅ |
| Info widgets | Non-intrusive info display | ❌ | ❌ | ❌ | ✅ |
| Centered / left alignment | Toggle text alignment | ❌ | ❌ | ❌ | ✅ |
| Emoji toggle | Disable emoji globally | ❌ | ❌ | ❌ | ✅ |
| Shell completions | bash/zsh/fish completions | ❌ | ✅ | ❌ | ❌ |
| Dictation / voice input | Voice input via STT | ❌ | ✅ | ✅ | ✅ |
| Print mode | Print output without TUI | ❌ | ✅ | ❌ | ❌ |

## 14. Session Management

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Session persistence | Durable conversation history | ✅ | ✅ | ✅ | ✅ |
| Session resume | Resume previous sessions | ✅ | ✅ | ✅ | ✅ |
| Cross-harness session resume | Resume sessions from other tools | ❌ | ❌ | ❌ | ✅ |
| Session list / management | List, delete, manage sessions | ✅ | ✅ | ✅ | ✅ |
| Session branching / fork | Branch a session | ❌ | ✅ | ❌ | ❌ |
| Session export / share | Export or share session | ✅ | ✅ | ❌ | ❌ |
| Session move | Move session between locations | ✅ | ❌ | ❌ | ❌ |
| Session context (messages) | Retrieve session message history | ✅ | ✅ | ✅ | ✅ |
| Session events (durable SSE) | Durable event stream | ✅ | ❌ | ✅ | ❌ |
| Session events (live) | Live instance-wide event stream | ✅ | ❌ | ✅ | ❌ |
| Session interrupt | Interrupt active session | ✅ | ✅ | ✅ | ✅ |
| Session active status | Check active sessions | ✅ | ❌ | ✅ | ❌ |
| Switch agent mid-session | Change agent during session | ✅ | ❌ | ✅ | ❌ |
| Switch model mid-session | Change model during session | ✅ | ✅ | ✅ | ✅ |
| Session URL scheme | Resume from URL | ❌ | ❌ | ✅ | ❌ |
| Session catchup | Reconnect and replay missed messages | ❌ | ❌ | ❌ | ✅ |
| Restart snapshot | Snapshot for hot reload | ❌ | ❌ | ❌ | ✅ |
| Memorable session names | Name sessions for easy resume | ❌ | ❌ | ❌ | ✅ |
| `/fresh` - reset stream state | Clear stale prompt cache without losing transcript | ❌ | ✅ | ❌ | ❌ |

## 15. Context Management & Compaction

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Context compaction | Summarize old conversation | ✅ | ✅ | ✅ | ✅ |
| Branch summarization | Summarize pruned branches | ✅ | ✅ | ✅ | ✅ |
| Streaming compaction | Compact during streaming | ❌ | ✅ | ❌ | ❌ |
| Compaction with image tokens | Account for image tokens in compaction | ❌ | ❌ | ✅ | ❌ |
| Tool protection during compaction | Preserve tool results from pruning | ❌ | ✅ | ❌ | ❌ |
| Message cache | Cache messages for efficient compaction | ❌ | ✅ | ❌ | ❌ |
| Pruning strategies | Smart context pruning | ✅ | ✅ | ✅ | ✅ |
| Tool output bounding | Limit tool output size in context | ✅ | ❌ | ✅ | ✅ |
| Managed tool output files | Temp files for oversized output | ✅ | ❌ | ❌ | ❌ |
| Context snapshot | Track context state for delta updates | ✅ | ❌ | ❌ | ❌ |
| Append-only context mode | Disable all pruning | ❌ | ✅ | ❌ | ❌ |
| Snapcompact (bitmap compression) | Visual context compression | ❌ | ✅ | ❌ | ❌ |
| Semantic compression | Compress context semantically | ❌ | ✅ | ❌ | ❌ |

## 16. Skills / Commands / Plugins

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Custom skills (SKILL.md) | Define skills in markdown | ✅ | ✅ | ✅ | ✅ |
| Custom commands | Define slash commands | ✅ | ✅ | ✅ | ✅ |
| Plugin system | Extensible plugin architecture | ✅ | ✅ | ✅ | ❌ |
| Plugin SDK | Public SDK for building plugins | ✅ | ✅ | ✅ | ❌ |
| Plugin marketplace | Install plugins from marketplace | ❌ | ✅ | ✅ | ❌ |
| Plugin hot-reload | Reload plugins without restart | ✅ | ✅ | ✅ | ❌ |
| External plugins | Plugins from npm/packages | ✅ | ✅ | ✅ | ❌ |
| Slash commands (built-in) | Pre-defined slash commands | ✅ | ✅ | ✅ | ✅ |
| Extensibility (TS modules) | Full TS extension API | ❌ | ✅ | ✅ | ❌ |
| Multi-format rules inheritance | Read .claude, .cursor, .cline, etc. | ❌ | ✅ | ❌ | ❌ |
| Autolearn | Promote lessons into managed skills | ❌ | ✅ | ❌ | ❌ |
| Semantic skill injection | Auto-inject skills based on embedding hits | ❌ | ❌ | ❌ | ✅ |
| Glossary / translation files | Per-locale glossary files | ✅ | ❌ | ✅ | ❌ |

## 17. Integrations / Channels

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Discord | Discord channel integration | ❌ | ❌ | ✅ | ❌ |
| Telegram | Telegram channel integration | ❌ | ❌ | ✅ | ❌ |
| WhatsApp | WhatsApp channel integration | ❌ | ❌ | ✅ | ❌ |
| Slack | Slack channel integration | ✅ | ❌ | ✅ | ❌ |
| Signal | Signal channel integration | ❌ | ❌ | ✅ | ❌ |
| iMessage | iMessage channel integration | ❌ | ❌ | ✅ | ❌ |
| Google Chat | Google Chat integration | ❌ | ❌ | ✅ | ❌ |
| Microsoft Teams | MS Teams integration | ❌ | ❌ | ✅ | ❌ |
| Mattermost | Mattermost integration | ❌ | ❌ | ✅ | ❌ |
| Matrix | Matrix integration | ❌ | ❌ | ✅ | ❌ |
| IRC | IRC integration | ❌ | ❌ | ✅ | ❌ |
| Nostr | Nostr integration | ❌ | ❌ | ✅ | ❌ |
| Line | LINE integration | ❌ | ❌ | ✅ | ❌ |
| SMS | SMS integration | ❌ | ❌ | ✅ | ❌ |
| Twitch | Twitch integration | ❌ | ❌ | ✅ | ❌ |
| QQ Bot | QQ Bot integration | ❌ | ❌ | ✅ | ❌ |
| Feishu | Feishu integration | ❌ | ❌ | ✅ | ❌ |
| Webhooks | Webhook integration | ❌ | ❌ | ✅ | ❌ |
| Nextcloud Talk | Nextcloud Talk integration | ❌ | ❌ | ✅ | ❌ |
| Synology Chat | Synology Chat integration | ❌ | ❌ | ✅ | ❌ |
| Zalo | Zalo integration | ❌ | ❌ | ✅ | ❌ |
| Google Meet | Google Meet integration | ❌ | ❌ | ✅ | ❌ |
| Zoom Meetings | Zoom integration | ❌ | ❌ | ✅ | ❌ |
| MS Teams Meetings | Teams meetings | ❌ | ❌ | ✅ | ❌ |
| Voice calls | Voice call integration | ❌ | ❌ | ✅ | ❌ |
| Collab (live session sharing) | Share live session via relay | ❌ | ✅ | ❌ | ❌ |
| Email (notifications) | Email notifications | ❌ | ❌ | ❌ | ✅ |
| Gmail tool | Gmail integration for agent | ❌ | ❌ | ❌ | ✅ |

## 18. Platform / Device Support

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| macOS | macOS support | ✅ | ✅ | ✅ | ✅ |
| Linux | Linux support | ✅ | ✅ | ✅ | ✅ |
| Windows | Windows support | ✅ | ✅ | ✅ | ✅ |
| Termux | Android Termux support | ❌ | ❌ | ❌ | ✅ |
| iOS app | Native iOS application | ❌ | ❌ | ✅ | 🔶 |
| Android app | Native Android application | ❌ | ❌ | ✅ | ❌ |
| macOS companion app | Native macOS app | ❌ | ❌ | ✅ | ❌ |
| Linux companion app | Native Linux app | ❌ | ❌ | ✅ | ❌ |
| MLX TTS (macOS) | Apple Silicon TTS | ❌ | ❌ | ✅ | ❌ |
| Canvas | HTML canvas presentation | ❌ | ❌ | ✅ | ❌ |
| Node pairing | Device node pairing | ❌ | ❌ | ✅ | ❌ |
| Bonjour / mDNS | Local network discovery | ❌ | ✅ | ✅ | ❌ |
| Camera | Camera access | ❌ | ❌ | ✅ | ❌ |
| Screen capture | Screen sharing | ❌ | ❌ | ✅ | ❌ |
| File transfer | File transfer to/from devices | ❌ | ❌ | ✅ | ❌ |
| Device-pair | Pair mobile devices | ❌ | ❌ | ✅ | ❌ |
| Linux canvas | Canvas on Linux | ❌ | ❌ | ✅ | ❌ |
| Linux node | Linux device node | ❌ | ❌ | ✅ | ❌ |
| CUA computer (cross-platform) | Computer use agent | ❌ | ❌ | ✅ | ❌ |
| Power management | Prevent system sleep | ❌ | ✅ | ❌ | ❌ |

## 19. Security

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Permission system | Tool-level permissions | ✅ | ✅ | ✅ | ✅ |
| Bash destructive gate | Block destructive bash commands | ❌ | ❌ | ❌ | ✅ |
| Command risk assessment | Assess risk of shell commands | ❌ | ❌ | ❌ | ✅ |
| Permission prompts | Ask before destructive actions | ✅ | ✅ | ✅ | ✅ |
| Saved permissions | Remember permission decisions | ✅ | ❌ | ✅ | ❌ |
| Pairing / approval | Approve unknown senders | ❌ | ❌ | ✅ | ❌ |
| Sandboxing | Tool execution sandboxing | ✅ | ❌ | ✅ | ❌ |
| Network policy | Network access controls | ❌ | ❌ | ✅ | ❌ |
| Vault / secrets | Secret management | ❌ | ❌ | ✅ | ❌ |
| 1Password integration | 1Password secret access | ❌ | ❌ | ✅ | ❌ |
| Secret detection | Detect secrets in output | ❌ | ❌ | ❌ | ✅ |
| OAuth credential storage | Secure credential storage | ✅ | ✅ | ✅ | ✅ |
| Gitleaks ignore | Git secret scanning ignore | ✅ | ❌ | ❌ | ❌ |
| Policy / authorization config | Declarative policy config | ✅ | ❌ | ✅ | ❌ |

## 20. Telemetry / Observability

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Usage / cost tracking | Track API usage and costs | ✅ | ✅ | ✅ | ✅ |
| OpenTelemetry / OTLP | OpenTelemetry export | ✅ | ❌ | ✅ | ❌ |
| Prometheus metrics | Prometheus export | ❌ | ❌ | ✅ | ❌ |
| Logging | Structured logging | ✅ | ✅ | ✅ | ✅ |
| Session logs | Per-session log files | ✅ | ✅ | ✅ | ✅ |
| Stats dashboard | Usage statistics UI | ✅ | ✅ | ✅ | ❌ |
| Crash handler | Native crash capture | ❌ | ✅ | ❌ | ❌ |
| Profiler | Circular buffer profiler / flamegraph | ❌ | ✅ | ❌ | ❌ |
| Diagnostics | Diagnostic exports | ❌ | ❌ | ✅ | ❌ |
| Cache miss warning | Warn on unexpected cache miss | ❌ | ❌ | ❌ | ✅ |
| Cache cold warning | Warn when cache went cold (5 min) | ❌ | ❌ | ❌ | ✅ |
| Telemetry worker | Remote telemetry pipeline | ❌ | ❌ | ❌ | ✅ |

## 21. i18n / Localization

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Multi-language README | README in multiple languages | ✅ (20+) | ❌ | ❌ | ❌ |
| UI i18n | Translated user interface | ✅ | ❌ | ✅ | ❌ |
| Glossary files | Per-locale glossary | ✅ | ❌ | ✅ | ❌ |
| Translation scripts | Auto-translation tooling | ✅ | ❌ | ❌ | ❌ |

## 22. Self-Development / Meta

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Self-dev mode | Agent modifies its own source code | ❌ | ❌ | ❌ | ✅ |
| Hot reload after self-dev | Rebuild and reload binary mid-session | ❌ | ❌ | ❌ | ✅ |
| Build queue for self-dev | Managed build/test pipeline | ❌ | ❌ | ❌ | ✅ |
| Agent self-test | Test own changes | ❌ | ❌ | ❌ | ✅ |
| `/reload-plugins` | Hot-reload plugins | ✅ | ✅ | ✅ | ❌ |
| `/debug` | Debug tools and reporting | ❌ | ✅ | ✅ | ✅ |

## 23. Performance / Architecture

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Rust native core | Performance-critical code in Rust | ❌ | ✅ | ❌ | ✅ |
| N-API bindings | Native addon bindings | ❌ | ✅ | ❌ | ❌ |
| In-process tools (no fork/exec) | Tools run without spawning processes | ❌ | ✅ | ❌ | ❌ |
| Tree-sitter integration | AST parsing via tree-sitter | ❌ | ✅ | ❌ | ❌ |
| BPE token counting | Built-in tokenizer | ❌ | ✅ | ❌ | ❌ |
| Sixel image rendering | Terminal image display | ❌ | ✅ | ❌ | ❌ |
| ANSI-aware text processing | Unicode-aware terminal text | ❌ | ✅ | ❌ | ❌ |
| Clipboard access | System clipboard read/write | ❌ | ✅ | ❌ | ❌ |
| Process management | Cross-platform process kill/listing | ❌ | ✅ | ❌ | ❌ |
| Worktree isolation (APFS/btrfs/zfs/overlayfs) | Filesystem-level worktree clones | ❌ | ✅ | ❌ | ❌ |
| Effect framework | Effect-ts based architecture | ✅ | ❌ | ❌ | ❌ |
| Turborepo | Monorepo build system | ✅ | ❌ | ❌ | ❌ |
| pnpm workspace | pnpm monorepo | ❌ | ❌ | ✅ | ❌ |
| Bun runtime | Bun-based runtime | ✅ | ✅ | ❌ | ❌ |
| Cargo workspace | Rust monorepo | ❌ | ✅ | ❌ | ✅ |
| Bazel build | Bazel monorepo support | ❌ | ✅ | ❌ | ❌ |
| Custom terminal (Handterm) | Native terminal for better rendering | ❌ | ❌ | ❌ | ✅ |
| High FPS rendering | 1000+ fps TUI rendering | ❌ | ❌ | ❌ | ✅ |
| Low RAM footprint | Optimized memory usage | ❌ | ❌ | ❌ | ✅ |
| Fast boot | Sub-50ms startup | ❌ | ❌ | ❌ | ✅ |

## 24. Deployment / Installation

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Install script (curl) | One-line install | ✅ | ✅ | ✅ | ✅ |
| npm install | Install via npm | ✅ | ✅ | ✅ | ❌ |
| Homebrew | Install via Homebrew | ✅ | ✅ | ❌ | ✅ |
| Scoop (Windows) | Install via Scoop | ✅ | ❌ | ❌ | ❌ |
| Choco (Windows) | Install via Chocolatey | ✅ | ❌ | ❌ | ❌ |
| Arch Linux (pacman/AUR) | Install via pacman/AUR | ✅ | ❌ | ❌ | ❌ |
| Nix flake | Install via Nix | ✅ | ❌ | ❌ | ❌ |
| mise | Install via mise | ✅ | ✅ | ❌ | ❌ |
| Docker | Docker deployment | ✅ | ✅ | ✅ | ❌ |
| Fly.io | Fly.io deployment | ❌ | ❌ | ✅ | ❌ |
| From source (cargo build) | Build from source | ❌ | ❌ | ❌ | ✅ |
| From source (bun setup) | Build from source | ✅ | ✅ | ❌ | ❌ |
| Desktop app download | Pre-built desktop binaries | ✅ | ❌ | ✅ | ❌ |
| SST infrastructure | SST-based deployment | ✅ | ❌ | ❌ | ❌ |
| Pre-commit hooks | Git pre-commit setup | ❌ | ❌ | ✅ | ❌ |

## 25. Ambient / Background

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Heartbeat / ambient mode | Periodic background checks | ❌ | ❌ | ✅ | ✅ |
| Cron jobs | Scheduled tasks | ❌ | ❌ | ✅ | ❌ |
| Overnight mode | Long-running autonomous work | ❌ | ❌ | ❌ | ✅ |
| Background ambient scheduler | Schedule ambient runs | ❌ | ❌ | ❌ | ✅ |
| Ambient memory consolidation | Auto-consolidate memories in background | ❌ | ❌ | ❌ | ✅ |
| Background directives | Ambient mode directives | ❌ | ❌ | ❌ | ✅ |

## 26. Additional / Misc Features

| Feature | Description | opencode | oh-my-pi | openclaw | jcode |
|---|---|:---:|:---:|:---:|:---:|
| Time-traveling stream rules (TTSR) | Regex stream injection mid-token | ❌ | ✅ | ❌ | ❌ |
| Rule injection surviving compaction | Rules persist through compaction | ❌ | ✅ | ❌ | ❌ |
| Autoresearch | Autonomous web research | ❌ | ✅ | ❌ | ❌ |
| Autolearn | Auto-promote lessons to skills | ❌ | ✅ | ❌ | ❌ |
| Cleanse | Output cleansing / sanitization | ❌ | ✅ | ❌ | ❌ |
| Hindsight mental models | Post-session mental model generation | ❌ | ✅ | ❌ | ❌ |
| Plugin browser relay | Drive existing browser tabs | ❌ | ✅ | ❌ | ❌ |
| Custom keyboard protocol | Kitty keyboard protocol support | ❌ | ✅ | ❌ | ❌ |
| Dark/light mode detection | OS appearance detection | ❌ | ✅ | ❌ | ❌ |
| Image references in TUI | Display images inline | ❌ | ✅ | ❌ | ❌ |
| Gradient highlight | Gradient text highlighting | ❌ | ✅ | ❌ | ❌ |
| GitHub ref autocomplete | Autocomplete GitHub refs | ❌ | ✅ | ❌ | ❌ |
| Emoji autocomplete | Autocomplete emoji | ❌ | ✅ | ❌ | ❌ |
| Internal URL autocomplete | Autocomplete internal:// URLs | ❌ | ✅ | ❌ | ❌ |
| Prompt action autocomplete | Autocomplete slash commands | ❌ | ✅ | ❌ | ❌ |
| Sponsored discovery | Sponsored content discovery | ❌ | ❌ | ❌ | ✅ |
| Agentcard discovery | Agent card-based provider discovery | ❌ | ❌ | ❌ | ✅ |
| Hooks system | Pre/post hooks for agent actions | ❌ | ❌ | ❌ | ✅ |
| Spawn hook | Hook into agent spawn lifecycle | ❌ | ❌ | ❌ | ✅ |
| Config edit notice | Warn when config is edited | ❌ | ❌ | ❌ | ✅ |
| Provider doctor | Diagnose provider issues | ❌ | ❌ | ❌ | ✅ |
| Auth test | Test provider authentication | ❌ | ❌ | ❌ | ✅ |
| Web readability | Web readability extraction | ❌ | ❌ | ✅ | ❌ |
| Document extraction | PDF/doc extraction | ❌ | ❌ | ✅ | ❌ |
| Video generation | Generate videos via AI | ❌ | ❌ | ✅ | ❌ |
| Music generation | Generate music/audio | ❌ | ❌ | ✅ | ❌ |
| Image understanding | Vision model image analysis | ❌ | ❌ | ✅ | ❌ |
| Media understanding | General media understanding | ❌ | ❌ | ✅ | ❌ |
| Diff viewer | View file diffs | ✅ | ✅ | ✅ | ✅ |
| Diff language pack | Language-specific diff support | ❌ | ❌ | ✅ | ❌ |
| Workboard | Task/work tracking board | ❌ | ❌ | ✅ | ❌ |
| Active memory | Active memory management | ❌ | ❌ | ✅ | ❌ |
| Memory wiki | Wiki-style memory | ❌ | ❌ | ✅ | ❌ |
| Memory LanceDB | LanceDB vector memory | ❌ | ❌ | ✅ | ❌ |
| QA lab / channel | QA testing extensions | ❌ | ❌ | ✅ | ❌ |
| Logbook | Session logbook | ❌ | ❌ | ✅ | ❌ |
| Lobster | Lobster extension | ❌ | ❌ | ✅ | ❌ |
| Vydra | Vydra extension | ❌ | ❌ | ✅ | ❌ |
| Raft | Raft consensus extension | ❌ | ❌ | ✅ | ❌ |
| Beam | Beam extension | ❌ | ❌ | ✅ | ❌ |
| Buzz | Buzz extension | ❌ | ❌ | ✅ | ❌ |
| Tlon | Tlon extension | ❌ | ❌ | ✅ | ❌ |
| Clickclack | Clickclack extension | ❌ | ❌ | ✅ | ❌ |
| Crabbox | Crabbox sandbox | ❌ | ❌ | ✅ | ❌ |
| Comfy (ComfyUI) | ComfyUI integration | ❌ | ❌ | ✅ | ❌ |
| FAL | FAL.ai integration | ❌ | ❌ | ✅ | ❌ |
| Runway | Runway video integration | ❌ | ❌ | ✅ | ❌ |
| Pixverse | Pixverse video | ❌ | ❌ | ✅ | ❌ |
| Inworld | Inworld TTS | ❌ | ❌ | ✅ | ❌ |
| Deepgram | Deepgram STT | ❌ | ❌ | ✅ | ❌ |
| Senseaudio | Senseaudio STT | ❌ | ❌ | ✅ | ❌ |
| Azure Speech | Azure TTS/STT | ❌ | ❌ | ✅ | ❌ |
| Fish Audio Speech | Fish Audio TTS | ❌ | ❌ | ✅ | ❌ |
| Voyage (voyageai) | Voyage embeddings | ❌ | ❌ | ✅ | ❌ |
| Gradium | Gradium extension | ❌ | ❌ | ✅ | ❌ |
| Microsoft Foundry | MS Foundry integration | ❌ | ❌ | ✅ | ❌ |
| BytePlus | BytePlus models | ❌ | ❌ | ✅ | ❌ |
| Volcengine | Volcengine models | ❌ | ❌ | ✅ | ❌ |
| Tencent | Tencent models | ❌ | ❌ | ✅ | ❌ |
| StepFun | StepFun models | ❌ | ❌ | ✅ | ❌ |
| OpenProse | OpenProse extension | ❌ | ❌ | ✅ | ❌ |
| Oc-Path | OpenClaw path extension | ❌ | ❌ | ✅ | ❌ |
| OpenShell | OpenShell extension | ❌ | ❌ | ✅ | ❌ |
| Copilot proxy | Copilot proxy extension | ❌ | ❌ | ✅ | ❌ |
| ClawRouter | Router extension | ❌ | ❌ | ✅ | ❌ |
| Kilocode | Kilocode extension | ❌ | ❌ | ✅ | ❌ |
| Migrate Claude | Migration from Claude Code | ❌ | ❌ | ✅ | ❌ |
| Migrate Hermes | Migration from Hermes | ❌ | ❌ | ✅ | ❌ |
| Policy extension | Policy as extension | ❌ | ❌ | ✅ | ❌ |
| Admin HTTP RPC | Admin RPC interface | ❌ | ❌ | ✅ | ❌ |
| Diagnostics OTel | OTel diagnostics | ❌ | ❌ | ✅ | ❌ |
| Diagnostics Prometheus | Prometheus diagnostics | ❌ | ❌ | ✅ | ❌ |
| LLM task | LLM task extension | ❌ | ❌ | ✅ | ❌ |
| SGLang | SGLang provider | ❌ | ❌ | ✅ | ❌ |
| Llama.cpp | Llama.cpp provider | ❌ | ❌ | ✅ | ❌ |
| MNemopi | Local SQLite memory engine | ❌ | ✅ | ❌ | ❌ |
| OmpRPC | RPC protocol for omp | ❌ | ✅ | ❌ | ❌ |
| RoboMP | Python-based PR review bot | ❌ | ✅ | ❌ | ❌ |
| Metaharness | Benchmark runners / Harbor | ❌ | ✅ | ❌ | ❌ |
| TypeScript edit benchmark | Edit benchmark suite | ❌ | ✅ | ❌ | ❌ |
| Session stats | Session statistics analysis | ❌ | ✅ | ❌ | ❌ |
| Provider metadata crate | Provider model metadata | ❌ | ❌ | ❌ | ✅ |
| Compaction core | Shared compaction logic | ❌ | ❌ | ❌ | ✅ |
| Embedding crate | Local embedding models | ❌ | ❌ | ❌ | ✅ |
| Fuzzy matching crate | Fuzzy search | ❌ | ❌ | ❌ | ✅ |
| PDF crate | PDF processing | ❌ | ❌ | ❌ | ✅ |
| Plan crate | Planning logic | ❌ | ❌ | ❌ | ✅ |
| Productivity core | Productivity tracking | ❌ | ❌ | ❌ | ✅ |
| Swarm core | Swarm coordination logic | ❌ | ❌ | ❌ | ✅ |
| Notification email | Email notification system | ❌ | ❌ | ❌ | ✅ |
| Terminal image | Terminal image rendering | ❌ | ❌ | ❌ | ✅ |
| Terminal launch | Terminal launch utilities | ❌ | ❌ | ❌ | ✅ |
| Update core | Self-update mechanism | ❌ | ❌ | ❌ | ✅ |
| Visual debug | Visual debugging TUI | ❌ | ❌ | ❌ | ✅ |
| Usage overlay | Usage display overlay | ❌ | ❌ | ❌ | ✅ |
| Tool display | Tool call rendering | ❌ | ❌ | ❌ | ✅ |
| Account picker | Account selection UI | ❌ | ❌ | ❌ | ✅ |
| Session picker | Session selection UI | ❌ | ❌ | ❌ | ✅ |
| Permissions UI | Permission prompt UI | ❌ | ❌ | ❌ | ✅ |
| Workspace TUI | Workspace management UI | ❌ | ❌ | ❌ | ✅ |
| Mermaid TUI | Mermaid diagram rendering | ❌ | ❌ | ❌ | ✅ |
| TUI animation | TUI animation system | ❌ | ❌ | ❌ | ✅ |
| TUI style | TUI styling system | ❌ | ❌ | ❌ | ✅ |
| TUI render | Custom TUI renderer | ❌ | ❌ | ❌ | ✅ |
| TUI messages | Message rendering | ❌ | ❌ | ❌ | ✅ |
| TUI markdown | Markdown rendering | ❌ | ❌ | ❌ | ✅ |
| TUI session picker | Session picker TUI | ❌ | ❌ | ❌ | ✅ |
| TUI account picker | Account picker TUI | ❌ | ❌ | ❌ | ✅ |
| TUI workspace | Workspace TUI | ❌ | ❌ | ❌ | ✅ |
| TUI tool display | Tool call display TUI | ❌ | ❌ | ❌ | ✅ |
| TUI usage overlay | Usage overlay TUI | ❌ | ❌ | ❌ | ✅ |
| TUI visual debug | Visual debug TUI | ❌ | ❌ | ❌ | ✅ |

---

## Summary Counts

| Category | opencode | oh-my-pi | openclaw | jcode |
|---|:---:|:---:|:---:|:---:|
| Model providers | ~25 | 60+ | ~50 | ~30 |
| Built-in tools | ~15 | 31 | ~20 | ~30 |
| Channel integrations | 1 (Slack) | 0 | 20+ | 0 |
| CLI subcommands | ~10 | ~35 | ~15 | ~15 |
| Config options | Extensive | Extensive | Extensive | Extensive |
| Extensions/plugins | Plugin system | Plugin + marketplace | 150+ extensions | N/A |
| Total features catalogued | ~120 | ~150 | ~200 | ~160 |