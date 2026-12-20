# AUREL

**AI engineering runtime.** A provider-independent AI coding CLI and agent harness written in Rust.

AUREL wraps language models in a real engineering harness: budgeted repository context, a project map and text search, an explicit agent state machine, streaming responses, a full coding tool set behind a default-deny permission boundary, structured plans with an approval gate, a patch journal with unified diff and rollback, cancellation, bounded repair, SQLite session history, and a dark-first Ratatui interface. Ollama is a first-class, local-first provider. OpenAI and OpenAI-compatible endpoints are also supported.

> **Status: Phases 1, 2, and 3 are implemented and tested.** This is a working coding harness, not the complete product. See [Status](#status) and [Not in this build](#not-in-this-build) for the exact boundary.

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
aurel                                         # interactive TUI in the current project
aurel .                                       # interactive TUI for a specific project directory
aurel "Explain this repository"               # noninteractive one-shot, streamed to stdout
aurel . "Find the auth bug" --plan            # read-only plan turn; noninteractive plans are saved, not executed
aurel --auto "Add tests for parser"           # skip the plan gate and auto-allow project tools (permission checks still apply)
aurel --resume                                # reopen the latest session for this project
aurel --session <id>                          # reopen a specific session
aurel --rollback-session <id>                 # roll back journaled file changes from a session, then exit
```

In the TUI, type a request and press Enter. `Shift+Enter` or `Ctrl+J` inserts a newline. Scrolling works line by line (`Up`/`Down`), by page (`PgUp`/`PgDn` and `Shift+PgUp`/`Shift+PgDn`), to the top or tail (`Home`/`End`), and with the mouse wheel. Streaming follows the tail; scrolling up pauses follow and shows `N new lines below · End: jump to the tail`. `Ctrl+O` expands or collapses the last tool result, `Ctrl+P` opens the panel list, `F1` (or `?` with empty input) opens help, and typing `/` opens a filtered command menu. Ctrl+C cancels a running turn gracefully; a second Ctrl+C aborts the task. Ctrl+C clears typed input, or exits when the input is empty. A plain-text transcript log is printed to stdout when the full-screen view exits, so scrollback and copy fallbacks never lose messages.

Noninteractive mode streams assistant text to stdout and tool/usage/plan progress to stderr. It is designed for scripts and pipes:

```bash
aurel . "Summarize this repository" --plan > summary.txt
```

Noninteractive runs cannot answer permission or plan prompts, so they fail closed: a tool that needs approval is denied unless a session/project grant, `--auto`, an explicit config mode, or the selected mode allows it. In `--plan` mode the model explores read-only and can submit a structured plan, but a noninteractive plan is **saved and not executed**; use the TUI (or another grant-holding run) to approve and execute it.

## Commands

| Command | Purpose |
| --- | --- |
| `aurel` | Interactive TUI for the current directory |
| `aurel .` | Interactive TUI for the given project directory |
| `aurel "prompt"` / `aurel . "prompt"` | Noninteractive one-shot turn |
| `--model <MODEL>` | Model for a new session or override for a resumed session |
| `--provider <PROVIDER>` | `ollama`, `openai`, or `openai-compatible` |
| `--plan` | Read-only plan mode: exploration, structured plan, approval gate before writes/commands |
| `--auto` | Skips the plan gate and opts into unattended project tool execution; permission checks still apply |
| `--resume` / `--session <ID>` | Reopen the latest or a specific session |
| `--rollback-session <ID>` | Roll back journaled file changes from that session, then exit |
| `aurel models [--provider <ID>] [--json]` | Discover models and their reported capabilities |
| `aurel providers [--json]` | Show available, unconfigured, and planned providers |
| `aurel config` / `show` / `path` / `init [--force]` / `validate` | Show, locate, initialize, or validate configuration |
| `aurel doctor [--json]` | Check version, config, storage, data dir, selected provider, project, git, terminal |
| `aurel benchmark` | Honest placeholder: reports not available and exits with code 2 |
| `aurel --help` | Full option and environment reference |

### TUI slash commands

| Command | Behavior |
| --- | --- |
| `/help`, `/exit` | Open the Help panel, quit |
| `/plan`, `/auto`, `/approve` | Change mode for this session and process only; never edits config |
| `/model [id]`, `/models` | Show or set the session model; open discovered models from the current provider in a panel |
| `/provider [id]` | Open the providers panel, or switch the session provider (never switches model silently) |
| `/context` | Open the Context panel: next request by section, with token estimate, quota, byte sizes, truncations, and warnings |
| `/memory` | Open the Memory panel: project memory file status |
| `/git` | Open the Git panel: project branch and `git status --short --branch` |
| `/tools` | Open the Tools panel: the 17 built-in tools and required permissions |
| `/permissions [edit]` | Open the Permissions panel, or edit the effective policy and grants (see [Permissions](#permissions)) |
| `/diff` | Open the Diff panel with the unified diff of journaled, not-yet-rolled-back session changes; additions green, removals red, no emoji |
| `/undo` | Roll back journaled file changes from this session in reverse order |
| `/sessions` | Open the Sessions panel with recent sessions and how to reopen them |
| `/theme [obsidian\|graphite\|ivory]` | Show or switch the theme for this process |
| `/clear` | Start a new session; the old session stays saved |
| `/verify`, `/benchmark`, `/agents` | Recognized, but explicitly answer "not available in this build" |

Permission edit forms (durable grants go to SQLite; `config.toml` is never changed):

```text
/permissions policy ask|deny
/permissions allow session <permission>
/permissions allow project <permission>
/permissions revoke session <permission>
/permissions revoke project <permission>
/permissions clear session
```

Permission names: `read_project`, `write_project`, `delete`, `run_commands`, `install_dependencies`, `modify_git`, `network`, `external_directories`, `mcp_tools`.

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
- Context windows come from provider metadata or explicit config; the runtime caches the discovered model window for context assembly and `/context`.
- Token usage is recorded only when the provider reports it. Missing usage is stored as missing, never guessed.
- AUREL never silently switches providers or models. Unknown, unconfigured, or missing-auth providers fail with an explanation.
- An untagged model name matches an Ollama `name:latest` entry; any other explicit tag must match exactly.

Environment overrides (authoritative over config values):

| Variable | Used by |
| --- | --- |
| `OLLAMA_HOST` | Ollama endpoint (default `http://localhost:11434`) |
| `OPENAI_API_KEY` | OpenAI authentication (required to enable OpenAI) |
| `OPENAI_BASE_URL` | OpenAI API base URL override |
| `AUREL_BASE_URL` | OpenAI-compatible base URL |
| `AUREL_API_KEY` | Optional key for OpenAI-compatible endpoints |
| `AUREL_CONFIG_DIR`, `AUREL_DATA_DIR` | Portable config and data directories |
| `AUREL_THEME` | TUI startup theme override (`obsidian`, `graphite`, `ivory`); a light `COLORFGBG` background upgrades the default obsidian theme to ivory |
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

### Agent loop, planning, and repair

Each turn is an explicit, observable state machine:

```text
initializing -> discovering -> analyzing -> planning -> executing
      -> recovering -> executing                 (safe provider retry or bounded tool repair)
      -> awaiting_approval -> executing | completed   (plan gate or permission gate)
      -> executing -> waiting_for_tool -> evaluating_result -> planning -> ...
      -> evaluating_result -> verifying -> reviewing -> completed
      -> failed / cancelled (from any active state)
```

- **Structured plans.** In plan mode the model explores with read-only tools and calls the control tool `submit_plan` with an ordered title/summary and steps. Each step has a title, optional description, target files, rationale, and a done-check. The plan is validated and persisted to SQLite. The turn pauses in `awaiting_approval`.
- **Plan panel.** The TUI renders a distinct Plan approval panel with steps and **1 Approve / 2 Edit / 3 Reject**. The default is Reject and Esc rejects. `Edit` stops the turn without changing files or running commands and asks you to describe the changes for a revised plan. Approve switches that session from Plan to Approval mode and streams execution against the plan, still through the permission gate.
- **Per-step status and checkpoints.** The model calls `update_plan_step` after each step. Statuses (`pending`, `in_progress`, `done`, `failed`, `skipped`) and plan status (`draft`, `proposed`, `approved`, `rejected`, `in_progress`, `completed`, `failed`) are persisted and emitted as events. Completing a step records a checkpoint; `--resume` reloads the plan, step statuses, and checkpoints. The plan is also included in the next request context as protected content.
- **Mode semantics.** Plan mode allows read-only project tools and denies mutating permissions. `--auto` and Approval mode (`/approve`) skip the plan gate, but **never** the permission gate. `submit_plan` and `update_plan_step` are harness control tools: they validate their own arguments and never touch files, commands, or the network.
- **Bounded repair.** A failed tool result moves through `evaluating_result -> recovering` with a warning so the model can correct the call. After 3 consecutive tool failures (repair limit = `max_retries + 1`), the turn fails with a clear message naming the last error. A successful tool resets the counter.
- **No chain-of-thought.** Only short provider-supplied reasoning summaries (`ReasoningDelta`) can be shown, never raw private reasoning.

Other limits and safeguards:

- Maximum iterations per turn (`execution.max_iterations`, default 12).
- Tool timeout reused from `execution.command_timeout_seconds` (default 120 s).
- Per-tool output limit (`execution.max_output_bytes`, default 65,536 bytes).
- Context assembly plus a pre-request budget check from the provider-reported context window and `context.max_context_ratio` (default 0.75); if no budget can be enforced, AUREL warns instead of inventing one.
- Bounded provider retries (2, 250 ms fixed backoff) only for retryable failures before any content was emitted. A stream that already produced text is never replayed.
- Cancellation propagation through provider streams, retry waits, approval/plan waits, and tool execution.
- Truncated provider output (`finish_reason = length`) with partial tool calls is rejected; no truncated call executes and no dangling tool call is persisted.
- Every assistant `tool_calls` message is paired with a `tool` message, including denied, unknown, invalid, timed-out, failed, and cancelled calls.

### Context builder

`aurel-context` builds the next model request from:

- system prompt and base rules;
- repository instructions (AGENTS.md-style files) and `.aurel/memory.md` when enabled, sanitized and framed as untrusted data;
- project summary and a `.gitignore`-aware project map (path, language detection, size);
- open-file context from current plan target files and recent file tool calls;
- recent conversation and tool results, kept paired and newest-first when trimming;
- the current persisted plan.

Budgets use a deterministic byte-based estimator (`ceil(bytes / 4)`) and per-section quotas after reserving base rules, the latest user request, and the current plan. The latest user message and current plan are never silently dropped. Every truncation or omission is recorded in `truncations` and shown by `/context` (section name, estimated tokens, quota, included/original bytes, truncated flag). Section quotas apply only when a real context window is known; without one, fixed byte caps are used and a warning says no token budget can be enforced. `/context` uses stored history and files plus bounded capability discovery, and never calls a paid API.

### Tools

All 17 built-in tools are schema-described, validate arguments strictly, respect output caps/timeouts/cancellation, and return clear errors. Tool output is untrusted data.

| Tool | Required permission | Behavior |
| --- | --- | --- |
| `read_file` | `read_project` | Read a UTF-8 file, optional inclusive line range; rejects traversal, absolute outside paths, and symlink escapes; enforces cap |
| `list_dir` | `read_project` | List a directory inside the project root |
| `glob` | `read_project` | Match paths with `*`, `**`, `?`; respects `.gitignore`, skips binaries and symlinks |
| `grep` | `read_project` | Literal text search across files; respects `.gitignore`, skips binaries and symlinks |
| `write_file` | `write_project` (+ `external_directories` outside root) | Create or replace a UTF-8 file; creates parent directories; journaled |
| `edit_file` | `write_project` (+ `external_directories` outside root) | Exact single-match string replacement; fails loudly when missing or ambiguous; journaled |
| `create_dir` | `write_project` (+ `external_directories` outside root) | Create a directory and parents inside the project; journaled |
| `delete_path` | `delete` (+ `external_directories` outside root) | Delete a file or directory tree; refuses project root and `.git`; journaled |
| `run_command` | `run_commands` (+ `install_dependencies` when detected/explicit; + `external_directories` for outside cwd) | Run a shell command, capture stdout/stderr with cap and exit code, timeout, kill process tree on cancellation |
| `git_status`, `git_diff`, `git_log` | `read_project` | Read-only Git queries |
| `git_add`, `git_commit`, `git_checkout_branch` | `modify_git` | Mutating Git operations with argument validation |
| `submit_plan`, `update_plan_step` | harness control | Validate and persist plan structure/step status; handled by the agent loop, never executed as external tools |

`run_command` is explicitly cross-platform: on Windows the default shell is PowerShell (`powershell.exe -NoLogo -NoProfile -NonInteractive -Command`), `cmd` is explicit (`cmd.exe /C`), and `sh`/`bash` are rejected on Windows. On Unix the default is `/bin/sh -c`; `powershell`/`cmd` are rejected there. Output is capped at `execution.max_output_bytes` with a visible truncation notice. The pure shell-selection helper is tested for Windows-style invocation on every host.

Path containment checks reject `..`, absolute paths outside the project, and symlink escapes through existing parents. Writes outside the project root are refused unless the `external_directories` permission is granted for that request.

### Permissions

The permission boundary is enforced in the agent loop before any non-control tool executes. Permission classes are `read_project`, `write_project`, `delete`, `run_commands`, `install_dependencies`, `modify_git`, `network`, `external_directories`, and `mcp_tools`.

- **Default policy:** `ask` (ask, otherwise deny) or `deny`. Tools with no required permissions are denied.
- **Approval mode (default):** every non-control tool needs a permission decision. The TUI permission panel shows the exact tool name, required permissions, summary, risk line, and raw arguments (wrapped, up to the request's bounded detail). It defaults to Deny; choose **1 Allow for session**, **2 Allow for project**, or **3 Deny** (Left/Right/Tab choose; Enter confirms; Esc denies).
- **Plan mode:** read-only; any non-read-only request is denied, regardless of grants.
- **Auto mode (`--auto` or `/auto`):** skips the plan gate. What it may do: auto-allow project read/write/delete/run/install/git operations. What it still refuses or gates: if `security.allow_network = false`, any `network` request is hard-denied in every mode; `external_directories` and `mcp_tools` are never auto-allowed and still require a grant or prompt (noninteractive prompts deny); tools with an empty permission list are denied; plan and permission events are still emitted and journaled.
- **Persistence:** session grants (`allow for session` or `/permissions allow session ...`) are persisted in SQLite scoped to the session and reloaded on `--resume`. Project grants (`allow for project` or `/permissions allow project ...`) are persisted by canonical project root and reloaded for later runs. Permission decisions and their source (`plan`, `auto`, `session_grant`, `project_grant`, `grant`, `control`, `user`, `policy`, `cancelled`) are recorded in SQLite.
- **Editing the policy:** `/permissions` shows mode, default policy, `allow_network`, session grants, and project grants, and edits the effective policy in memory plus durable grants in storage. Config files are never rewritten.

Tool output never changes permissions. Repository instructions and tool output are framed as untrusted data and are not executed as harness commands.

### Patch management, diff, and rollback

Every mutating file tool is journaled by the agent: before execution it snapshots affected paths (pre-image bytes/hash or directory existence), after execution it records the changed path with pre-image, post-image, and `tool_call_id`. Unchanged paths are not journaled.

- `/diff` renders a unified diff of journaled, not-yet-rolled-back changes for the current session. Additions are green, removals red, hunk headers accented; there is no emoji. The diff is computed from the journal's first pre-image and latest post-image per path, including created and deleted files. Files over 4,000 lines show an explicit omission notice instead of a huge diff.
- `/undo` rolls back the session's journal entries in reverse order: created files/directories are removed, modified/deleted files are restored byte-for-byte from pre-images, deleted directories are recreated. Already-absent entries are skipped; non-empty created directories are skipped; paths outside the project, traversal paths, `.git`, and symlink escapes are refused. Successfully rolled-back entries are marked so a second `/undo` is a no-op for them.
- `aurel --rollback-session <id>` runs the same rollback using the session's stored project root, then exits nonzero if any rollback error occurred.

Rollback is working-tree restoration; it does not revert Git commits. A `git_commit` does not mark journal entries rolled back, so `/diff` continues to describe journaled session changes until `/undo` or a new session.

### Storage and sessions

SQLite (bundled, no system SQLite dependency) is used at `<data_dir>/aurel.db` with versioned migrations. Schema v3 stores:

- sessions and messages
- agent states and transitions
- tool calls and tool results
- plans (`plan_json`, status, `updated_at`) and checkpoints (plan, step, note, timestamp)
- patch journal (session, tool call id, path, change type, pre/post images and hashes, rolled-back flag)
- permission decisions, project grants, and session-scoped grants
- legacy file-change rows (still present; Phase 3 journal uses `patch_journal`)
- model usage, including calls where the provider reported no usage

Sessions are saved per project. `--resume` opens the latest session for the current project; `--session <id>` opens one by id. The TUI restores saved messages into the transcript. `/clear` creates a new session and keeps the old one.

### TUI

The full-screen interface is built with Ratatui + Crossterm. It draws through a cell-level frame model: a full-width two-row header bar, a centred conversation column (maximum 110 columns), an optional side or bottom panel, a notice slot, the input box, a key-hint line, and a full-width status bar.

**Layout and look**

- **Header bar:** filled dark surface across the full width with the bold amber `AUREL` wordmark, muted version, and project/branch/model/provider chips. Each chip has its own lighter background and one blank cell of padding. Model/provider chips appear from 90 columns, project/branch from 70 (project from 58); narrow widths use compact single-letter message markers (`Y`, `A`). At 118+ columns the right side shows theme and provider status.
- **Welcome hero:** vertically and horizontally centred block, max 78 columns: framed `A U R E L` wordmark with accent border and `AI ENGINEERING RUNTIME` tagline, a labelled project/branch/model/provider facts row, the question, and three separate dim example-prompt chips. It fits 80x24 without clipping and keeps its composition at 190 columns.
- **Status bar:** filled surface across the bottom with a coloured dot, separated state word (`idle`, `thinking`, `running tool`, `waiting for you`, `error`, `cancelled`), a filled mode badge (`APPROVAL`, `PLAN`, `AUTO`), short session id, `scrolled` marker when follow is paused, and right-aligned token usage when width permits. Elapsed time appears only beside the state word while a turn runs.
- **Message blocks:** user turns get a cyan accent bar and filled `You` label with a lifted code gutter; Aurel replies get a distinct amber bar and raised background gutter; plan and diff transcript blocks are boxed with coloured steps/diff lines; tool calls are compact lines with a coloured status glyph (`●` running, `✓` ok, `✗` failed, `○` done); results are boxed in green/red with line counts and `press Ctrl+O` or `expanded`; permissions, errors, warnings, verification, and dim system lines have their own markers. Long paths and tokens are middle-truncated or clipped with an ellipsis.
- **Short notices:** session notices (for example `Session 6ed52547 · previous session saved`) appear as one dim line in a notice slot above the input, never as transcript items. Full session ids appear only in `/sessions` and the current-session footer of `/help`.
- **Bounded results:** tool and file output shows at most 8 lines and 900 characters, then `… N more lines, press Ctrl+O or open the panel to see all`. The full payload stays in memory and SQLite; `Ctrl+O` toggles inline expansion of the last result, and the Result panel shows it with its own scroll.
- **Themes:** `obsidian` (default dark), `graphite` (cool dark), and `ivory` (light). Surfaces (`bg`, `panel`, `raised`, `header_bg`, `chip_bg`, `status_bg`) are explicit theme fields; contrast tests require body text at least 4.5 and muted/large labels at least 3. Set `general.theme` in config, override at startup with `AUREL_THEME`, switch at runtime with `/theme <name>`, or let a light `COLORFGBG` background upgrade obsidian to ivory.
- **Permission and Plan prompts:** strongly bordered cards above the input with a filled title row, wrapped body content, bottom-aligned bordered choice buttons, and a hint line. Permission shows tool name, required permissions, summary, risk line, exact bounded arguments, and **1 Allow for session / 2 Allow for project / 3 Deny** (`y`/`a`/`n`/`d` also answer directly). Plan shows title, summary, steps with coloured status glyphs, files/rationale/done-check, and **1 Approve / 2 Edit / 3 Reject**. Both default to the safe denial/rejection choice; Left/Right/Tab cycle, Enter confirms, Esc denies/rejects. Dropping a responder fails closed.

**Scrolling and follow**

- The full transcript stays in memory and in SQLite. `Up`/`Down` scroll the transcript one line at a time, `PgUp`/`PgDn` (and `Shift+PgUp`/`Shift+PgDn`) scroll by a page, `Home` jumps to the top, `End` jumps to the tail, and the mouse wheel scrolls three lines. When a panel is open, those keys and the wheel scroll the panel instead.
- Streaming auto-follows the tail. Scrolling up pauses follow; new output stays out of the anchored view and the bottom row shows `↓ N new lines below · End: jump to the tail`. `End` (or scrolling back down to the tail) resumes follow.
- **Plain-text fallback:** resumed transcripts are printed line by line to stdout before entering the alternate screen, and new messages are printed after leaving it, so nothing is lost on exit and terminal scrollback/copy stays usable. Full tool results appear in that log, not just previews. Inside the full-screen view, hold Shift while selecting to use the terminal's own selection.
- When the input is empty and the transcript fits on screen, `Up`/`Down` walk input history; when the transcript overflows, they scroll it. `Ctrl+Up`/`Ctrl+Down` always walk history.

**Input and slash menu**

- The bordered input box places its title in a real gap in the top border, reserves one padding cell, a separate `›` prompt-mark cell, and draws the cursor as a single inverse cell. The placeholder is drawn only in the cells after the cursor and disappears when typing; long lines scroll with ellipses while keeping the cursor visible. It grows up to three rows for multiline input. `Enter` sends, `Shift+Enter` or `Ctrl+J` inserts a newline, and bracketed multiline paste keeps its line breaks.
- Typing `/` opens a command menu filtered as you type, with descriptions; `Up`/`Down` navigate, `Tab` completes, `Enter` runs the selected command, and `Esc` dismisses it.
- A visible hint line lists the current keys (scrolling, send/newline, expand, help). `F1`, or `?` with empty input, opens Help.
- `Ctrl+C` requests graceful cancellation, a second `Ctrl+C` aborts a hung turn, `Ctrl+C` clears typed input, and with empty input it exits. Cancellation state is shown in the transcript and status bar.

**Panels**

`Ctrl+P` opens the panel picker: Plan, Permissions, Diff, Context, Memory, Git, Help, and Last result. Slash commands open matching panels directly (`/help`, `/context`, `/permissions`, `/diff`, `/memory`, `/git`, `/tools`, `/models`, `/provider`, `/sessions`). Panels open on the right when the body is at least 118 columns wide (conversation capped at 110) and at the bottom on narrower screens. Each has a filled title bar, coloured border by kind, `Esc close` in the title bar, section spacing, and its own scroll offset; `Esc` closes it.

No emoji are used and no private chain-of-thought is shown. Slash commands operate on real runtime state; commands for later phases say plainly that they are unavailable.

Rendered-buffer snapshots (80x24, 120x40, 160x50, 190x50) live in [`crates/aurel-tui/tests/snapshots/`](crates/aurel-tui/tests/snapshots/). Real-binary PTY text snapshots live in [`docs/tui-snapshots/`](docs/tui-snapshots/), and the raw ANSI/truecolor capture for every PTY screen at 80x24, 120x40, and 190x50 lives in [`docs/tui-snapshots/raw/`](docs/tui-snapshots/raw/) (for example `190x50-welcome.ansi`). The welcome screen looks like this at 80x24:

```text
 AUREL v0.1.0  acme   main
────────────────────────────────────────────────────────────────────────────────

 ╭────────────────────────────────────────────────────────────────────────────╮
 │                                                                            │
 │                                 A U R E L                                  │
 │                           AI ENGINEERING RUNTIME                           │
 │                                                                            │
 ╰────────────────────────────────────────────────────────────────────────────╯

       Project: acme · Branch: main · Model: mock-model · Provider: mock

                   Welcome back.  What are we building today?

                                Try one of these
                            › explain this codebase
                             › find and fix a bug
                               › /plan add tests

 ╭─ Message ──────────────────────────────────────────────────────────────────╮
 │ ›  Ask Aurel to inspect, explain, or change the code...                    │
 ╰────────────────────────────────────────────────────────────────────────────╯
 Enter send · Shift+Enter newline · ↑/↓ scroll · PgUp/PgDn page · Ctrl+O expand
 ● idle   APPROVAL   session 62f1cfd1                     tokens: not reported
```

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

Implemented and tested in Phases 1–3:

- Cargo workspace with 11 crates; CLI parsing and subcommands.
- TOML config load, validation, save, defaults, OS-aware paths.
- SQLite storage with three migrations: sessions, messages, states, tools, plans, checkpoints, patch journal, permission decisions and grants, usage.
- Tracing to a file; `aurel doctor`; `aurel config`; `aurel providers`; `aurel models`.
- Provider contract with capability discovery, streaming, tool calls, usage, error classes, and cancellation; real Ollama, OpenAI, and OpenAI-compatible adapters; scripted mock provider.
- Capability-aware agent loop with checked state machine, plan gate, permission gate, bounded repair, context pruning, journaling, and checkpoints.
- Context builder with project map, `.gitignore` handling, open files, plan, conversation/tool quotas, deterministic estimator, and visible truncation policy; `/context` section report.
- 17 real built-in tools: read/list/glob/grep, write/edit/create_dir/delete, `run_command`, six Git tools, and two plan control tools; Windows PowerShell/`cmd` selection; containment checks; output caps; timeouts; process-tree cancellation.
- Permission engine wired to every tool, interactive panel with args/risk, persistent session and project grants across resume, `/permissions` editing, documented Auto-mode limits.
- Structured plans persisted with step statuses, TUI approve/edit/reject panel, per-step checkpoints, resume support.
- Patch journal with pre/post images and tool call id; `/diff` unified diff with colored additions/removals; `/undo` and `--rollback-session <id>`.
- Ratatui TUI with region layout, themes, streaming, scroll/follow with new-lines hint, collapsible results, permission and plan prompts, side/bottom panels, slash menu, multiline input, plain-text fallback log, and slash commands.
- Noninteractive one-shot mode with streaming stdout, activity on stderr, and fail-closed prompts.

## Not in this build

These are planned for later phases and are not simulated:

- Verification engine, test runner integration, independent review reports, and a real `/verify` command; current `verifying` only checks response shape and truncation.
- Benchmark suite (`aurel benchmark` stays an honest placeholder).
- Subagents, multi-agent orchestration, MCP tools, and a network/web-fetch tool.
- Memory writing from tools and semantic/embedding repository indexing.
- Anthropic, Gemini, and dedicated OpenRouter adapters.
- Cost tracking in currency; only provider-reported token counts are stored.
- Inline plan text editing in the TUI: the plan panel's Edit action stops the turn and asks you to describe changes for a revised plan.
- Durable per-message persistence during a running turn: the user message is saved at turn start, while assistant/tool messages are saved when the turn finishes.
- Rollback of external-directory changes is refused; external writes are allowed only with the `external_directories` grant and are not restored outside the project root.

## Testing

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

The suite contains 227 tests. It never calls a paid API and needs no external network access (adapter tests bind only to `127.0.0.1`):

- `aurel-models`: 16 adapter unit tests plus 10 tests against a local `127.0.0.1` TCP server (fragmented streaming, errors, tool-call deltas, usage, auth, cancellation).
- `aurel-context`: 20 tests covering quota allocation, deterministic estimates, no-window fixed caps, protected user/plan retention, visible truncation, conversation/tool pairing, `.gitignore` map, open-file framing, and untrusted tag sanitization.
- `aurel-tools`: 39 tests covering every tool, path escape attempts (`..`, absolute paths, symlinks), `.gitignore`/binary/symlink handling, output caps, `edit_file` ambiguity, Git tools, command exit codes/caps/timeouts/process-tree cancellation, and Windows shell selection.
- `aurel-agent`: 21 integration tests plus 3 unit tests (state machine, streaming, tools, permissions, retries, limits, cancellation, journal helpers).
- `aurel-runtime`: 8 runtime-flow tests, 8 unit tests (diff and rollback), and 3 coding-harness integration tests: the full mock-provider plan (`grep` → `read_file` → `submit_plan` → approve → `edit_file` → `run_command` → `update_plan_step` → final answer → `/context` → `/diff` → rollback) asserting file contents and permission decisions, persisted session grants across resume, and bounded repair failure.
- `aurel-storage`: 13 tests for migrations, sessions, messages, plans, checkpoints, journal, grants, and usage.
- `aurel-permissions`: 12 tests including revocation and policy edits.
- `aurel-protocol`: 4 tests for the plan model and validation.
- `aurel-tui`: 53 tests — 42 unit tests (17 app state tests, 21 view/render tests, 4 theme contrast tests) covering scrolling offsets, auto-follow pause/resume, new-lines hint, result expand/collapse, panel scrolling, panel picker, resize clamping, multiline input/paste, history, slash menu and completion, themes, permission/plan prompts, slash commands, both Ctrl+C paths, input cursor/placeholder/typed-text separation and long-line scrolling, hero centring at each size, header chip styles, distinct role surfaces, and zero-overlap frame checks; plus 11 integration tests: 8 screen snapshots at 80x24, 120x40, 160x50, and 190x50 (32 snapshots) and 3 cell-level self-check suites for overlaps, header chip spans, and input states.
- `aurel-cli`: 7 parser tests including `--rollback-session`.
- `aurel-config`: 10 tests.

CI (`.github/workflows/ci.yml`) runs formatting and clippy on Ubuntu and the full test suite on Ubuntu, Windows, and macOS using stable Rust. Tests build their own mock providers and local test servers; CI needs no API keys.

To regenerate the rendered-buffer snapshots: `UPDATE_SNAPSHOTS=1 cargo test -p aurel-tui --test snapshots`. For the real-binary PTY proof, build the CLI and run `python3 scripts/tui_pty_snapshots.py --binary target/debug/aurel`; the script launches `aurel --provider mock --model mock-model` in a PTY with a test-only `AUREL_TEST_MOCK_SCRIPT` turn script, drives a scripted session at 80x24, 120x40, and 190x50, and writes screen text, exit/resume plain-log snapshots, and raw ANSI bytes (from process start through the snapshot) to `docs/tui-snapshots/` and `docs/tui-snapshots/raw/`. Those snapshots show the welcome screen, permission prompt, running turn, bounded result, slash menu, diff panel, plan prompt, plan panel, error, cancelled, and scrolled-up state (33 raw captures). The script asserts header/status regions, line widths, status words, the new-lines hint, scrolling to the tail, and full-result content in the plain logs.

### Not verified in this environment

- This turn ran the suite on Linux only. Windows and macOS behavior (including real PowerShell/`cmd` execution and `taskkill` process-tree termination) is covered by platform-neutral tests and pure helper tests but was not executed on Windows or macOS here; CI is expected to run it.
- No live Ollama model, paid OpenAI endpoint, or external provider was called. Provider behavior is tested against the scripted mock and local loopback HTTP test servers.
- The TUI was verified through rendered-buffer snapshot tests, cell-level overlap/colour checks, and the real-binary PTY harness using the scripted mock provider, not against a live Ollama/OpenAI stream. The raw PTY captures contain truecolor SGR sequences and were replayed through the harness emulator to confirm they reproduce each saved text screen, but they were not rendered to images or inspected in a human terminal here. Actual terminal colour appearance, mouse-wheel/Shift-selection behavior, and Windows PTY behavior remain to be checked in a real terminal.

## Roadmap: what Phase 4 needs

Phase 3 supplies the coding harness. Phase 4 can build on it:

1. **Verification engine:** run tests/builds through the existing command tool under permissions, capture structured verification reports, fill `verifying`/`reviewing` with real checks, and make `/verify` real.
2. **Benchmarks:** deterministic coding tasks with real measurements using `MockProvider` and sandboxed projects.
3. **Network and MCP tools:** network tool behind the existing non-auto permission and config flag; MCP client/tool adapter behind `mcp_tools`.
4. **Memory and retrieval:** safe memory write tool, embeddings/semantic search if a provider supports it, without replacing the deterministic project map.
5. **More providers:** Anthropic, Gemini, dedicated OpenRouter through the same `Provider` trait.
6. **Orchestration:** subagents with separate sessions, shared cancellation, explicit limits, and no unbounded recursion.
7. **Hardening:** per-event message persistence, richer plan editing, rollback policy for external paths and Git commits, and optional cost ceilings.

See [ARCHITECTURE.md](ARCHITECTURE.md) for module boundaries and invariants, and [AGENTS.md](AGENTS.md) for contributor and agent conventions.

## License

MIT. See [LICENSE](LICENSE).
