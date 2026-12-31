# CLI Configuration Guide

> **Note**: This document focuses on CLI (`xiaoo --cli run`) configuration options and usage.
>
> For **common configuration items** (llm, subagent, skills, compact, trace, hooker, etc.), please refer to [Configuration File Guide](./config_file_guide.md).

---

## CLI Configuration Overview

CLI is the simplest running mode, supporting all common configuration items, but **does not support** the following specialized configurations:

| Configuration | CLI Support | Description |
|--------|---------|------|
| `[llm]` | ✅ | LLM provider configuration (`profiles`/`active_profile`/`context_window` are daemon-only) |
| `[[llm.models]]` | ✅ | Ordered multi-model entries; the **first entry** is active (first-wins). Mutually exclusive with the flat `[llm]` connection keys and with `profiles`/`active_profile` — mixing them aborts the run with a hard error |
| `[subagent]` | ✅ | Predefined subagent roles ⭐ |
| `[skills]` | ✅ | Skills configuration (dirs/allow_scripts/disabled only) |
| `[compact]` | ✅ | Context compression configuration |
| `[trace]` | ✅ | Tracing configuration |
| `[hooker]` | ✅ | Hooker configuration |
| `[operation_backend]` | ✅ | Operation backend configuration |
| `[vault]` | ✅ | Encrypted secrets storage (see vault_secrets_design.md; `enabled` is informational) |
| `[mcp]` and `.mcp.json` | ✅ | MCP client servers (`apps/endside/src/cli/config.rs`) |
| `[memory_automation]` | ✅ | RAM-A long-term memory recall/ingest (`apps/endside/src/cli/config.rs`) |
| `[agent]` | ❌ | Agent roles (TUI/Daemon only) |
| `[lsp]` | ❌ | LSP configuration (CLI ignores it; TUI and Daemon both use it) |
| `[tui]`, `[tui.remote]` | ❌ | TUI-only keys and Remote TUI (TUI only) |
| `[channels]` | ❌ | Channel integration (Daemon only) |
| `[http]` | ❌ | HTTP API (Daemon only) |
| `[agents]` | ❌ | Multi-agent management (Daemon only; TUI reads a limited subset for default-agent validation only) |

---

## Complete CLI Configuration Example

CLI configuration is concise and clear. Here is a complete example:

```toml
# ~/.config/xiaoo/config.toml

[llm]
provider = "anthropic"
model = "claude-sonnet-4-20250514"
api_key_env = "ANTHROPIC_API_KEY"

# Predefined subagent roles (CLI supported) ⭐
[subagent.code_reviewer]
description = "Code review specialist - reviews code quality"
prompt = "You are a code review specialist. Review for quality, security, and best practices."
max_turns = 5

[subagent.code_reviewer.tools]
bash = true
file_read = true
glob = true
grep = true

# Skills configuration (optional)
[skills]
dirs = ["~/.xiaoo/skills"]

# Context compression (optional)
[compact]
auto_compact_ratio = 0.75
# summary_llm_attempt_timeout_secs = 600  # per-attempt timeout for the streamed summary LLM call (2 attempts)

# Tracing (optional)
[trace]
storage_backend = "stdout"

# Hooker (optional)
[hooker]
default = "all"
```

> **Note**: `[hooker] default` accepts only `all` or `none`
> (`crates/agent-types/src/hook/config/boot_configs.rs`); any other value
> is rejected by `config validate`.

> Use `--context-window`, `--max-tokens`, and `--reasoning-effort` to configure a local CLI run. The CLI reads these settings from arguments. The daemon supports `llm.profiles`, `llm.active_profile`, and `llm.context_window` in TOML.

### Multiple model connections: `[[llm.models]]`

CLI ✅ — the array form lists several model api+key connections in file
order; the **first entry is active**, the rest stay dormant:

```toml
[[llm.models]]
provider = "zai"
model = "glm-5"
api_key_env = "ZHIPU_API_KEY"
api_base = "https://open.bigmodel.cn/api/paas/v4"   # optional

[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
api_key_env = "DEEPSEEK_API_KEY"
```

A malformed entry (missing or blank `provider`/`model`, or a `provider`
name that is not a known provider — in any entry, dormant ones included)
or a coexisting flat
`llm.provider` / `llm.model` / `llm.api_key_env` / `llm.api_base` /
header table aborts the run with a hard error — the array form never
silently falls back to the default provider. Command-line flags
(`--provider` / `--model` / `--api-base` / `--api-key`) still override the
active entry. See [Configuration File Guide](./config_file_guide.md).

### Model request headers

For an OpenAI-compatible provider, use one of the following tables. Use environment
references for secrets and launch each one-shot process with its own task values.

```toml
[llm.request_header_env]
x-engine-task-type = "ENGINE_TASK_TYPE"
x-engine-task-id = "ENGINE_TASK_ID"
```

For values you want to store directly in `config.toml`:

```toml
[llm.request_header]
x-engine-task-type = "review"
```

The tables are mutually exclusive, including empty tables. Missing environment
variables, blank values, invalid headers and case-insensitive duplicate names
fail before model calls. Client-controlled names such as `Authorization`,
`Content-Type`, `Host` and `Content-Length` are reserved. Values are read when
the model client is created and reused for streaming, non-streaming and retries.
Cross-origin redirects are blocked for clients with custom headers. Model
metadata requests and MCP use their own configuration. Changing the provider
or API base through the TUI clears the previous endpoint's configured headers.


---

## CLI Usage

### Basic Usage

```bash
# Single execution
xiaoo --cli run -p "Count the characters in hello world"

# Use specific configuration file
xiaoo --cli run --config /path/to/config.toml -p "Your prompt"

# Show debug information
xiaoo --cli run --debug -p "Your prompt"

# Disable tool execution
xiaoo --cli run --no-tools -p "Just answer this question"

# Read a large UTF-8 prompt without passing its contents through argv
cat prompt.txt | xiaoo --cli run
xiaoo --cli run < prompt.txt
cat context.txt | xiaoo --cli run -p "Summarize this context"
```

When stdin is not a terminal (a pipe or redirected file), CLI reads UTF-8 text
from stdin to EOF and uses it as the prompt. If `-p/--prompt` is also provided,
stdin is appended after the argument text, separated by a newline when both are
nonempty. Stdin whitespace and newlines are preserved. Terminal stdin is not read;
an empty stdin leaves the argument prompt unchanged. Prompt reading is included
in the overall `--timeout` deadline. This avoids the operating system's argv size
limits without an additional flag.

### Parameter Description

| Parameter | Description | Default |
|------|------|--------|
| `-p, --prompt` | Prompt to send to agent. **Optional and repeatable** (`num_args = 1..`); repeats are joined into one prompt. Piped stdin is appended on a new line | — |
| `--config` | Configuration file path (also accepts `XIAOO_CONFIG` env var). `global` | Platform default `~/.config/xiaoo/config.toml` (`%APPDATA%\xiaoo\config.toml` on Windows) |
| `--debug` | Show intermediate process (turns, tool calls, etc.). `global` | false |
| `--provider` | Override provider in configuration file | - |
| `--model` | Override model in configuration file | - |
| `--api-key` | Override API key in configuration file / env | - |
| `--api-base` | Override API base URL in configuration file | - |
| `--system` | Override default system prompt | built-in `cli_default_system_prompt.txt` |
| `--max-turns` | Maximum number of turns for a local run; `0` = unlimited. Accepted but ignored with `--attach` (the daemon decides) | Engine default: `DEFAULT_MAX_TURNS` in `crates/core/src/runtime.rs` (128 at the time of writing; `run --help` prints the live value) |
| `--context-window` | Effective context window for a local run | Dynamically resolved model window, with a static provider fallback |
| `--max-tokens` | Output ceiling per model completion for a local run | `[llm].max_tokens`, then a usable model catalog limit, then [one tenth of the window](config_file_guide.md#configuration-priority) subject to input and system reserves |
| `--timeout` | Overall task deadline in seconds, covering startup, tool execution and all turns; never resets | `43200` (12 hours) |
| `--no-tools` | Disable tool execution | false |
| `--tools` | Comma-separated allowlist of tool names; empty/unset = all tools | - |
| `--reasoning-effort` | Reasoning effort: default, off, high, max | default |
| `--format` | Output format: `default` (human-readable) or `json` (one event object per line) | `default` |
| `--title` | Human-readable session title | - |
| `-s, --session` | Resume an existing session by ID | new random UUID |
| `--agent` | Agent ID to use for this run | `defaultagent` |
| `--attach` | Attach to a running daemon at the given URL instead of running locally | - |
| `--mcp-config` | Path to standard MCP JSON config. `global` | `.mcp.json` discovery |
| `-v, --version` | Show version number. `global` | false |

> `--config`, `--debug`, `--mcp-config`, and `-v/--version` are `global = true`
> clap args, so they can appear before or after the `run` subcommand
> (`apps/endside/src/cli/entry.rs`). The remaining flags are
> `run`-subcommand options (`entry.rs`). `XIAOO_CONFIG` env var falls
> back to the platform default when neither `--config` nor the env var is set.
> A path supplied by `--config` or `XIAOO_CONFIG` must exist; a missing explicit
> file fails the run instead of silently using empty configuration. Only an
> absent platform-default file is treated as empty configuration.

> `--provider`, `--model`, `--api-key`, and `--api-base` override only the
> top-level `[llm]` keys; they are not profile-aware.

> Behind a gateway with an untrusted certificate, every LLM request — chat, model
> list, embeddings — fails the TLS handshake until the CLI is run with
> `NODE_TLS_REJECT_UNAUTHORIZED=0`. Scope and caveats:
> [Self-signed gateways](./config_file_guide.md#self-signed-gateways-node_tls_reject_unauthorized).

### Task token limits

```bash
xiaoo --cli run --prompt "Review this change" \
  --context-window 32768 --max-tokens 4096
```

The context window drives input budgeting and compaction for the root agent and
its subagents. Compaction uses an input token estimate. If the estimate still
exceeds the input budget after compaction, the current pre-check allows the
provider to decide whether to accept the request. The explicit output ceiling
applies across tool rounds, streaming, non-streaming, and retries. A compact
summary can request fewer tokens if its own budget is smaller. The ceiling
applies per request, so cumulative output across a task can be higher.

Both flags take positive integers. Startup rejects a limit above a known model
maximum, an output reservation that leaves no input budget, and an output
ceiling the adapter cannot honor. Ollama's adapter does not support an explicit
output ceiling. Daemon-attached runs use daemon settings and reject both flags.
`--max-turns` is still accepted with `--attach`, but it has no effect there: the
daemon's session and agent-role configuration decides the turn limit.
When model metadata is unavailable, the static provider window supplies the
default. The provider still enforces its own hard limits.

`--max-tokens` matches the TUI's `[llm].max_tokens` setting, and
`--context-window` matches the daemon's `[llm].context_window` setting.
Existing callers can still pass `--max-output-tokens` and `--context-limit-tokens` as aliases.

For local JSON runs, `session_start.data.token_limits` reports the effective
`context_limit_tokens` and agent-turn `max_output_tokens` without credentials.

### Subcommands

| Subcommand | Description |
|------|------|
| `run` | Run a single prompt through the AgentLoop |
| `serve` | Start a local daemon server (`--port`, `--hostname`). Forwards to an externally installed `xiaoo-daemon` binary (fails if it is not installed); defaults to the daemon port `18080` (`entry.rs`). |
| `export <session_id>` | Export a session transcript from a running daemon (`--port`, `--client-id`). Known inconsistency: the CLI sends `GET /api/v1/runtimes/export/{session_id}` (`entry.rs`) while the daemon only registers `POST /api/v1/runtimes/export` with the runtime id in the JSON body (`apps/serverside/src/httpserver/router.rs`), so this subcommand currently fails against the daemon. |
| `debug` | Inspect resolved configuration and internal state |
| `skill` | Manage skills |

Source: the `Command` enum in `apps/endside/src/cli/entry.rs`.

---

## CLI and Subagent

CLI supports `[subagent]` configuration, allowing the main agent to delegate tasks to specialized subagents.

> **Note**: Tools configuration supports two formats. See [Configuration File Guide](./config_file_guide.md#subagent---predefined-subagent-roles-new) for details.

### Configuration Example

```toml
[subagent.code_reviewer]
description = "Code review specialist"
prompt = "You are a code review specialist."
max_turns = 5

[subagent.code_reviewer.tools]
bash = true
file_read = true
glob = true
grep = true
```

> `[subagent.<role>.tools]` acts as a visibility mask on the subagent lane's tool
> registry (`false` removes, `true` re-inserts, unlisted tools stay visible). See
> [Configuration File Guide](./config_file_guide.md#subagent---predefined-subagent-roles-new)
> for details.

### Use Cases

```bash
# Code review task (main agent will automatically delegate to code_reviewer subagent)
xiaoo --cli run -p "Review my authentication module for security issues"

# Test writing task (main agent will automatically delegate to test_writer subagent)
xiaoo --cli run -p "Write comprehensive tests for user registration API"
```

### How It Works

When CLI has subagent configured:
1. Main agent receives subagent delegation rules in system prompt
2. Main agent detects if user request matches subagent description
3. If matched, main agent calls `spawn_subagent(subagent_role_id="xxx")`
4. Subagent executes asynchronously, main agent calls `join_subagent` to wait for results
5. Main agent returns results to user

---

## CLI vs Other Modes

| Feature | CLI | TUI | Daemon |
|------|-----|-----|--------|
| Running mode | Single command | Interactive UI | HTTP API service |
| Multi-role switching | ❌ | ✅ (Tab key) | ✅ |
| LSP diagnostics | ❌ | ✅ | ✅ (`[lsp]` is parsed and wired by the daemon) |
| Remote connection | ✅ (`--attach <url>`) | ✅ | ❌ |
| Channel integration | ❌ | ❌ | ✅ |
| Subagent delegation | ✅ | ✅ | ✅ |
| Session persistence | ✅ (`-s/--session <id>`, `export`) | ✅ | ✅ |
| Interactive Q&A | ❌ | ✅ | ✅ |

Notes:
- **LSP**: the daemon parses `[lsp]`
  (`apps/serverside/src/daemon_config.rs`) and builds an LSP registry when
  `enabled = true` (`daemon_config.rs`), wired into the runtime at
  `apps/serverside/src/daemon_runtime.rs`. The CLI does not read `[lsp]`.
- **Remote connection**: `xiaoo --cli run --attach <url>` talks to a running
  daemon instead of running locally (flag parsing in
  `apps/endside/src/cli/entry.rs`; implementation in `apps/endside/src/cli/attach.rs`).
  Local-only limits such as `--max-turns` are accepted but ignored there; the
  daemon decides them. See [Termination reasons and exit codes](#termination-reasons-and-exit-codes).
- **Session persistence**: `-s/--session <id>` resumes/continues a session
  (`entry.rs`), and
  `xiaoo --cli export <session_id>` is intended to export a transcript from a
  running daemon, but the CLI's `GET /api/v1/runtimes/export/{session_id}`
  request does not match the daemon's `POST /api/v1/runtimes/export` route
  (`entry.rs` vs `router.rs`), so the export currently fails.

---

## FAQ

### Q: Does CLI support agent role configuration?

**A**: ❌ No. `[agent]` configuration only takes effect in TUI and Daemon. CLI does not support multi-role switching.

For multi-role functionality, use:
- **TUI**: `xiaoo` + Tab key switching
- **Daemon**: HTTP API + agent role configuration

### Q: Will CLI-configured subagents take effect?

**A**: ✅ Yes. CLI fully supports `[subagent]` configuration, and the main agent will automatically delegate tasks.

### Q: How to check if CLI configuration is loaded correctly?

**A**: Use the `--debug` parameter:
```bash
xiaoo --cli run --debug -p "test"
```
Output will show:
- Configuration file path
- Provider and model information
- Configuration values like max_turns

### Q: What scenarios is CLI suitable for?

**A**: CLI is suitable for:
- Single task execution
- Script integration
- Quick testing
- Automated workflows

Not suitable for:
- Long conversations
- Multi-role collaboration
- LSP diagnostics required
- Channel integration (Feishu/Telegram)

### Q: How does CLI handle long conversations?

**A**: By default each CLI run creates a new session (a fresh random UUID). Sessions **are** supported:

- **Resume**: pass `-s/--session <id>` to reuse an existing session ID
  (`apps/endside/src/cli/entry.rs`, consumed at `entry.rs`).
- **Export**: `xiaoo --cli export <session_id>` is intended to export a
  transcript from a running daemon, but its `GET /api/v1/runtimes/export/{session_id}`
  request does not match the daemon's `POST /api/v1/runtimes/export` route
  (`entry.rs` vs `router.rs`), so the export currently fails.
- **Remote**: `--attach <url>` runs the turn against a daemon that owns the
  session state (`entry.rs`).

For fully interactive long conversations, prefer:
- **TUI**: Supports session save and restore
- **Daemon**: Supports session persistence

---

## CLI Best Practices

### 1. Environment Variable Management

```bash
# Set API keys in ~/.bashrc or ~/.zshrc
export ANTHROPIC_API_KEY="sk-ant-..."
export OPENROUTER_API_KEY="sk-or-..."
```

### 2. Concise Configuration File

```toml
# Only configure essentials
[llm]
provider = "anthropic"
model = "claude-sonnet-4-20250514"
api_key_env = "ANTHROPIC_API_KEY"

# Configure subagents to improve task quality
[subagent.code_reviewer]
description = "Code review specialist"
prompt = "You are a code review specialist."
max_turns = 5

[subagent.code_reviewer.tools]
bash = true
file_read = true
glob = true
grep = true
```

### 3. Usage Examples

```bash
# Quick code review
xiaoo --cli run -p "Review src/auth.rs for security issues"

# Quick test generation
xiaoo --cli run -p "Generate unit tests for user.rs"

# Simple Q&A (disable tools)
xiaoo --cli run --no-tools -p "Explain the difference between TCP and UDP"

# Debug mode to view execution process
xiaoo --cli run --debug -p "List all Python files in the project"
```

---

## Reference Links

- **General Configuration**: [config_file_guide.md](./config_file_guide.md)
- **Subagent Configuration**: [config_file_guide.md#subagent](./config_file_guide.md#subagent-预定义subagent角色)
- **TUI Configuration**: [tui_config.md](./tui_config.md)
- **Daemon Configuration**: [daemon_config.md](./daemon_config.md)
- **Quick Start**: [README.md](../README.md)

## LLM request timeout and retries

Non-streaming calls start with an initial attempt plus at most **5 retries**.
Foreground calls bound each attempt at **180 seconds** and the whole call at
**360 seconds** (two full-length attempts), which stays below the CLI task
deadline so one hung call cannot consume the entire turn. Retries back off
exponentially from 200 ms and a `Retry-After` hint is honoured up to a
5-second cap.

Off-path work (context compaction) streams: it runs **two attempts**, each
bounded by `[compact] summary_llm_attempt_timeout_secs` (**600 seconds** by
default) with no overall budget, on top of the streaming read deadlines below.
This per-attempt budget covers the whole attempt and starts before those read
deadlines, so keep it above them for a stalled read to be attributed to its own
deadline.

Streaming calls have **no total budget**: liveness is enforced per read. By
default the first byte is allowed **300 seconds** for the response head and
again for the first chunk (slow prefill), then each chunk gap must stay under
**300 seconds**. These are separate phase budgets: response headers start a
fresh first-body-byte wait; connection and header waiting do not consume the
body's first-chunk budget. Every nonempty body chunk resets the idle timer,
including SSE keep-alives, reasoning/tool-call data and incomplete frames.
Concurrent requests have independent timers, and healthy streams have no total
duration limit. Deadlines are enforced by each provider's actual HTTP send/read
operations; there is no outer activity-reporting watchdog or task-local
reporting contract. Custom providers must enforce equivalent transport
deadlines themselves. Streaming allows at most **3 retries** by default — but
because there is no total budget, a peer that never answers is only cut off
after roughly `attempts × (first-chunk + idle)`, i.e. about **40 minutes** with
the defaults (4 × 600 s). Lower `XIAOO_LLM_STREAM_MAX_RETRIES`, or the two
deadlines, when a stalled gateway must fail fast.

All three numbers are tunable through the environment — read once, before the
first LLM call, so the daemon must be restarted for a change to take effect:

| Variable | Default | Covers |
|----------|---------|---------|
| `XIAOO_LLM_STREAM_FIRST_CHUNK_TIMEOUT_SECS` | `300` | Response head and first body chunk (each gets its own budget); error-body reads use it but are capped at 60 s |
| `XIAOO_LLM_STREAM_IDLE_TIMEOUT_SECS` | `300` | Gap between two body chunks once data is flowing |
| `XIAOO_LLM_STREAM_MAX_RETRIES` | `3` | Transport retries after the initial attempt (4 attempts in total) |

`0` disables a deadline down to a safety ceiling (3600 s for the response head
and body chunks); a retry count above `10` is clamped. Error-body reads are
always capped at 60 s, so neither knob can stretch them. An unparsable value
falls back to the default and logs a warning. When a stream times out, the
exhausted chain leads with a one-line hint naming the phase that stalled, the
deadline that actually bounded it and the knob to raise, and a
`source=llm_stream_timeout` block lands in the shared error log. A chain that
stops without a retry keeps the raw `timeout` error and writes the same
guidance as a `source=llm_stream_timeout_hint` block instead. See
[Streaming Read Deadlines and Retries](./config_file_guide.md#streaming-read-deadlines-and-retries).

Transient transport, stream, rate-limit and recoverable server errors are
retried; authentication/configuration errors and cancellation are not.
Provider/Agent layers do not stack retries. Exhaustion ends the current turn,
even if an error hook offers recovery. TUI shows the error and waits for new
user input. CLI closes the session and exits nonzero. Stream retries discard
partial text/reasoning from failed attempts.

## CLI task deadline

`xiaoo --cli run` defaults to an overall deadline of **43200 seconds (12 hours)**.
Use `--timeout <positive integer>` to change it for local or attach mode:

```bash
xiaoo --cli run --timeout 300 -p "Review the repository"
xiaoo --cli run --attach http://127.0.0.1:18080 --timeout 900 -p "Run the checks"
```

The same deadline covers asynchronous startup, all LLM requests and retries,
tool execution, and all agent turns. It does not reset when a new phase starts
or a stream produces output. It is independent of the LLM request timeout, and
raising it does not relax the per-call budgets: a single `bash` tool call still
stops at **120 seconds** by default and a single `grep` call at **300 seconds**,
both capped at **600 seconds** (raise `BASH_MAX_TIMEOUT_MS` /
`GREP_MAX_TIMEOUT_MS` for longer single commands), non-streaming LLM calls keep
their 180 s per-attempt / 360 s overall budgets, and streaming calls still have
no total budget — see [LLM request timeout and retries](#llm-request-timeout-and-retries).

On expiry, local CLI cancels the turn, terminates CLI-owned process groups
(including running shell tools), and closes the session. Attach mode sends cancel
and close RPCs; a failed cancel does not skip close. The CLI exits nonzero with
a deadline error (an `error` event in JSON mode).

Session shutdown has a separate 30-second cleanup limit; attach cancellation
allows up to 5 seconds, and local MCP shutdown allows up to 5 seconds. Cleanup
may therefore extend process lifetime beyond the task deadline. Shutdown errors
are reported explicitly, including when an unreachable daemon prevents confirming
that its session closed. CLI-owned process groups are reaped before error exit.

## Interrupts (SIGINT / SIGTERM)

`xiaoo --cli run` installs its own SIGINT/SIGTERM handling; the other
subcommands (`serve`, `export`, `debug`, `skill`) keep the operating system's
default behaviour.

The **first** signal cancels the run gracefully and takes the same cleanup path
as an expired deadline: the turn is cancelled, CLI-owned process groups
(including running shell tools) are terminated, the session is closed — bounded
by the same 30-second shutdown limit — and in attach mode the lease is detached.
An `error` event is emitted in JSON mode. The CLI then **dies by that same
signal**, so a parent shell observes a signal death and honours the
wait-and-cooperative-exit convention on Ctrl+C; shells still report **130** for
SIGINT and **143** for SIGTERM. A signal that arrives while a phase is not
cancellable is still honoured by the watchdog below.

A **second** signal, or a **52-second** grace period elapsing without the
graceful path finishing, force-exits the same way — after reaping CLI-owned
process groups and, in JSON mode, emitting an `error` event. The grace period is
derived from the cleanup chain it must cover — attach cancel (5 s), session
close (30 s), attach detach (5 s), local MCP shutdown (5 s) and process-group
reaping (5 s), plus 2 s of slack — so raising one budget cannot silently
truncate the others. The forced path may additionally wait for an in-flight reap
(≤ 5 s) and run its own (≤ 5 s), so an interrupt terminates the process within
roughly a minute. Reaping itself is best-effort inside its 5-second budget: with
17 or more live process groups the per-group 300 ms grace no longer fits and the
remaining groups are SIGKILLed directly, and a group registered after a sweep
started is not covered by that sweep.

Tool commands run in their own process groups, so a terminal Ctrl+C does not
reach them directly — the explicit reap above is what stops them.

## Termination reasons and exit codes

A local `run` reports how its root turn ended in the final `response` event and
in the process exit status:

| `data.outcome` | `data.stop_reason` | Exit status | Meaning |
|---|---|---|---|
| `complete` | — | 0 | The turn finished normally |
| `max_turns_reached` | `max_turns` | 1 | The loop stopped at the turn limit, so the task is incomplete |
| `budget_exhausted` | `max_tokens` | 1 | The reply was cut off by the output token limit |
| `cancelled` | `cancelled` | 1 | The turn was cancelled before completion |

`data.outcome` is always present and uses the same tags as the daemon's
`turn_outcome` and the `*.Session.lifecycle.state` hook `outcome`.
`data.stop_reason` appears only for the three soft terminations. Text mode keeps
any partial reply on stdout and writes one `[error] <outcome>: …` diagnostic to
stderr. Use the final `response` for the root turn's reason: a `loop_end` event
carries a per-lane `stop_reason` that any subagent can overwrite, so it must not
be used to infer the root outcome.

`--max-turns` bounds the loop for a local run; `0` means unlimited and an unset
value uses the engine default, which is the `DEFAULT_MAX_TURNS` constant in
`crates/core/src/runtime.rs` — `run --help` prints its current value, so this
page never has to be the source of truth for the number. Reaching the limit
reports `max_turns_reached` even when the last allowed turn produced a text
answer, because tools are withheld on that final turn.

`--attach` forwards the daemon's SSE events unchanged, so JSON consumers read
`turn_outcome` from the `done` event. It exits with status 1 for the three soft
terminations and 0 when the daemon reports `complete`; a daemon that omits
`turn_outcome` or reports an unknown tag is treated as unreported and exits 0.
An omitted tag (older daemon) stays silent, while a tag this build cannot
interpret also warns — `[warn] daemon reported an unknown turn_outcome tag …` on
stderr in text mode, a `tracing` warning in JSON mode — so an unrecognized soft
termination is not mistaken for a verified `complete`.

## JSON response usage

Local `run --format json` includes a `data.usage` object in its final `response`
event, alongside the existing `raw_reply`, `session_id`, `outcome`, and
`stop_reason` fields:

```json
{"type":"response","data":{"raw_reply":"done","session_id":"session-1","usage":{"input_tokens":100,"output_tokens":20,"reasoning_tokens":5,"total_tokens":125,"cache_read_tokens":60,"cache_write_tokens":10,"model":"test-model","duration_ms":1234,"token_scope":"agent_task","total":{"input_tokens":100,"output_tokens":20,"reasoning_tokens":5,"total_tokens":125,"cache_read_tokens":60,"cache_write_tokens":10},"last":{"input_tokens":10,"output_tokens":2,"reasoning_tokens":0,"total_tokens":12,"cache_read_tokens":6,"cache_write_tokens":1}},"outcome":"complete"}}
```

Token counts are provider-reported, not estimates. `token_scope` is `agent_task`:
`usage.total` sums every successful root-agent LLM request in the current task,
including all tool rounds and requests before/after a suspended lane resumes.
`usage.last` contains only the latest request. The existing flat token fields
are aliases of `usage.total`, so clients reading those fields receive cumulative
usage. A new user task in the same session resets the accounting period.
Subagent and compression requests are not included in this per-agent total;
failed requests without provider usage cannot be counted. Cache counts are subsets
of input tokens; unreported counts are zero. `output_tokens` counts VISIBLE
output only (opencode `tokens_output` semantics): reasoning/thinking tokens are
reported separately in `reasoning_tokens` and included in `total_tokens`.
Providers that report no reasoning breakdown (Anthropic, Ollama) fold thinking
into `output_tokens` with `reasoning_tokens` zero. `model` is the configured model.
`duration_ms` measures the gateway turn and session close. `--attach` continues
to forward daemon SSE events. Old snapshots cannot reconstruct usage omitted
before this change.

### JSON tool progress events

Local `run --format json` emits one JSON object per stdout line and flushes each
progress event immediately. Progress does not require `--debug`; debug text goes
to stderr. The final `response` event and its usage fields remain available.

| Event `type` | `data` fields (in addition to `session_id` and `agent_id`) |
|---|---|
| `turn_started` | `turn`: agent-local loop turn number |
| `tool_call` | `call_id`, `tool_name`, `args_preview`, `status` |
| `tool_result` | `call_id`, `tool_name`, `args_preview`, `output_preview`, `is_error` |
| `loop_end` | `turn_count`, `total_tokens`, `stop_reason` (per lane; read the root turn's reason from the final `response`) |

```json
{"type":"turn_started","data":{"session_id":"s1","agent_id":"defaultagent","turn":1}}
{"type":"tool_call","data":{"session_id":"s1","agent_id":"defaultagent","call_id":"c1","tool_name":"bash","args_preview":"{\"command\":\"pwd\"}","status":"running"}}
{"type":"tool_result","data":{"session_id":"s1","agent_id":"defaultagent","call_id":"c1","tool_name":"bash","args_preview":"{\"command\":\"pwd\"}","output_preview":"/workspace","is_error":false}}
```

Correlate tool events with `(session_id, agent_id, call_id)`. Parallel tools and
subagents can interleave events; each tool has one `tool_call` followed by its
`tool_result`. `status` describes the first observed lifecycle state (usually
`running`, or `pending`/`denied`/`failed`/`completed`). A result without a lifecycle
start gets a preceding `tool_call` with `status: "reported"`. Argument and output
fields contain runtime previews. `--attach` continues to forward the daemon's
existing SSE event schema.
