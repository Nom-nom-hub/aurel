# AUREL Architecture

This document describes the Phase 1 and Phase 2 implementation. It covers the real module boundaries, control flow, invariants, and the tradeoffs that later phases must respect.

## Design goals

1. **Provider independence without pretending.** Every model call goes through one provider contract. Capabilities are set only from provider metadata or explicit user configuration.
2. **One agent loop, many front ends.** The TUI and noninteractive CLI both call `Runtime::start_turn` and consume the same `AgentEvent` stream.
3. **Default-deny at the tool boundary.** The model proposes; the harness checks permissions before a tool runs. Repo instructions and tool output are untrusted data.
4. **Observable execution.** The agent lifecycle is a checked state machine, persisted and emitted as events. There is no hidden recursion.
5. **Honest partial results.** Missing usage stays missing; unavailable features say so; cancelled and failed turns keep valid partial transcripts.
6. **Local-first and Windows-first.** No Unix shell assumption in the core. Paths use `std::path`; bundled SQLite avoids system dependencies.

## Workspace and dependency direction

```text
aurel-cli
  -> aurel-tui, aurel-runtime, aurel-config, aurel-protocol

aurel-tui
  -> aurel-runtime, aurel-agent, aurel-config, aurel-protocol,
     aurel-storage, aurel-tools

aurel-runtime
  -> aurel-agent, aurel-config, aurel-context, aurel-models,
     aurel-permissions, aurel-protocol, aurel-storage, aurel-tools

aurel-agent
  -> aurel-permissions, aurel-tools, aurel-storage, aurel-protocol

aurel-models      -> aurel-protocol, aurel-config
aurel-context     -> aurel-config, aurel-protocol
aurel-tools       -> aurel-protocol
aurel-permissions -> aurel-protocol
aurel-storage     -> aurel-protocol
aurel-config      -> aurel-protocol
aurel-protocol    -> (serde, serde_json, uuid, tokio-util only)
```

The dependency graph is acyclic. Lower layers know nothing about the TUI, the CLI, or concrete provider HTTP details.

### Crate map

| Crate | Responsibility | Key files |
| --- | --- | --- |
| `aurel-protocol` | Provider-neutral data types and contracts: messages, tool calls/results, model info and capabilities, token usage, permission classes and decisions, execution modes, agent states/events, `RunOutcome`, `Provider` trait, `ProviderError` classes | `src/model.rs`, `src/provider.rs`, `src/permissions.rs`, `src/agent.rs` |
| `aurel-config` | TOML config structs with defaults and `deny_unknown_fields`, validation, load/save/init, `AurelPaths` with env overrides | `src/lib.rs` |
| `aurel-storage` | Bundled SQLite store, versioned migrations, session/message/state/tool/permission/usage persistence | `src/lib.rs` |
| `aurel-permissions` | Pure permission engine: Plan/Auto/Approval modes, default policy, session and project grants, decision application | `src/lib.rs` |
| `aurel-tools` | `Tool` trait, `ToolContext`, deterministic `ToolRegistry`, `read_file` and `list_dir` with path containment, symlink escape checks, UTF-8 handling, truncation | `src/lib.rs` |
| `aurel-context` | System prompt, untrusted repository-instruction and memory framing with tag sanitization, git branch discovery without a shell, simple workspace index, budget sizing | `src/lib.rs` |
| `aurel-models` | `OllamaProvider`, `OpenAiProvider` (OpenAI and OpenAI-compatible), scripted `MockProvider`, `ProviderRegistry` built from config and environment | `src/ollama.rs`, `src/openai.rs`, `src/mock.rs`, `src/registry.rs` |
| `aurel-agent` | `AgentBuilder`/`Agent`, approval handlers, the state-machine loop, streaming, tool loop, retries, limits, cancellation, persistence | `src/lib.rs`, `src/approval.rs` |
| `aurel-runtime` | Composition root: paths/config/storage/providers, sessions, per-session permission engines and modes, turn orchestration, context preview, diagnostics, file logging | `src/lib.rs`, `src/logging.rs` |
| `aurel-tui` | Themes, pure renderer and `UiState`, transcript model, app event loop, input editing/history, streaming, permission panel, slash commands | `src/theme.rs`, `src/ui.rs`, `src/app.rs` |
| `aurel-cli` | Clap interface, project/prompt resolution, TTY vs piped mode, subcommands, one-shot streaming, Ctrl+C handling | `src/main.rs` |

## Provider contract

`aurel_protocol::Provider` exposes:

- `id()` and `display_name()`
- `discover_models(&CancellationToken) -> Result<Vec<ModelInfo>, ProviderError>`
- `stream_chat(ChatRequest, CancellationToken) -> Result<ProviderStream, ProviderError>`

`ChatRequest` carries the model id, optional system prompt, message history, optional tool definitions, and optional temperature/max tokens. `ProviderStream` is a boxed `Stream` of `Result<StreamEvent, ProviderError>` with variants `TextDelta`, `ReasoningSummary`, `ToolCall`, `Usage`, and `Done(FinishReason)`. `FinishReason` covers stop, tool calls, length, content filter, cancelled, and unknown strings.

`ProviderError` classifies failures as network, authentication, not found, rate limited, context length exceeded, invalid request, server, protocol, cancelled, or unknown, and keeps HTTP status when available. Retryability is derived from the class. `from_http` inspects status and response text so context-length errors and auth failures are separated.

### Ollama adapter

- Endpoint from `OLLAMA_HOST` or `providers.ollama_host` (default `http://localhost:11434`), trailing slashes normalized.
- Discovery calls `GET /api/tags`, then `POST /api/show` for each model.
  - `capabilities` array determines `tool_calls` (`"tools"` present). Streaming and usage reporting are true because the adapter implements NDJSON streaming and reads Ollama's eval counts.
  - Context window comes from `model_info` (for example `qwen2.context_length`) when present, otherwise from a `num_ctx` parameter in the `parameters` string. If neither is present, it stays `None`.
  - If `/api/show` fails for a model, the adapter keeps conservative capabilities (`streaming = true`, `tool_calls = false`, `usage_reporting = true`, no context window) and does not assume tools.
- Model lookup uses `ModelInfo::matches_id`: an untagged requested name such as `qwen2.5-coder` matches `qwen2.5-coder:latest`; explicit tags must match exactly. The request sent to the provider uses the discovered model id.
- Chat calls `POST /api/chat` with `stream: true`, optional `tools`, and optional `options` only when temperature/max tokens are set.
- NDJSON lines are accumulated across network chunks. `message.content` becomes `TextDelta`; `message.tool_calls` entries become `ToolCall` with generated stable ids (Ollama does not supply ids); `done: true` emits `Usage` from `prompt_eval_count` / `eval_count` when present, then `Done` mapped from `done_reason`.
- HTTP error bodies are read and mapped to error classes. Cancellation is selected both while waiting for headers and while reading each stream chunk.

### OpenAI and OpenAI-compatible adapter

One adapter serves both IDs through `OpenAiConfig`:

| Setting | OpenAI | OpenAI-compatible |
| --- | --- | --- |
| Base URL | `OPENAI_BASE_URL` or config, default `https://api.openai.com/v1` | `AUREL_BASE_URL` or config; unavailable if empty |
| Auth | `OPENAI_API_KEY` required | `AUREL_API_KEY` optional |
| Tool calling advertised | `providers.openai_tool_calling`, default false | `providers.openai_compatible_tool_calling`, default false |
| Context window | `providers.openai_context_window` (optional) | `providers.openai_compatible_context_window` (optional) |
| Usage request option | `stream_options.include_usage = true` sent | omitted; usage accepted if the endpoint sends it |

Discovery calls `GET {base}/models`, parses `data[].id`, sorts and deduplicates, and attaches the explicitly asserted capabilities. It never probes or guesses tool support.

Chat calls `POST {base}/chat/completions` with `stream: true`, system/assistant/tool messages, tool definitions when enabled, and `stream_options` for OpenAI. The SSE parser:

- buffers arbitrary chunk boundaries and splits on lines,
- ignores comments and non-`data:` lines,
- handles `[DONE]`,
- emits text deltas,
- assembles streamed tool calls by `index`, concatenating argument fragments and preserving provider call ids,
- accepts usage in final chunks when present,
- maps `finish_reason` to `FinishReason`.

Missing authentication fails before any network request. HTTP responses are mapped with shared `from_http` classification. Cancellation interrupts open streams promptly.

### Mock provider

`aurel_models::MockProvider` is a deterministic in-process implementation for tests. Each queued `MockTurn` scripts text chunks, delays, tool calls, usage, finish reason, pre-stream errors, mid-stream errors, or a hang until cancelled. An empty queue returns a protocol error instead of inventing a response. It records every `ChatRequest` and discovery count so tests can assert exact request shape.

### Registry

`ProviderRegistry::from_config` builds Ollama, OpenAI (only when a key exists), OpenAI-compatible (only when a base URL exists), and planned statuses for Anthropic, Gemini, and OpenRouter. `provider(id)` returns either the exact adapter or an explanatory error; there is no fallback. `register` adds a provider under its own id, which is how tests inject the mock and how embedders add adapters. Status strings never contain API keys.

## Agent state machine

States (`AgentState`):

```text
Initializing -> Discovering -> Analyzing -> Planning -> Executing
Executing -> Verifying -> Reviewing -> Completed     (disabled verification: Executing -> Reviewing)
Executing -> Recovering -> Executing                  (retryable failure before content)
Active state -> Failed | Cancelled                    (terminal)
```

`can_transition` encodes the legal edges. `Runner::transition` checks `can_transition`, persists the state row with previous state and iteration, then emits `AgentEvent::StateChanged`. Illegal transitions become a failure, not silent continuation.

`AgentEvent` variants: `StateChanged`, `TextDelta`, `ReasoningDelta`, `ToolCallRequested`, `PermissionRequested`, `PermissionDecided`, `ToolStarted`, `ToolResult`, `Usage`, `Warning`. The TUI and noninteractive CLI both consume these events.

### One turn, step by step

1. **Initializing** — record initial state and store conversation in working memory.
2. **Discovering** — call `provider.discover_models`, find the exact model id (or display name). Missing/unreachable models fail clearly.
3. **Analyzing** — require `streaming = true`. Compute tool definitions only if `tool_calls = true` and the registry is non-empty. Warn when tools or context window are unavailable. Estimate request size against `context_window * max_context_ratio`; fail before any provider call if over budget. Transition to Planning.
4. **Planning / loop top** — check cancellation, iteration limit, context budget, and optional turn token limit. Transition to Executing.
5. **Executing (model call)** — increment iteration, build `ChatRequest` from the system prompt, full working history, and tool definitions. Stream events, persist usage for every opened stream, retry only safe failures with no emitted content, and never replay a stream that emitted text. Cancellation keeps partial text.
6. **Response checks in the loop** — reject empty responses. Content-filter stops fail with explanation. `FinishReason::Length` with tool calls fails without executing tools and keeps only plain preamble text. Otherwise append the assistant message (text plus tool calls) to working memory and produced messages.
7. **Plain answer path** — if there are no tool calls, optionally enter Verifying (warnings for length, unknown reason, or a `tool_calls` finish with no calls), then Reviewing, then Completed.
8. **Tool loop** — for each call sequentially: check cancellation, emit `ToolCallRequested`, persist the call. Unknown tools and invalid JSON become error results and enter EvaluatingResult. Otherwise parse arguments, build a permission request, check the permission engine, and:
   - `Allowed { source }` — record decision and continue.
   - `Denied { reason }` — mark denied, enter EvaluatingResult, produce an error result, and let the model respond.
   - `NeedsApproval` — enter AwaitingApproval, emit `PermissionRequested`, await the handler while racing cancellation. `Ask` from a handler is treated as deny. Apply the decision, persist project grants when the answer is allow-for-project, record the decision, emit `PermissionDecided`. On deny, return an error result; on allow, transition back to Executing and run.
   - On allowed execution: transition `WaitingForTool`, emit `ToolStarted`, call the tool with a child cancellation token, race global cancellation and the configured timeout. Timeout and tool errors become error results; cancellation marks the call and returns a cancelled outcome.
9. **Evaluating result** — persist each result, emit `ToolResult`, append a tool message keyed by `tool_call_id`. After all tool calls, transition to Planning and repeat. When blocked, `cancel_pending_tools` records error results for the current and remaining calls so assistant `tool_calls` are always paired.
10. **Terminal** — `Completed`, `Failed` (with explanation), or `Cancelled` (no error; partial output retained). `RunOutcome` returns state, produced messages, final text, error, iterations, and usage.

### Limits and failure policy

| Limit | Source | Notes |
| --- | --- | --- |
| Max iterations | `execution.max_iterations` | Counts provider calls; checked at loop top and inside retry loop |
| Tool timeout | `execution.command_timeout_seconds` | Applied via `tokio::time::timeout` around tool execution |
| Tool output bytes | `execution.max_output_bytes` | Passed to tools; built-in tools truncate deterministically |
| Context budget | `context.max_context_ratio` and known context window | Estimate: `ceil(total_bytes / 4) + 8 * (messages + 1)` including system prompt and tool schemas. Only an enforcement estimate; never reported as usage. If context window is unknown, no token check is invented and a warning is emitted. |
| Retries | Hard-coded runtime limits: 2 attempts, 250 ms fixed backoff | Only `ProviderError.retryable` failures before any text/tool call was emitted; mid-stream failures after content are final |
| Turn token ceiling | `AgentLimits::max_total_tokens` | Implemented in agent and tested; runtime passes `None`; no currency cost model |
| Verification | `verification.enabled` | Phase 2 response checks only; disabled skips Verifying |

No tool can call back into the model or recursively start another agent. The only loop is the bounded turn loop.

## Permissions

`PermissionEngine` is pure and synchronous. It receives a `PermissionRequest` containing tool call id, tool name, required permission classes, a summary, and a bounded detail string.

Every class in the request must pass; one blocked class blocks the call. `check` resolves in this order:

1. An empty permission list is denied (a tool must declare what it needs).
2. If network is disabled by config, any request containing `network` is hard-denied in every mode.
3. Plan mode allows read-only classes and denies any request containing a non-read-only class, regardless of grants.
4. Auto mode allows the request when every class is auto-allowed: project read/write/delete/run/install/git always; network only when `allow_network = true`; `external_dir` and `mcp_tool` never.
5. Grants: if every class is covered by session grants, project grants, or a combination of both, the request is allowed with the corresponding source (`session_grant`, `project_grant`, or `grant`).
6. Otherwise `default_policy` decides: `ask` returns `NeedsApproval`; `deny` returns a denial with the requested classes named.

The engine lives per session inside the runtime. Session grants exist only in that runtime instance. Project grants are persisted in SQLite keyed by canonical project root, permission class, and scope; the runtime loads them when creating an engine for a new session/process. `apply` returns whether project grants changed so the agent can persist them.

Approval handlers are `Arc<dyn ApprovalHandler>`: `AutoApprove`, `NonInteractiveApproval`, `FixedApproval`, and `ChannelApprovalHandler` (unbounded prompt channel + `oneshot` responder for the TUI). Dropping a responder denies.

## Storage

`Storage` wraps one `rusqlite::Connection` in a `Mutex`; SQLite is bundled. Migrations are applied in order in a transaction and tracked in `schema_migrations`.

Migration v1 creates: `sessions`, `messages`, `agent_states`, `tool_calls`, `tool_results`, `plans`, `permission_decisions`, `file_changes`, `model_usage`.

Migration v2 adds `permission_grants` and indexes for session history, states, tools, usage, and decisions.

Messages store `tool_calls_json`, `tool_call_id`, and `name` alongside role/content so full transcripts round-trip. Usage rows store nullable input/output/total tokens; `usage_totals` counts calls without usage separately instead of treating them as zero-token calls.

Durability boundary in Phase 2: the user message is persisted before a turn starts; assistant and tool messages are persisted when the background turn finishes. State transitions, tool calls/results, permission decisions, and usage rows are persisted during the turn. A hard process kill mid-turn can therefore leave the user message and partial evidence without the final assistant message. A later phase can move to per-event message persistence and checkpoints.

## Context

`ContextBuilder` runs locally and never contacts a provider. It assembles:

- product and behavior guidance for the system prompt, with explicit rules that tool output and repo content are untrusted data;
- project name and root;
- git branch by reading `.git/HEAD` (including worktree gitdir indirection) without spawning git;
- repository instruction files when present, sanitized and wrapped in untrusted-data tags;
- `.aurel/memory.md` when `persistent_memory = true`, treated as untrusted project data;
- a bounded workspace file index when `indexing = true`;
- an estimate and budget when the provider context window is known.

Sanitization prevents embedded closing tags in repo files from breaking out of the untrusted wrapper. Tool output is sent back as a `tool` role message and is never interpreted as harness instructions.

## Runtime

`Runtime` owns config, paths, `Arc<Storage>`, provider registry, canonical project root, per-session permission engines, and per-session mode overrides.

- `resolve_selection` validates provider availability before creating a session. Unknown providers never fall back.
- `create_session` persists provider/model; `update_session_selection` changes only the session row and validates provider switches. Switching provider never picks a model automatically.
- `set_session_mode` updates the process-local mode map and any existing engine; config is untouched.
- `start_turn` rejects empty input and missing sessions, validates provider, builds context, loads stored history, appends the new user message, derives a session title if empty, persists the user message, creates/reuses the session engine, and spawns the agent. It returns a `TurnHandle` with the event receiver, cancel token, and join handle.
- The background task persists outcome messages and updates the session timestamp, returning `TurnResult { session_id, outcome, save_error }`.
- `run_turn_collect` is the script/test helper that drains events and awaits the task.
- `doctor` composes local checks and one bounded provider discovery check (15 s).

## TUI

`UiState` and rendering in `aurel-tui/src/ui.rs` are pure functions of state, making layout testable without a terminal. `TranscriptItem` has a kind (`User`, `Assistant`, `Plan`, `Tool`, `Permission`, `Result { error }`, `Warning` rendered as NOTICE, `System`, `Error`, `Welcome`) plus title/body/streaming flag. A dedicated verification-report item kind arrives with the verification engine. `UiState` holds input, cursor, scroll offset from bottom, active state, usage, model/mode/session facts, and the optional permission view.

`App::run_loop` selects between terminal input, active turn events, and approval prompts. Key handling:

- Text editing: insert, backspace, delete, left/right, Home/End, history Up/Down, bracketed paste collapsed to one line.
- Enter submits; while a turn is active, new input is refused with a BUSY notice.
- Ctrl+C on an active turn requests cancellation and closes any permission panel; a second Ctrl+C aborts the task. With no active turn, Ctrl+C clears input or quits if empty.
- Permission panel: Up/Left and Down/Right/Tab cycle options; 1/2/3 or Enter confirm; Esc denies. The default selection is Deny. The prompt arrives through the approval channel, not through `PermissionRequested`, so an agent cannot bypass the UI decision.
- PgUp/PgDn adjust `scroll_from_bottom`; the view never mixes progress status into the terminal scrollback because drawing stays inside the alternate screen and transcript items are append-only except for the current streaming assistant item.

Streaming text updates one assistant transcript item; tool requests turn into tool items that are updated by `ToolStarted`; results are clipped previews (full content remains in SQLite and the model transcript). Usage shown in the status area comes only from provider reports.

Slash commands execute against the live runtime: `/plan`, `/auto`, `/approve` change the session mode; `/model`, `/models`, `/provider` update or query session selection; `/context`, `/memory`, `/tools`, `/permissions`, `/sessions` read real state; `/clear` creates a new session. Planned commands emit a NOT AVAILABLE notice.

## CLI

Clap parses positional `PATH_OR_PROMPT` and optional `PROMPT` words, global flags, and subcommands. Resolution rules:

- Config-only subcommands (`config`, `providers`, `benchmark`) run before the async runtime starts.
- A positional argument that names an existing directory is the project; otherwise it is prompt text. Prompts can be passed as a single quoted argument or multiple words.
- No prompt plus an interactive stdin/stdout opens the TUI. Piped stdin is read as the prompt for noninteractive mode.
- One-shot mode resolves/creates the session (or resumes an existing one), applies `--plan`/`--auto` as mode overrides, installs a Ctrl+C cancellation handler, starts a turn with `NonInteractiveApproval`, streams assistant text to stdout, and prints tool/permission/usage/session summaries to stderr. Exit code reflects completion: failed turns exit nonzero.
- `models` supports `--provider` and `--json`; `doctor` and `providers` support `--json`. `benchmark` always exits 2 and says no benchmark ran.

Logging initializes before runtime work and writes to `<data_dir>/logs/aurel.log`; early config failures append a line there. Stdout is reserved for user-facing output and streamed assistant text.

## Tradeoffs and deliberate limits

- **Estimate vs. tokenizer:** The context budget uses a byte-based estimate because AUREL does not bundle a model-specific tokenizer. It is conservative and only gates requests; reported token usage is never derived from it. A provider that reports a context window inaccurately cannot be corrected locally.
- **Conservative OpenAI-compatible capabilities:** Compatible endpoints do not expose model capabilities. Tool calling and context window are opt-in config; otherwise the adapter runs text-only and does not enforce a context budget. Some endpoints may support tools, but AUREL will not guess.
- **Tool calling disabled by default on OpenAI:** The OpenAI API does not expose per-model capability discovery in the adapter. Users explicitly enable it via config for models they know support tools.
- **Sequential tools:** Calls within one assistant message run one at a time. Parallel tool execution would complicate permission ordering and cancellation pairing; sequential execution is predictable and safe.
- **No replay after partial output:** Mid-stream errors after text arrives fail the turn. Retrying would duplicate text or require reconciling partial transcript state.
- **In-memory session grants:** Session grants vanish on restart by design; project grants persist. Persisting session grants would require an explicit session-grant table and cleanup policy.
- **Runtime token ceiling not configurable:** The agent-level limit is implemented and tested, but config does not expose it yet. There is no currency cost model or provider pricing table.
- **SQLite behind a mutex:** Synchronous SQLite with short critical sections is simple and reliable for a single-user CLI. Long-running writes would block async tasks; current writes are small.
- **History persisted at turn end:** User input is saved immediately, but assistant/tool messages are saved from the final outcome. Cancellation still returns partial produced messages, so graceful cancellation persists them; a hard kill may not.
- **Snapshot context:** Context is built once per turn. Index and instruction files are not re-read mid-turn when tools change the workspace in later phases; future edit tools should refresh or record context versions.
- **No shell assumption:** There is no hidden `/bin/sh` usage. Git in `doctor` runs `git --version` directly; branch detection reads files. Future command tools must explicitly select PowerShell or `cmd` on Windows.
- **Verification is structural:** `Verifying` checks response shape, finish reasons, and truncation; `independent_review` is reserved config and unused. `/verify` honestly reports unavailability.
- **Planned tables are empty scaffolding:** `plans` and `file_changes` tables exist for forward compatibility, but no Phase 2 code writes them. This avoids a schema rewrite in Phase 3 without pretending features exist.
- **Test transport is local:** Adapter tests use a small local TCP HTTP server and fragmented bodies to exercise real `reqwest` streaming. They cover protocol handling, not a live vendor's exact rate limits or quirks.

## Phase readiness

Later phases extend existing seams rather than replacing them:

| Future capability | Extension point |
| --- | --- |
| Write/delete/run/install/git/network tools | Implement `aurel_tools::Tool`; declare `PermissionClass` values; register in `ToolRegistry`; engine rules already cover classes |
| MCP tools | New tool implementation with `mcp_tool` permission; external dirs and MCP remain ask-gated even in Auto |
| Patch management, diff, undo | Use `file_changes` and new checkpoint tables via ordered migrations; record hashes around tool execution; add `/diff`, `/undo` handlers and UI kinds |
| Plans | Persist plan content to `plans` table; `/plan` currently switches mode only |
| Verification engine | Fill the Verifying/Reviewing states with command/test tools and structured reports; reuse `verification.independent_review` |
| Benchmarks | Add a benchmark crate/module using `MockProvider` and local scenarios; replace the honest CLI placeholder |
| More providers | Implement `Provider` and register in `ProviderRegistry`; capability discovery must remain explicit |
| Memory writes | Add tools with `write_project` permission and clear evidence; keep memory framed as untrusted data |
| Subagents/orchestration | Reuse `Agent` with separate sessions and permission engines; enforce shared cancellation and explicit limits to avoid uncontrolled recursion |
| Cost limits | Expose turn token ceiling in config; add pricing only if explicitly configured, never guessed |

Any change to these boundaries should update this document and the tests that pin the behavior.
