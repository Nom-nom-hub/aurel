# AUREL

**AI engineering runtime.** A provider-independent AI coding CLI and agent harness written in Rust.

AUREL wraps language models in a real engineering harness: repository context, an explicit agent state machine, streaming responses, tool execution behind a default-deny permission boundary, cancellation, budgets, SQLite session history, and a dark-first Ratatui interface. Ollama is a first-class, local-first provider. OpenAI and OpenAI-compatible endpoints are also supported.

> **Status: Phase 1 and Phase 2 are implemented.** This is a working foundation, not the complete product. The current build is honest about what it does not have yet; see [Status](#status) and [Not in this build](#not-in-this-build).

## Quickstart

### 1. Build

Requirements: Rust stable (minimum declared: 1.80) and Cargo.

```bash
cargo build --release
```

The binary is `target/release/aurel` (`target\release\aurel.exe` on Windows). You can also install it with:

```bash
cargo install --path crates/aurel-cli
```

### 2. Local-first with Ollama

Install Ollama, start it, and pull a model (the default is `qwen2.5-coder`):

```bash
ollama pull qwen2.5-coder
ollama serve
aurel doctor
aurel
```

If Ollama is not already running as a service, keep `ollama serve` running in another terminal.

### 3. Run

```bash
aurel                                   # interactive TUI in the current project
aurel .                                 # interactive TUI for a specific project directory
aurel "Explain this repository"         # noninteractive one-shot, streamed to stdout
aurel . "Find the auth bug" --plan      # read-only plan mode for one project
aurel --auto "Add tests for parser"     # opt into unattended project tools for this run
aurel --resume                          # reopen the latest session for this project
aurel --session <id>                    # reopen a specific session
```

In the TUI, type a request and press Enter. Ctrl+C cancels a running turn gracefully; a second Ctrl+C aborts the task. Ctrl+C clears typed input, or exits when the input is empty. PgUp and PgDn scroll the conversation.

Noninteractive mode streams assistant text to stdout and tool/usage progress to stderr. It is designed for scripts and pipes:

```bash
aurel . "Summarize this repository" --plan > summary.txt
```

Noninteractive runs cannot answer approval prompts, so they fail closed: a tool that needs approval is denied unless `--auto` (or a previously saved project grant, or an explicit config mode) allows it.

## Commands

| Command | Purpose |
| --- | --- |
| `aurel` | Interactive TUI for the current directory |
| `aurel .` | Interactive TUI for the given project directory |
| `aurel "prompt"` / `aurel . "prompt"` | Noninteractive one-shot turn |
| `--model <MODEL>` | Model for a new session or override for a resumed session |
| `--provider <PROVIDER>` | `ollama`, `openai`, or `openai-compatible` |
| `--plan` | Read-only plan mode for this process |
| `--auto` | Explicit opt-in to unattended project tool execution for this process |
| `--resume` | Reopen the latest session for this project |
| `--session <ID>` | Reopen a specific session |
| `aurel models [--provider <ID>] [--json]` | Discover models and their reported capabilities |
| `aurel providers [--json]` | Show available, unconfigured, and planned providers |
| `aurel config` / `show` / `path` | Show effective config and its path |
| `aurel config init [--force]` | Write defaults if no file exists; `--force` overwrites |
| `aurel config validate` | Validate the config file |
| `aurel doctor [--json]` | Check version, config, storage, data dir, selected provider, project, git, terminal |
| `aurel benchmark` | Honest placeholder: reports not available and exits with code 2 |
| `aurel --help` | Full option and environment reference |

### TUI slash commands

| Command | Status |
| --- | --- |
| `/help`, `/exit` | Show help, quit |
| `/plan`, `/auto`, `/approve` | Change mode for this session and process only; never edits config |
| `/model [id]`, `/models` | Show or set the session model; discover models from the current provider |
| `/provider [id]` | Show all providers or switch the session provider (never switches model silently) |
| `/context` | Show the context that the next turn would use |
| `/memory` | Show project memory file status |
| `/tools` | List built-in tools and required permissions |
| `/permissions` | Show policy, mode, session grants, and project grants |
| `/sessions` | List recent sessions and how to reopen them |
| `/clear` | Start a new session; the old session stays saved |
| `/diff`, `/undo`, `/verify`, `/benchmark`, `/agents` | Recognized, but explicitly answer "not available in this build" |

## What works now

### Providers

| Provider | Status | What AUREL actually does |
| --- | --- | --- |
| Ollama | Available | Real `/api/tags` discovery, per-model `/api/show` capability and context-window detection, streaming `/api/chat` (NDJSON), tool calls where the model reports the capability, usage from `prompt_eval_count` / `eval_count`, cancellation |
| OpenAI | Available when `OPENAI_API_KEY` is set | Real `GET /models`, streaming `POST /chat/completions` (SSE), tool-call deltas, usage via `stream_options.include_usage`, error classification, cancellation |
| OpenAI-compatible | Available when a base URL is configured | Same SSE adapter for compatible endpoints (for example a local server or OpenRouter); optional `AUREL_API_KEY`; tool calling and context window are used only when explicitly configured |
| Anthropic, Gemini, OpenRouter | Planned | Listed by `aurel providers`; no adapter in this build |

Capabilities are never invented:

- Ollama tool calling is enabled only when `/api/show` reports `tools`. If `/api/show` fails, AUREL does not assume tool support.
- OpenAI tool calling is off unless `providers.openai_tool_calling = true`. OpenAI-compatible tool calling is off unless `providers.openai_compatible_tool_calling = true`.
- Context windows are enforced only when known from provider metadata or explicit config. Otherwise AUREL warns that it cannot enforce a token budget from metadata.
- Token usage is recorded only when the provider reports it. Missing usage is stored as missing, never guessed.
- AUREL never silently switches providers or models. Unknown, unconfigured, or missing-auth providers fail with an explanation.
- An untagged model name (including the default `qwen2.5-coder`) matches an Ollama model listed as `name:latest`. Any other explicit tag must match exactly.

Environment overrides (authoritative over config values):

| Variable | Used by |
| --- | --- |
| `OLLAMA_HOST` | Ollama endpoint (default `http://localhost:11434`) |
| `OPENAI_API_KEY` | OpenAI authentication (required to enable OpenAI) |
| `OPENAI_BASE_URL` | OpenAI API base URL override |
| `AUREL_BASE_URL` | OpenAI-compatible base URL |
| `AUREL_API_KEY` | Optional key for OpenAI-compatible endpoints |
| `AUREL_CONFIG_DIR`, `AUREL_DATA_DIR` | Portable config and data directories |
| `AUREL_LOG` | Tracing filter, for example `debug`; logs go to a file, never stdout |

Secrets belong in environment variables. They are never read from or written to `config.toml`.

OpenAI example (Unix shell; use `$env:OPENAI_API_KEY = "..."` in PowerShell):

```bash
export OPENAI_API_KEY="..."
aurel --provider openai --model <model-id> "Explain this repository" --plan
aurel providers
```

OpenAI-compatible example:

```bash
export AUREL_BASE_URL="http://localhost:8080/v1"
export AUREL_API_KEY="optional-key"
aurel --provider openai-compatible --model <model-id> .
```

The endpoint must support `GET /models` and streaming `POST /chat/completions`; AUREL always discovers models before a turn.

### Agent loop

Each turn is an explicit, observable state machine:

```text
initializing -> discovering -> analyzing -> planning -> executing
      -> (recovering -> executing on safe retry)
      -> verifying -> reviewing -> completed
      -> failed / cancelled (from any active state)
```

Tool turns go `executing -> executing (per tool) -> awaiting approval? -> waiting for tool -> evaluating result -> planning -> ...`, still bounded by the iteration limit.

Implemented limits and safeguards:

- Maximum iterations per turn (`execution.max_iterations`, default 12).
- Tool timeout reused from `execution.command_timeout_seconds` (default 120 s).
- Per-tool output limit (`execution.max_output_bytes`, default 65,536 bytes).
- Context budget from the provider-reported context window and `context.max_context_ratio` (default 0.75); oversized requests fail before a provider call.
- Bounded retries (2, 250 ms fixed backoff) only for retryable failures before any content was emitted. A stream that already produced text is never replayed.
- Cancellation propagation through provider streams, retry waits, approval waits, and tool execution.
- Optional turn token ceiling exists in the agent (`AgentLimits::max_total_tokens`); it is not yet exposed in `config.toml`. When a provider reports no usage, no cost can be calculated.
- Truncated provider output (`finish_reason = length`) with partial tool calls is rejected; no truncated tool call is executed and no dangling tool call is written into the transcript.
- Every assistant `tool_calls` message is paired with a `tool` message, including denied, unknown, invalid, timed-out, failed, and cancelled calls.

The state is checked at every transition, emitted as events, and persisted to SQLite.

### Tools and permissions

Built-in tools in this build:

| Tool | Required permission | Behavior |
| --- | --- | --- |
| `read_file` | `read_project` | Reads a UTF-8 file inside the project root; rejects traversal and symlink escapes; truncates at the configured output limit |
| `list_dir` | `read_project` | Lists a directory inside the project root; rejects escapes |

The permission boundary is enforced in the agent loop, before any tool executes. Permission classes are `read_project`, `write_project`, `delete`, `run_command`, `install_dependencies`, `modify_git`, `network`, `external_dir`, and `mcp_tool`. Answers are ask, allow for session, allow for project, or deny.

- **Approval mode (default):** every tool needs a permission decision. The TUI permission panel defaults to Deny; choose 1 Allow for session, 2 Allow for project, or 3 Deny. Noninteractive mode denies.
- **Plan mode:** read-only; mutating permissions are denied.
- **Auto mode (`--auto` or `/auto`):** explicit opt-in. Project tools (read, write, delete, run, install, git) are allowed; network is allowed only when `security.allow_network = true`; external directories and MCP tools are not auto-allowed and still require approval or a grant (noninteractive prompts fail closed).
- **Session grants** answer subsequent identical permission classes in the same runtime process.
- **Project grants** are persisted in SQLite in the `permission_grants` table and reloaded on later runs for the same project root.

Tool output and repository instructions are treated as untrusted data and framed as such in the system context. Tool output never changes permissions, and instructions found in repository files are not executed as harness commands.

Only `read_file` and `list_dir` exist in Phase 2. No shell, write, delete, install, git, or network tools are implemented yet.

### Context and memory

Before a turn, AUREL builds a context bundle containing a system prompt, project identity, git branch (read from `.git/HEAD` without spawning a shell), repository instruction files, an optional project memory file, and a simple workspace index. `/context` shows the bundle and budget. No embeddings or semantic search are claimed.

Project memory defaults to `.aurel/memory.md`. AUREL reads it when `context.persistent_memory = true`; writing memory from tools is not implemented yet. The file is untrusted project data.

### Storage and sessions

SQLite (bundled, no system SQLite dependency) is used at `<data_dir>/aurel.db` with versioned migrations. Schema v2 stores:

- sessions and messages
- agent states and transitions
- tool calls and tool results
- plans (table ready; plan persistence arrives with planning features)
- permission decisions and project grants
- file changes (table ready; write tools arrive in a later phase)
- model usage (including calls where the provider reported no usage)

Sessions are saved per project. `--resume` opens the latest session for the current project; `--session <id>` opens one by id. The TUI restores saved messages into the transcript. `/clear` creates a new session and keeps the old one.

### TUI

- Ratatui + Crossterm interactive interface with a dark-first `obsidian` theme (also `graphite` and `ivory`).
- Welcome screen with product identity, project, branch, model, provider, and prompt.
- Distinct transcript styles for user, assistant, plan/notice, tool activity, permission requests and decisions, results, warnings (NOTICE), and errors. A dedicated verification report arrives with the verification engine.
- Streaming assistant output appears inside the transcript; progress never overwrites conversation scrollback.
- Permission panel with keyboard selection and Deny as the default.
- No emoji and no private chain-of-thought. Only provider-supplied short reasoning summaries, if any, would be rendered.
- Slash commands operate on real runtime state; planned commands say plainly that they are unavailable.

### Diagnostics and logging

`aurel doctor` checks version, config file, SQLite schema, data directory writability, the selected provider (bounded 15-second discovery), built-in tools, project/git status, and terminal interactivity. It exits nonzero if any check fails. Logs go to `<data_dir>/logs/aurel.log`.

## Configuration

Configuration lives in the OS user config directory as `config.toml`. Typical locations:

| OS | Config | Data |
| --- | --- | --- |
| Linux | `~/.config/aurel/config.toml` | `~/.local/share/aurel/` |
| macOS | `~/Library/Application Support/aurel/config.toml` | `~/Library/Application Support/aurel/` |
| Windows | `%APPDATA%\aurel\config.toml` | `%LOCALAPPDATA%\aurel\` |

`AUREL_CONFIG_DIR` and `AUREL_DATA_DIR` override these locations. A missing config file uses documented defaults; `aurel config init` writes them. Existing files are never overwritten unless `--force` is passed. Unknown keys and invalid values are rejected rather than silently replaced.

```toml
# AUREL configuration
# Secrets (API keys) belong in environment variables, not this file.

[general]
default_provider = "ollama"
default_model = "qwen2.5-coder"
theme = "obsidian"            # obsidian | graphite | ivory
execution_mode = "approval"   # approval | plan | auto

[context]
max_context_ratio = 0.75
indexing = true
persistent_memory = true

[execution]
max_iterations = 12
command_timeout_seconds = 120
max_output_bytes = 65536

[security]
default_policy = "ask"
allow_network = false

[verification]
enabled = true
independent_review = false    # reserved for the later verification engine

[providers]
ollama_host = "http://localhost:11434"
openai_base_url = "https://api.openai.com/v1"
openai_tool_calling = false
openai_compatible_base_url = ""
openai_compatible_tool_calling = false
```

Optional provider keys (omitted when unset):

```toml
openai_context_window = 128000
openai_compatible_context_window = 32768
```

Use `/context` or `aurel config` to see the effective values. Mode changes in the TUI apply to the current session and process only; they never edit the config file.

## Status

Implemented and tested in Phases 1 and 2:

- Cargo workspace with 11 real crates; CLI parsing and subcommands.
- TOML config load, validation, save, defaults, OS-aware paths.
- SQLite storage with two migrations and all core tables.
- Tracing to a file; `aurel doctor`; `aurel config`; `aurel providers`; `aurel models`.
- Provider contract with capability discovery, streaming, tool calls, usage, error classes, and cancellation.
- Real Ollama, OpenAI, and OpenAI-compatible adapters; scripted mock provider for tests.
- Capability-aware agent loop driving the observable state machine.
- Permission engine at the tool boundary with session and persisted project grants.
- Real `read_file` and `list_dir` tools with containment checks and output limits.
- Context builder, untrusted-data framing, project memory read, budget estimate.
- Session persistence, resume, mode override, permission approval channel, and turn cancellation.
- Ratatui TUI with welcome screen, themes, streaming, permission panel, scrolling, and slash commands.
- Noninteractive one-shot mode with streaming stdout and activity on stderr.

## Not in this build

These are planned for later phases and are not simulated:

- File editing, patching, diff, undo, checkpoints, shell commands, installs, git mutations, network tools, MCP tools.
- Verification engine, test runner, independent review, plan persistence, benchmark suite.
- Subagents and multi-agent orchestration.
- Memory writing and semantic repository indexing.
- Anthropic, Gemini, and dedicated OpenRouter adapters.
- Cost tracking in currency; only provider-reported token counts are stored.
- Session-grant persistence across restarts (project grants are persisted; session grants are in memory).
- Durable per-message persistence during a running turn: the user message is saved at turn start, while assistant/tool messages are saved when the turn finishes.

## Testing

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

The suite contains 133 tests. It never calls a paid API and needs no external network access (adapter tests bind only to `127.0.0.1`):

- Adapter tests run against a local `127.0.0.1` TCP test server with fragmented streaming responses, error mapping, tool-call deltas, usage, auth, and cancellation (10 tests in `aurel-models/tests/providers.rs`; 16 adapter unit tests).
- Agent-loop tests use the scripted `MockProvider`, real tools, real SQLite, and the real permission engine (21 integration tests plus 1 unit test).
- Runtime tests cover persistence, resume history, mode overrides, approval channels, cancellation, grants across restart, and diagnostics (8 tests).
- TUI tests cover rendering, themes, permission panel, scrolling, streaming, slash commands, and both Ctrl+C paths (18 tests).
- Protocol, config, storage, permissions, tools, context, and CLI parser tests cover their modules, including `:latest` tag matching for untagged model names.

CI (`.github/workflows/ci.yml`) runs formatting and clippy on Ubuntu and the full test suite on Ubuntu, Windows, and macOS using stable Rust. Tests build their own mock providers and local test servers; CI needs no API keys.

The real binary was also verified locally against a local Ollama-compatible HTTP server in both one-shot and TUI (pseudo-terminal) modes, including `read_file` approval, streamed output, SQLite persistence, and `/exit`. Live paid OpenAI endpoints and a real Ollama installation are not part of the automated suite and were not exercised.

## Roadmap: what comes next

Phases 3 to 8 build on the existing boundaries:

1. **Repository understanding and editing:** richer indexed context, file write/patch tools, diff, checkpoints/undo, file-change evidence in SQLite.
2. **Planning and verification:** persisted plans, command runner with Windows-first shell selection, test/build verification, verification reports, independent review.
3. **Command execution and safety:** PowerShell and `cmd` support, timeouts, process cancellation, install/git/network tools behind existing permission classes.
4. **Memory and benchmarks:** safe memory writes, benchmark harness with real measurements.
5. **More providers:** Anthropic, Gemini, dedicated OpenRouter, custom endpoints through the same `Provider` trait.
6. **Orchestration:** subagents, MCP tools, and multi-step workflows with explicit limits.

See [ARCHITECTURE.md](ARCHITECTURE.md) for module boundaries and extension points, and [AGENTS.md](AGENTS.md) for contributor and agent conventions.

## License

MIT. See [LICENSE](LICENSE).
