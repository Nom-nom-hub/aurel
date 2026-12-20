# AUREL Architecture

This document describes the Phase 1–3 implementation: real module boundaries, control flow, invariants, and tradeoffs that later phases must respect.

## Design goals

1. **Provider independence without pretending.** Every model call goes through one provider contract. Capabilities come only from provider metadata or explicit configuration.
2. **One agent loop, many front ends.** The TUI and noninteractive CLI both call the runtime on the same agent path and consume the same `AgentEvent` stream.
3. **Default-deny at the tool boundary.** The model proposes; the harness checks permissions before a non-control tool runs. Repository instructions and tool output are untrusted data.
4. **Observable execution.** The agent lifecycle is a checked state machine, persisted and emitted as events. There is no hidden recursion.
5. **Honest partial results.** Missing usage stays missing; unavailable features say so; cancelled and failed turns keep valid partial transcripts; truncation is visible.
6. **Reversible workspace edits.** Every file mutation is journaled with pre-image, post-image, and tool call id before it can be rolled back.
7. **Local-first and Windows-first.** Paths use `std::path`; commands select PowerShell or `cmd` explicitly on Windows; bundled SQLite avoids system dependencies.

## Workspace and dependency direction

```text
aurel-cli
  -> aurel-tui, aurel-runtime, aurel-agent, aurel-config, aurel-protocol

aurel-tui
  -> aurel-runtime, aurel-agent, aurel-config, aurel-protocol,
     aurel-storage, aurel-tools

aurel-runtime
  -> aurel-agent, aurel-config, aurel-context, aurel-models,
     aurel-permissions, aurel-protocol, aurel-storage, aurel-tools

aurel-agent
  -> aurel-permissions, aurel-tools, aurel-storage, aurel-protocol

aurel-models      -> aurel-protocol, aurel-config
aurel-context     -> aurel-config, aurel-protocol, aurel-tools
aurel-tools       -> aurel-protocol
aurel-permissions -> aurel-protocol
aurel-storage     -> aurel-protocol
aurel-config      -> aurel-protocol
aurel-protocol    -> (serde, serde_json, uuid, tokio-util only)
```

The dependency graph is acyclic. The agent never owns a model adapter or UI; context assembly lives in the runtime so the agent receives finished system prompt and working messages.

### Crate map

| Crate | Responsibility | Key files |
| --- | --- | --- |
| `aurel-protocol` | Provider-neutral types and contracts: messages, tool calls/results, model capabilities, usage, permissions, execution modes, agent states/events, `Plan`/`PlanStep`/`PlanStatus`/`PlanStepStatus`/`PlanDecision`, `RunOutcome`, `Provider` trait, errors | `src/model.rs`, `src/provider.rs`, `src/permission.rs`, `src/agent.rs`, `src/plan.rs` |
| `aurel-config` | TOML config with defaults and `deny_unknown_fields`, validation, load/save/init, `AurelPaths` with env overrides | `src/lib.rs` |
| `aurel-storage` | Bundled SQLite, versioned migrations, sessions/messages/states/tool evidence, plans, checkpoints, patch journal, permission decisions and grants, usage | `src/lib.rs` |
| `aurel-permissions` | Pure permission engine: modes, default policy, session/project grants, decisions, grant revocation/policy edits | `src/lib.rs` |
| `aurel-tools` | `Tool` trait, `ToolContext`, deterministic registry of 17 built-in tools, path containment, walker/glob/grep, file mutations, command runner with process-tree cancellation, Git tools, plan control tools | `src/lib.rs`, `src/walk.rs`, `src/basic.rs`, `src/fs_tools.rs`, `src/command.rs`, `src/control.rs` |
| `aurel-context` | System prompt, untrusted instruction/memory framing with tag sanitization, git branch discovery, project map, open files, quota-based `assemble`, deterministic token estimate, visible truncation report | `src/lib.rs` |
| `aurel-models` | `OllamaProvider`, `OpenAiProvider`, `MockProvider`, `ProviderRegistry` from config/environment | `src/ollama.rs`, `src/openai.rs`, `src/mock.rs`, `src/registry.rs` |
| `aurel-agent` | `AgentBuilder`/`Runner`, approval and plan-approval handlers, state-machine loop, streaming, tool loop, plan gate, journaling, bounded repair, limits, cancellation, persistence | `src/lib.rs`, `src/approval.rs`, `src/journal.rs` |
| `aurel-runtime` | Composition root: paths/config/storage/providers, sessions, permission engines/modes/policy edits, context assembly, plan approval plumbing, turn orchestration, unified diff, rollback, diagnostics, logging | `src/lib.rs`, `src/diff.rs`, `src/rollback.rs`, `src/logging.rs` |
| `aurel-tui` | Themes, pure renderer and `UiState`, transcript model, app event loop, permission/plan panels, diff styling, slash commands | `src/theme.rs`, `src/ui.rs`, `src/app.rs` |
| `aurel-cli` | Clap interface, project/prompt resolution, TTY vs piped mode, subcommands, one-shot streaming, `--rollback-session`, Ctrl+C handling | `src/main.rs` |

## Provider contract

`aurel_protocol::Provider` exposes `id()`, `display_name()`, `discover_models(&CancellationToken) -> Result<Vec<ModelInfo>, ProviderError>`, and `stream_chat(ChatRequest, CancellationToken) -> Result<ProviderStream, ProviderError>`.

`ChatRequest` carries model id, optional system prompt, messages, optional tool definitions, and optional temperature/max tokens. `ProviderStream` is a boxed stream of `TextDelta`, `ReasoningSummary`, `ToolCall`, `Usage`, and `Done(FinishReason)`. `ProviderError` classifies network, authentication, not found, rate limited, context length, invalid request, server, protocol, cancelled, and unknown failures; retryability derives from the class.

- **Ollama:** `/api/tags` discovery, per-model `/api/show` capability and context-window detection (no assumed tools on failed show), NDJSON streaming `/api/chat`, generated stable ids for model tool calls, usage from eval counts, cancellation across waits and chunks.
- **OpenAI / OpenAI-compatible:** one adapter, `GET /models` discovery, SSE `POST /chat/completions`, streamed tool-call assembly by index, usage when present, `stream_options.include_usage` for OpenAI. Tool calling and context window are opt-in config for both; compatible endpoints require a base URL. Missing auth fails before any network request.
- **MockProvider:** deterministic scripted turns (text chunks, delays, tool calls, usage, finish reasons, pre/mid-stream errors, hangs) for tests. Empty queue returns a protocol error instead of inventing a reply. Records every request and discovery count.

The `ProviderRegistry` builds adapters only when configured and lists planned providers without adapters. `Runtime::register_provider` injects test or embedder providers. Unknown providers never fall back.

## Agent state machine, plans, and repair

States: `Initializing`, `Discovering`, `Analyzing`, `Planning`, `AwaitingApproval`, `Executing`, `WaitingForTool`, `EvaluatingResult`, `Recovering`, `Verifying`, `Reviewing`, `Completed`, `Failed`, `Cancelled`. `can_transition` is the single authority; every transition is checked, persisted, and emitted as `StateChanged`. Illegal transitions fail the turn.

`AgentEvent` variants: `StateChanged`, `TextDelta`, `ReasoningDelta` (short provider summaries only), `ToolCallRequested`, `PermissionRequested`, `PermissionDecided`, `ToolStarted`, `ToolResult`, `PlanProposed`, `PlanUpdated`, `PlanDecided`, `Usage`, `Warning`.

### Plan model

`Plan { title, summary, steps, status }`; `PlanStep { title, description, target_files, rationale, done_check, status }`. `Plan::validate()` bounds title/summary/steps (max 30), files per step (max 20), requires non-empty rationale/done-check, and rejects escaping target paths. Two control tools are registered like normal tools but intercepted by the agent loop and exempt from the permission prompt (they only touch harness state):

- `submit_plan` parses strict JSON, saves the plan as `Proposed`, emits `PlanProposed`. In Plan mode the turn transitions to `AwaitingApproval` and awaits `PlanApprovalHandler` raced with cancellation.
  - `Approve`: plan becomes `Approved`, persisted, `PlanDecided`/`PlanUpdated` emitted, the session's permission engine switches to Approval mode (so mutating tools still pass the permission gate), transition to `Executing`, and a tool result tells the model to execute steps in order.
  - `Edit`: plan status `Draft`, `PlanDecided`/`PlanUpdated`, turn stops via `finish_plan_stop` with "No changes were made. Describe the changes you want." (In the TUI this is the Edit panel action; it is a request-changes loop, not an inline text editor.)
  - `Reject`: plan status `Rejected`, turn stops without writes or commands.
  - In Approval or Auto mode the plan gate is skipped: the plan is recorded as Approved with source `approval_mode` or `auto`, and execution continues through the permission gate.
- `update_plan_step` accepts `step` (1-based), `status` (`in_progress|done|failed|skipped|pending`), optional `note`; rejects extra keys, out-of-range steps, changing a terminal step, or skipping earlier non-terminal steps. It updates the latest plan, sets plan `InProgress`/`Completed`/`Failed`, records a checkpoint on `Done`, persists, and emits `PlanUpdated`. Resuming loads the latest plan so the model continues from done steps.

Control tools bypass the interactive permission check with a `PermissionDecided` source of `control`; every other tool goes through the engine. Approval handlers are `AutoApprovePlans`, `NonInteractivePlanApproval` (rejects, fail-closed), `FixedPlanApproval`, and `ChannelPlanApprovalHandler` (prompt channel + oneshot responder for the TUI). Dropping a plan responder rejects.

### One turn, step by step

1. **Initializing** — record initial state and working conversation.
2. **Discovering** — discover models and resolve the exact model. Runtime context assembly has already used config or cached discovery for the window.
3. **Analyzing** — require `streaming = true`; expose tool definitions only when `tool_calls = true`; estimate request size against the budget and fail before any provider call when over.
4. **Planning / loop top** — check cancellation, iteration limit, context budget, and token ceiling; prune oldest history groups when over budget while keeping the latest user request paired; transition to Executing.
5. **Executing (model call)** — stream, persist usage when opened, retry only safe failures with no emitted content, never replay after content, keep partial text on cancellation.
6. **Response checks** — reject empty responses and content-filter stops; reject length-truncated tool calls without executing them; append assistant message.
7. **Plain answer path** — optional structural Verifying (warnings only), Reviewing, Completed.
8. **Tool loop** — sequentially for each call: emit/persist `ToolCallRequested`; unknown tools and invalid JSON become paired error results; build permission request and check engine:
   - `Allowed { source }` — record/emit `PermissionDecided`.
   - `Denied { reason }` — record/emit denial, paired error result, continue evaluating.
   - `NeedsApproval` — enter AwaitingApproval, emit `PermissionRequested`, await handler/cancel. `Ask` is denied. Apply decision; persist project grant on `AllowProject`, persist session grant on `AllowSession`; record/emit `PermissionDecided`. Deny returns an error result; allow transitions back to Executing.
   - Before executing a non-control allowed tool, snapshot `affected_paths` pre-images; emit `ToolStarted`, run with child cancellation token under timeout; after completion record journal changes (pre/post/tool call id) and paired tool result. Denied tools never snapshot or mutate.
   - **Bounded repair:** after each tool result, transition to `EvaluatingResult`; an error increments `consecutive_tool_failures` and transitions `Recovering` with a warning while below the limit (3 = max_retries + 1). At the limit, fail clearly with "Stopping after N consecutive tool failures (repair limit ...)". A successful tool resets the counter.
   - `submit_plan`/`update_plan_step` run through `handle_control_tool`; cancellation pairs the current and remaining calls with error results.
9. **Terminal** — `Completed`, `Failed` with explanation, or `Cancelled` with partial output retained.

### Limits and failure policy

| Limit | Source | Notes |
| --- | --- | --- |
| Max iterations | `execution.max_iterations` (12) | Counts provider calls |
| Tool timeout | `execution.command_timeout_seconds` (120 s) | Applied around tool execution |
| Tool output bytes | `execution.max_output_bytes` (65,536) | Enforced by tools with visible truncation notice |
| Context budget | `context.max_context_ratio` (0.75) and known window | Estimate: `ceil(bytes / 4) + 8 * (messages + 1)` including system prompt and tool schemas; unknown window warns instead of inventing a budget |
| Provider retries | 2 attempts, 250 ms fixed backoff | Retryable errors only, before any content emitted |
| Tool repair | `max_retries + 1` = 3 consecutive failures | Bounded, then clear Failed outcome |
| Turn token ceiling | `AgentLimits::max_total_tokens` | Agent-level tested; runtime passes `None`; no currency cost model |
| Verification | `verification.enabled` | Structural response checks only; no test runner yet |

## Permissions

`PermissionEngine` is pure and synchronous. `PermissionRequest` carries tool call id, tool name, required classes, summary, optional bounded raw arguments (`detail`), and a short `risk` line.

Resolution order in `check`:

1. An empty permission list is denied.
2. If network is disabled by config, any request containing `network` is hard-denied in every mode.
3. Plan mode allows only read-only classes and denies any request containing a non-read-only class, regardless of grants.
4. Auto mode allows when every class is auto-allowed: project read/write/delete/run/install/git always; network only when `allow_network = true`; `external_directories` and `mcp_tools` never.
5. Grants allow when every class is covered by session grants, project grants, or both (`session_grant`, `project_grant`, `grant`).
6. `default_policy` decides: `ask` → `NeedsApproval`; `deny` → denial naming the classes.

The engine lives per session in the runtime. On first use it loads project grants for the canonical project root and session-scoped grants for the session id from SQLite, plus the process-local mode and any default-policy edit. `apply` returns whether project grants changed. The agent persists `AllowProject` as a project grant and `AllowSession` as a session grant (both survive `--resume`); decisions are recorded in `permission_decisions` with their source.

Runtime `PermissionEdit` supports allow/revoke session, allow/revoke project, clear session, and set default policy (`ask|deny`) for the process; `/permissions` calls it. Durable edits update SQLite only; `config.toml` is never rewritten. Approval handlers: `AutoApprove`, `NonInteractiveApproval`, `FixedApproval`, `ChannelApprovalHandler`. Dropped responders deny.

## Tool layer

`Tool` exposes `definition`, `required_permissions`, `summarize`, `risk`, `affected_paths`, `is_control`, `permission_request`, and `execute`. `ToolContext` carries canonical project root, max output bytes, cancellation token, and optional granted external dirs. `ToolRegistry::with_builtin_tools()` registers 17 tools in stable order.

- **Read-only:** `read_file` (inclusive range, UTF-8, cap, containment), `list_dir`, `glob` and `grep` via the walker (`walk.rs`) that respects `.gitignore`, skips symlinks and binaries, and detects languages/sizes for the project map.
- **Mutations:** `write_file`, `edit_file` (exact single replacement; missing or ambiguous fails loudly), `create_dir`, `delete_path` (refuses root and `.git`). Containment rejects absolute outside paths, `..`, and symlink escapes through existing parents. New paths are resolved through the nearest existing ancestor. External paths require the `external_directories` permission, which becomes `ToolContext::external_dirs_allowed`.
- **`run_command`:** validates args (`command`, `shell`, `cwd`, `installs_dependencies`), resolves cwd with the same containment rules, and uses pure `shell_invocation(target_os, shell, command)`: Windows defaults to `powershell.exe -NoLogo -NoProfile -NonInteractive -Command`, explicit `cmd` uses `cmd.exe /C`, Unix shells are rejected on Windows; non-Windows defaults to `/bin/sh -c`. `process_group(0)` on Unix and `taskkill /T /F` on Windows kill the command tree on cancellation; `kill -KILL -- -pgid` is used on Unix (the `--` is required by procps-ng). `read_capped` drains pipes while keeping at most limit+1 bytes; output is formatted with exit code, stdout, stderr, and a truncation notice when needed. Heuristics flag dependency installs and add `install_dependencies`.
- **Git:** `git_status`, `git_diff`, `git_log` require `read_project`; `git_add`, `git_commit`, `git_checkout_branch` require `modify_git`. Arguments and paths are validated (no option-like paths, no `.git` or escapes). Git itself changes are not journaled by the patch journal; use Git to review or revert them.
- **Control:** `submit_plan`, `update_plan_step`; direct `execute` refuses; flagged `is_control`.

## Context builder

`ContextBuilder::build` (static preview) and `ContextBuilder::assemble(ContextRequest { context_window, conversation, plan, open_files }) -> AssembledContext` live in `aurel-context`.

- Inputs: base system rules, repository instruction files (AGENTS.md-style) and memory, treated as untrusted data and wrapped with sanitized tags; project summary and `.gitignore`-aware project map from `aurel-tools` walker; open files; recent conversation and tool results; current plan.
- Deterministic estimator: `ceil(bytes / 4)`. When `context_window` is known, budget = `floor(window * max_context_ratio)`. Base rules, the latest user message, and the current plan are reserved first and protected (over-budget protected content is kept with warning and visible truncation line). Remaining budget is split by quotas: instructions 20%, project map 15%, open files 10%, conversation 25%, tool output 30%.
- Conversation trimming keeps the newest suffix, never drops the latest user request, and never leaves orphan tool results; trimming tool output replaces content with a visible omission marker while keeping pairing. Every truncated or omitted section produces a `ContextSection { kind, name, estimated_tokens, quota_tokens, included_bytes, original_bytes, truncated }` and a plain-language line in `truncations`.
- Without a known window, no token budget is invented: fixed byte caps apply and `warnings` says the budget cannot be enforced from metadata.
- Runtime supplies `open_files` from pending/in-progress plan target files plus recent `read_file`/`write_file`/`edit_file` call paths, validated to exist inside the project (max 8). Window resolution uses explicit config for OpenAI adapters, otherwise bounded (3 s) capability discovery cached by provider/model; `/context` (`Runtime::context_overview`) uses the same path plus stored history/plan and returns sections and sizes.

## Patch journal, diff, and rollback

- `aurel-agent/src/journal.rs` snapshots each `affected_paths` entry before a mutating tool: file bytes + FNV hash, or directory existence; external paths are skipped unless the `external_directories` permission was in the request. After execution it compares post-state and records changed files (`created|modified|deleted`) and directories (`dir_created|dir_deleted`) with pre/post images and hashes. Unchanged paths are not journaled.
- `aurel-runtime/src/diff.rs` implements unified diff without an external crate: line LCS, three lines of context, multiple hunks, `/dev/null` headers for create/delete, binary notice, and a 4,000-line omission cap. `session_diff_from_journal` aggregates each path's first pre-image and latest post-image for unrolled entries. `Runtime::session_diff` feeds `/diff`; TUI renders `ItemKind::Diff` lines colored green for `+`, red for `-`, accented `@@`, bold muted headers.
- `aurel-runtime/src/rollback.rs` rolls back unrolled journal entries in reverse order. It rejects unsafe relative paths (absolute, `..`, `.git`), resolves the nearest existing ancestor canonically to refuse symlink escapes, restores pre-images for modified/deleted files, removes created files and empty created directories, recreates deleted directories, marks successful entries rolled back, and reports `restored/removed/skipped/errors`. External paths are refused. `Runtime::rollback_session` uses the session's stored project root so `aurel --rollback-session <id>` works from another directory.

Rollback restores working-tree files only. It does not undo Git commits; committing during a session does not clear the journal or `/diff`.

## Storage

`Storage` wraps one `rusqlite::Connection` in a `Mutex`; SQLite is bundled. Migrations apply in order in a transaction and are tracked in `schema_migrations`.

- v1: `sessions`, `messages`, `agent_states`, `tool_calls`, `tool_results`, `plans`, `permission_decisions`, `file_changes`, `model_usage`.
- v2: `permission_grants` and indexes for history, states, tools, usage, decisions.
- v3: `patch_journal` (session, tool call id, path, change type, before/after images and hashes, rolled_back, timestamp), `checkpoints` (session, plan_id, step_index, note, timestamp), and `plans.updated_at`.

APIs include `save_plan`, `update_plan`, `latest_plan`, `list_stored_plans`, `record_checkpoint`, `list_checkpoints`, `latest_checkpoint`, `record_journal_entry`, `list_journal_entries(session, only_unrolled)`, `mark_journal_rolled_back`, `add_session_grant`, `list_session_grants`, `remove_session_grant`, `clear_session_grants`, plus project grant add/remove/list and permission-decision listing. Invalid stored plan JSON is a `StorageError::Data` error.

Durability boundary: the user message is persisted before a turn starts; assistant and tool messages are persisted when the background turn finishes. Plans, step updates, checkpoints, tool calls/results, permission decisions, journal entries, and usage rows are persisted during the turn.

## Runtime

`Runtime` owns config, paths, `Arc<Storage>`, provider registry, canonical project root, per-session permission engines, modes, and default-policy overrides.

- `engine_for_session` loads project grants, session grants, process mode, and policy override.
- `start_turn_with_plan_approval(request, approval, plan_approval)` validates input/session/provider, applies a mode override, resolves the context window, loads stored messages + new user message + latest plan + open files, calls `ContextBuilder::assemble`, persists the user message/title, emits any assembly warnings/truncations, builds the agent with the 17-tool registry, plan approval handler, limits, and cancellation, and spawns it. The background task saves outcome messages and returns `TurnResult`. `start_turn` delegates with `NonInteractivePlanApproval`; `run_turn_collect[_with_plan_approval]` drains events for scripts/tests.
- `context_overview` returns the full assembled next-request context; `context_preview` returns the static bundle using config or cached window.
- `apply_permission_edit` mutates engine state and persists durable grants; `permission_summary` reports mode/policy/grants.
- `session_diff` and `rollback_session` operate on journal entries using the runtime/session project root.
- `doctor` checks config, storage migration version, data dir, selected provider (15 s bound), tools, project/git, terminal.

## TUI

`UiState` and rendering in `aurel-tui/src/ui.rs` are pure; `build_transcript_lines` and panel heights are testable without a terminal. `TranscriptItem` kinds: `Welcome`, `User`, `Assistant`, `Plan`, `Diff`, `Tool`, `Permission`, `Result { error }`, `Warning` (NOTICE), `System`, `Error`.

- `UiState` holds input/cursor/scroll, state, usage, model/mode/session facts, optional `PermissionView` (tool, summary, permissions, risk, exact bounded detail, selected 0..2 default 2 = Deny), and optional `PlanView` (title, summary, up to four panel steps with files/rationale/done-check/status, more count, selected 0..2 default 2 = Reject).
- `App::run_loop` selects terminal input, active turn `AgentEvent`s, approval prompts, and plan prompts. Active prompt state is modal: permission handling takes priority, then plan handling, before text editing.
- Permission and plan keys: Left/Up, Right/Down/Tab cycle; 1/2/3 select directly; Enter confirms; Esc denies/rejects. Dropping a responder fails closed.
- On `PlanProposed`, the full plan is appended as a `PLAN` transcript item; `PlanUpdated` rewrites that item's status/steps; `PlanDecided` adds a system decision line. `ToolStarted` updates the matching tool item; streaming text updates one assistant item.
- `/context` calls `Runtime::context_overview` and prints every section with estimated tokens, quota, byte counts, and truncation flags; `/diff` pushes `ItemKind::Diff`; `/undo` calls rollback and prints its report; `/permissions` displays or parses edit forms; `/plan`, `/auto`, `/approve` change mode and explain gate semantics.
- PgUp/PgDn scroll; Ctrl+C cancels a turn (a second Ctrl+C aborts), clears pending permission/plan prompts, or exits when input is empty.

## CLI

Clap parses positional `PATH_OR_PROMPT` and optional prompt words, flags, and subcommands.

- Config-only subcommands run before the runtime starts.
- An existing directory positional is the project; other text is prompt. No prompt plus a TTY opens the TUI; piped stdin becomes the prompt.
- `--rollback-session <ID>` opens the runtime from the current directory, calls `Runtime::rollback_session(id)` (which uses the session's stored project root), prints the report, and exits 1 on rollback errors.
- One-shot mode resolves/creates/resumes the session, applies `--plan`/`--auto` mode overrides, starts a turn with `NonInteractiveApproval` and default `NonInteractivePlanApproval`, streams assistant text to stdout, prints tool/permission/usage/plan activity to stderr (plan text is printed on `PlanProposed`), and exits nonzero on failure. Noninteractive plans are saved and rejected, never executed.
- `models`, `doctor`, and `providers` support `--json`; `benchmark` exits 2 saying no benchmark ran.

Logging initializes before runtime work and writes to `<data_dir>/logs/aurel.log`; stdout is reserved for user-facing output and streamed assistant text.

## Tradeoffs and deliberate limits

- **Estimate vs. tokenizer:** The context estimator is byte-based because AUREL does not bundle model tokenizers. It gates requests; provider-reported usage is never derived from it.
- **Conservative compatible capabilities:** OpenAI-compatible endpoints need explicit tool-calling and context-window config; AUREL does not guess.
- **Plan edit is request-changes:** The panel's Edit action ends the turn so the user can describe changes; there is no inline plan text editor.
- **Control tools bypass prompts:** `submit_plan` and `update_plan_step` only validate/persist harness state; they are recorded with source `control` rather than prompting. Every external-effect tool still passes the engine.
- **Journal diff vs. Git:** `/diff` shows journaled, unrolled session changes, not `git diff HEAD`. Commits do not clear the journal; rollback does not revert commits. `.git` paths are refused.
- **External writes:** Allowed only with the `external_directories` grant; rollback refuses them because the project contains no safe root for them.
- **Sequential tools:** Calls within one assistant message run one at a time; this keeps permission ordering, journaling, and cancellation pairing predictable.
- **No replay after partial output:** Mid-stream provider errors after text arrives fail the turn rather than duplicating text.
- **Runtime token ceiling not configurable:** Agent-level limit exists and is tested; config does not expose it yet; no currency cost model.
- **SQLite behind a mutex:** Synchronous SQLite with short critical sections is simple for a single-user CLI.
- **Turn-end message persistence:** Graceful cancellation persists partial produced messages; a hard process kill mid-turn may only have the user message plus in-turn rows (states, tools, journal, plans).
- **Snapshot context:** Context is assembled once per turn; file edits during a turn are reflected in tool results and the journal, not re-read into the system prompt mid-turn.
- **Verification is structural:** `Verifying` checks response shape, finish reasons, and truncation; `independent_review` is reserved config. `/verify` reports unavailability.
- **Command cancellation uses process groups:** Unix relies on `process_group(0)` and `kill -KILL -- -pgid`; Windows uses `taskkill /PID <pid> /T /F` plus `child.kill()`. Both are cancellation-based; timeout tests on non-Linux hosts run in CI.

## Phase readiness

| Future capability | Extension point |
| --- | --- |
| Verification engine and `/verify` | Replace structural Verifying/Reviewing with test/build commands through `run_command` and permission checks; emit structured reports and a UI item kind |
| Benchmarks | New module/crate driving `MockProvider` and temp projects; replace the CLI placeholder only when real measurements exist |
| Network tool | New tool requiring `network`; engine already hard-denies when `allow_network = false` and Auto never prompts |
| MCP tools | New adapter requiring `mcp_tools`; Auto never auto-allows them; keep external input untrusted |
| Memory writes and semantic retrieval | New write tool (journaled, permissioned) and optional embedding provider; keep deterministic map as fallback |
| More providers | Implement `Provider`, register in `ProviderRegistry`, keep capability discovery explicit |
| Subagents/orchestration | Reuse agent sessions and engines with shared cancellation and explicit limits; no unbounded recursion |
| Hardening | Per-event message persistence, inline plan editing, richer external rollback roots, Git-aware diff policy, configurable token ceiling |

Any change to these boundaries should update this document and the tests that pin the behavior.
