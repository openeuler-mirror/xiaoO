# MCP (Model Context Protocol) Support

XiaoO can expose tools from any [Model Context Protocol](https://modelcontextprotocol.io/) server to the agent loop. Each connected MCP server's tools become first-class XiaoO tools, named `mcp__{server}__{tool}`, and are dispatched to the server via JSON-RPC over stdio, legacy SSE, or Streamable HTTP.

This works in **all runtimes**: CLI, TUI, and daemon.

## Opt-in long-term memory automation

Set `[memory_automation] enabled = true` and select an existing `[[mcp.servers]]`
entry with `server = "ram-a"`. The selected server must provide both
`memory_search` and `memory_ingest`. Recall is appended as bounded
`<untrusted_long_term_memory>` system context; it never modifies the user
message. Ingest is queued durably and MCP failures only produce degraded logs,
never a failed completed turn. Use `allowed_agent_roles` to limit automation.

```toml
[memory_automation]
enabled = true
server = "ram-a"
recall_top_k = 5
recall_token_budget = 512
context_messages = 4
queue_path = "memory-automation-queue.jsonl"
queue_capacity = 256
max_retries = 5
retry_backoff_ms = 250
allowed_agent_roles = ["main"]
```

## Configuration

Add an `[mcp]` section with a `[[mcp.servers]]` array entry per server. Place it in `~/.config/xiaoo/config.toml` (CLI/TUI) or the daemon config file.

XiaoO also imports the standard `mcpServers` object from JSON. The lookup order
is deterministic:

1. `--mcp-config <path>`
2. `XIAOO_MCP_CONFIG`
3. `.mcp.json` in the current workspace
4. `~/.config/xiaoo/mcp.json`

An explicitly selected file must exist, and any selected file must parse and
validate successfully. Invalid JSON is a startup error rather than an empty
configuration. JSON entries are runtime-only: TUI configuration saves never
copy them into `config.toml`. A server name present in both TOML and JSON is a
startup error that identifies both source files; entries are never silently
overwritten.

### Standard `.mcp.json` Streamable HTTP server

The key under `mcpServers` becomes the server name:

```json
{
  "mcpServers": {
    "ram-a": {
      "transport": "streamable_http",
      "url": "http://127.0.0.1:18081/mcp",
      "bearer_token_env": "RAM_A_TOKEN",
      "agent_id": "xiaoo",
      "headers": {
        "X-XiaoO-Client": "ram-a"
      },
      "timeout_ms": 30000
    }
  }
}
```

`transport` uses the exact string `streamable_http`. Unknown fields, invalid
HTTP(S) URLs, zero timeouts, malformed headers, and secret-bearing headers
such as `Authorization` are rejected. `bearer_token_env` stores only the name
of an environment variable; put the token in that environment variable, never
in JSON. Fixed `headers` are intended only for non-sensitive routing or client
metadata.

### RAM-A Streamable HTTP memory server

For RAM-A, point xiaoO at the server's `/mcp` endpoint and read the bearer
token from the environment:

```json
{
  "mcpServers": {
    "ram-a": {
      "transport": "streamable_http",
      "url": "http://127.0.0.1:18081/mcp",
      "bearer_token_env": "RAM_A_XIAOO_TOKEN",
      "agent_id": "xiaoo",
      "timeout_ms": 30000
    }
  }
}
```

Then enable automatic memory explicitly in `config.toml` with the `[memory_automation]`
section shown in [Opt-in long-term memory automation](#opt-in-long-term-memory-automation).

`Mem OK` in the TUI reports RAM-A connection and recent-operation health; it
does not override `allowed_agent_roles`. A turn whose active role is not
allowlisted deliberately skips both recall and ingest.

RAM-A expects MCP protocol version `2025-11-25` and bearer auth on every MCP
request. If `agent_id` is configured, xiaoO sends `X-Agent-ID`; it must match
the RAM-A token binding. Do not put transport-managed headers such as
`Origin`, `Authorization`, `X-Agent-ID`, `mcp-session-id`, or
`mcp-protocol-version` in `.mcp.json` `headers`; xiaoO rejects them during
config validation. A local non-browser xiaoO process normally omits `Origin`.
Keep the RAM-A service on localhost or behind a TLS reverse proxy, and use the
RAM-A deployment guide for SQLite, provider, and single-instance limits.

### stdio server (local subprocess)

```toml
[[mcp.servers]]
name = "filesystem"                    # logical name; tools become mcp__filesystem__<tool>
transport = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
env = { }                              # optional extra env vars for the child
enabled = true                         # optional, default true
timeout_ms = 30000                     # handshake + per-request timeout
```

### SSE server (remote HTTP+SSE)

```toml
[[mcp.servers]]
name = "remote-tools"
transport = "sse"
url = "http://localhost:8080"
timeout_ms = 30000
```

### Disabling a server without removing it

```toml
[[mcp.servers]]
name = "experimental"
command = "node"
args = ["./exp-server.js"]
enabled = false
```

### Declaring effect profile (parallel execution)

The MCP protocol does not expose whether a tool is read-only or has side
effects, so xiaoO defaults to the most conservative assumption: any batch
containing an MCP tool is executed sequentially. If you know a server's tools
are read-only, declare an `[mcp.servers.effect]` section so they can run in
parallel with other parallel-safe tools:

```toml
[[mcp.servers]]
name = "lookup"
transport = "stdio"
command = "./lookup-server"

[mcp.servers.effect]
reads_filesystem = true      # reads the local fs
writes_filesystem = false    # does not write the fs
network_access = false       # no network
side_effects = false         # no other side effects
```

All four fields default to `true`. A tool is parallel-safe only when
`writes_filesystem` and `side_effects` are both `false` **and** at least one of
`reads_filesystem` or `network_access` is `true`.

## How tools are surfaced

At session start, xiaoO's runtime resolver:

1. Spawns/connects each enabled MCP server.
2. Performs the MCP `initialize` handshake and sends `notifications/initialized`.
3. Calls `tools/list` (following pagination cursors) to enumerate tools.
4. Registers every returned tool as `mcp__{server_name}__{tool_name}`.

Unreachable servers are logged at `warn` level and skipped — they never block agent startup.

## Visibility per agent / subagent

MCP tools participate in the same `[subagent.<role>.tools]` and `[agent.<role>.tools]` visibility mechanism as builtins. Reference them by their full namespaced name:

```toml
[subagent.researcher]
description = "Research specialist"
max_turns = 8

[subagent.researcher.tools]
"mcp__filesystem__read_file" = true
"mcp__filesystem__write_file" = false
```

If no `tools` map is configured for a role, all MCP tools are visible by default (same as builtins).

## Tool semantics

- **Input schema**: the MCP server's JSON Schema is passed through to the LLM unchanged — the model sees exactly what the server declares.
- **Output**: MCP `content` blocks are flattened to a string. Text blocks are concatenated; image and resource blocks are summarised as placeholders (e.g. `[image mime=image/png bytes=2048]`).
- **Errors**: if the server returns `is_error: true`, the tool result is marked as an error for the agent; JSON-RPC-level errors surface as a failed tool execution.
- **Cancellation**: when the turn is cancelled, an in-flight `tools/call` is abandoned — the transport sends `notifications/cancelled` for that request id, stops waiting, and drops any response that arrives afterwards. MCP cancellation is advisory: a server may still finish side effects it has already started.

### Tool progress

With MCP 2025-11-25 over stdio or Streamable HTTP, each matching
`notifications/progress` restarts the call's `timeout_ms` interval.
The local TUI shows the latest multiline message above the input box.
Scroll over it with the mouse wheel to see longer messages. A successful
call leaves its last frame visible until another update or the end of the
turn. Progress stays out of conversation history.

## Lifecycle

- Connections are lazily established on the first session resolve and cached for the lifetime of the resolver — subsequent sessions reuse the live connections.
- stdio child processes are killed when the xiaoO process exits (`kill_on_drop`). A graceful `shutdown` is best-effort.
- SSE connections are dropped when the resolver is dropped.

## Limitations (current)

- Retries are deliberately narrow. Tool calls are **not** retried or
  backed off. The one exception is
  `initialize`, which is retried once when the server answers 429 with
  `Retry-After` (`crates/mcp/src/transport/streamable_http.rs`). Streamable HTTP SSE streams also resume after
  a drop, honouring the server's `retry` field as the delay before reconnecting
  with `Last-Event-ID` (`crates/mcp/src/transport/streamable_http.rs`).
  Arbitrary tool calls are excluded from the 429 retry because the server may
  have already performed a side effect.
- No wildcard visibility (`mcp__*__*`); use exact tool names.
- MCP `resources` and `prompts` are not exposed — only `tools`.
- No hot-reload: changes to `[[mcp.servers]]` require restarting xiaoO.

## Troubleshooting

- **Server never connects**: run with `RUST_LOG=mcp=warn` to see spawn/handshake errors. Confirm the `command`/`args` invoke the server manually.
- **Tool not visible to the agent**: check the configured `tools` allowlist includes the exact `mcp__{server}__{tool}` name; a typo produces an "unknown tool name in visibility config" error at startup.
- **Stale connections after config edit**: restart xiaoO; MCP clients are cached for the resolver's lifetime.

### Diagnostics

Prefer the built-in reports over manual reproduction:

- `xiaoo-daemon config mcp` prints the resolved MCP client catalog as JSON,
  including the JSON-config path resolved from `--mcp-config`/`~/.config/xiaoo/mcp.json`
  (`apps/serverside/src/main.rs`; catalog assembly in
  `apps/serverside/src/mcp_management.rs`).
- `xiaoo-daemon config mcp-server` prints the `[mcp_server]` preflight report —
  validation of the endpoint tokens, workspace, origins, and `agent_role`
  references (`apps/serverside/src/main.rs`;
  `apps/serverside/src/mcp_server_management.rs`).

Both are reached via the `config` subcommand dispatch
(`apps/serverside/src/main.rs`). Resolution helpers for the
JSON config location are implemented in `crates/mcp/src/json_config.rs`
and re-exported via `apps/shared/src/mcp_support.rs`.


---
# Use xiaoO as MCP server
### [mcp_server] - Streamable HTTP MCP Server

The daemon can expose two independent MCP 2025-11-25 Streamable HTTP
endpoints on the same host and port as the runtime API:

| Endpoint | Exposed tools | Capability profile |
|----------|---------------|--------------------|
| `/mcp/chatbot` | `chat`, `chat_status`, `chat_cancel` | Only `web_search` and `webfetch` internally |
| `/mcp/agent` | `agent`, `agent_status`, `agent_cancel` | Full local Core agent, or a fixed configured agent role, excluding interactive `ask_user_question` and non-channel `send_file` |

Both endpoints expose a submit tool, a status tool, and a cancel tool, and
follow the same asynchronous operation model
(`apps/serverside/src/mcp_server.rs`):

- `/mcp/chatbot` exposes `chat`, `chat_status`, and `chat_cancel`;
  `/mcp/agent` exposes `agent`, `agent_status`, and `agent_cancel`.
- `chat` / `agent` start an operation and return immediately.
- `chat_status` / `agent_status` poll an operation previously returned by
  `chat` / `agent`. They take `operation_id` and are the only way to observe
  completion or read `reply` — the cancel tools answer with an acknowledgement
  only; they reject an empty `operation_id` as a tool error, and an
  `operation_id` from the other endpoint is also a tool error rather than a
  usable status — reported with the same `unknown or expired operation_id`
  wording as a never-issued ID, so a token on one endpoint cannot probe which
  operations the other endpoint is running
  (`apps/serverside/src/mcp_server.rs`).
- `chat_cancel` / `agent_cancel` request cancellation of a running operation
  and return immediately; see [Cancelling an operation](#cancelling-an-operation).

```toml
[mcp_server]
enabled = true
# Application-layer idle runtime timeout (0 = never reap, WARN).
idle_timeout_secs = 600
# MCP protocol session idle timeout (0 = never expire, WARN).
# Effective value is max(session_keepalive_secs, idle_timeout_secs).
session_keepalive_secs = 600
reaper_interval_secs = 30
# Browser requests carrying Origin are rejected when this is empty.
allowed_origins = []

[mcp_server.chatbot]
bearer_token_env = "XIAOO_MCP_CHATBOT_TOKEN"
workspace = "~/.xiaoo/mcp-chatbot-empty"

[mcp_server.agent]
bearer_token_env = "XIAOO_MCP_AGENT_TOKEN"
# Optional: bind every new /mcp/agent session to an [agent.<role>] preset.
agent_role = "xuanyuan"

# MCP agent mode requires the local backend. Omitting this section also
# selects the implicit local backend.
[server.operation_backend]
kind = "local"
```

Set both secrets before starting the daemon. They must be non-empty and
different:

```bash
export XIAOO_MCP_CHATBOT_TOKEN='replace-with-chatbot-token'
export XIAOO_MCP_AGENT_TOKEN='replace-with-agent-token'
xiaoo-daemon --host 127.0.0.1 --port 18080
```

Every MCP `GET`, `POST`, and `DELETE` request requires the endpoint-specific
`Authorization: Bearer ...` header. The normal `[http]` bearer token does not
grant access to either MCP endpoint. `[http.rate_limit]` also applies to MCP
requests.

The chatbot workspace is created at startup if necessary and must be empty.
The daemon refuses to start rather than deleting files from a non-empty
directory. It is only a fixed runtime working directory: the chatbot has no
file-read, file-search, file-write, or shell tools. Skills, plugins, upstream
MCP tools, hooks, role switching, planning, subagents, and LSP are also
disabled for this profile.

`mcp_server.agent.agent_role` is optional. When set, it must name an existing
`[agent.<role>]` section. New `/mcp/agent` sessions use that role's prompt,
turn limit, and tool visibility policy; clients cannot override the role in a
tool call. Existing sessions keep the role they were created with, so start a
new MCP agent session after changing this setting. When omitted, `/mcp/agent`
continues to use the role-neutral Core prompt.

Tool inputs are:

```json
{"name":"chat","arguments":{"message":"Hello","session_id":"mcp_chat_..."}}
```

```json
{"name":"chat_status","arguments":{"operation_id":"mcp_op_..."}}
```

```json
{"name":"agent","arguments":{"message":"Inspect this repository","workspace":"/absolute/existing/directory","session_id":"mcp_agent_..."}}
```

```json
{"name":"agent_status","arguments":{"operation_id":"mcp_op_..."}}
```

```json
{"name":"chat_cancel","arguments":{"operation_id":"mcp_op_..."}}
```

```json
{"name":"agent_cancel","arguments":{"operation_id":"mcp_op_..."}}
```

For `chat`, the call is **asynchronous** and follows the same operation model
as `agent`. It starts the turn and returns immediately: `structuredContent` is
`McpOperationOutput{operation_id, session_id, created, state}` where `state`
is a tagged union (`apps/serverside/src/mcp_server.rs`):

- `state: "running"` — carries `poll_after_ms` (the `CHATBOT_POLL_AFTER_MS` /
  `AGENT_POLL_AFTER_MS` constants in `apps/serverside/src/mcp_server.rs`, 5000 ms
  for the chatbot and 30000 ms for the agent at the time of writing — always read
  the value from the response instead of hardcoding it), a `snapshot` of the
  latest root-agent turn, and `cancel_requested`. `cancel_requested` sits next to
  `poll_after_ms` and `snapshot`, not inside `snapshot`: it is a record-level
  fact, while `snapshot` only describes turn progress. Do not call again
  before `poll_after_ms` elapses; the server enforces that interval by making an
  early request wait until the next poll is due or the operation finishes
  (`apps/serverside/src/mcp_server.rs`).
- `state: "done"` — carries `reply`, `outcome`, `usage`, `cancel_requested`,
  `turn_detached`, and an optional `error`. Check `outcome` before reading
  `reply`: `reply` is the complete result only when `outcome` is `complete`; for
  `max_turns_reached`, `budget_exhausted`, and `cancelled` it may be a partial
  reply and must not be treated as an answer; when `outcome` is `failed`,
  `reply` is empty, `usage` is absent, and `error` explains the failure.
  `cancel_requested` is carried here too, so a `complete` outcome can still be
  told apart from one that was never cancelled. `turn_detached` is `true` only
  when the wind-down backstop released the operation while its turn keeps
  running — see [Cancelling an operation](#cancelling-an-operation) — so a
  `failed` outcome with `turn_detached: true` must not be read as "the turn has
  stopped", and that session rejects new operations until the turn ends. It is
  **live**: it flips to `false` the moment the detached turn ends, which is
  exactly when the session accepts new operations again, so poll it instead of
  retrying `chat` / `agent` blindly.

So for both `chat` and `agent` the first turn is *not* completed in the same
call: an omitted `session_id` creates the session and the operation starts
running, and you must poll `chat_status` / `agent_status` with the returned
`operation_id` until `state` is `done` before starting another operation in
that session. Calling `chat` / `agent` again for a session with a live
operation returns a busy tool error naming the `operation_id` to poll and the
cancel tool that stops it (`apps/serverside/src/mcp_server.rs`).

### Cancelling an operation

`chat_cancel` / `agent_cancel` take the same `operation_id` as the status
tools and **return immediately** — they do not hold the request and do not
wait for the turn to unwind (`apps/serverside/src/mcp_server.rs`):

- The answer is an **acknowledgement only**: `McpCancelAck{operation_id,
  session_id, state, cancel_requested, newly_fired}`. It never carries
  `snapshot`, `reply`, `outcome` or `usage`, so cancelling cannot be used to
  read an operation around the `poll_after_ms` interval the status tools
  enforce. Read the result from the status tool.
- Cancelling a running operation fires the turn's cancellation token and
  answers with `state: "running"` and `cancel_requested: true`. Keep polling
  the status tool until `state` is `done`; the busy marker is only released
  when the turn actually finishes.
- `newly_fired` is `true` only for the call that actually fired the token, and
  `false` for a no-op call (the operation already finished, or the token had
  already been fired by an earlier call or another cancellation path). Use it
  to tell a first cancel from a repeat: a repeat that keeps answering
  `cancel_requested: true` with `newly_fired: false` means the turn is still
  winding down, not that a new cancellation was accepted.
- Cancellation is a **request, not a guarantee**. The final `outcome` is
  usually `cancelled`, but it is `complete` when the turn finished before it
  observed the token. For `cancelled`, `reply` is the partial reply the turn
  had produced and must not be treated as an answer.
- Cancelling an operation that already finished, and repeating a cancel, are
  idempotent no-ops. `cancel_requested` means **"the turn's cancellation token
  fired"**, whatever path fired it: this endpoint's cancel tool, the runtime
  API's cancel-active-turn input, or a session force-close. It is carried by the
  `running` and `done` payloads alike and is captured before the token is
  dropped at completion, so it is `false` only for an operation whose token
  never fired, and an `outcome: "cancelled"` never carries `false`.
- A cancellation request does **not** wake a status request the server is
  already holding: that request still returns at its own `poll_after_ms` window
  or when the operation finishes, so it may not show `cancel_requested` yet.
  Keep polling until `state` is `done`.
- An unknown, already-reaped (10 minutes after completion, or evicted past the
  16 retained results per session), empty, or other-endpoint `operation_id` is
  a tool error; the cross-endpoint wording is the same
  `unknown or expired operation_id` as a never-issued ID.
- Cancelling does **not** delete the xiaoO application session: once the
  operation reaches `done`, the same `session_id` accepts a new operation —
  unless that operation currently reports `turn_detached: true`, in which case
  the session stays closed to new operations until the detached turn finishes
  (see the wind-down backstop below).
- Every cancel that **actually fires the token** is logged server-side at `info`
  (`mcp operation cancel requested` with endpoint, `operation_id`, `session_id`
  and state), so a cancellation that ended a turn with side effects is
  traceable. A repeat, a cancel of an already-finished operation, and a cancel
  whose token had already been fired by another cancellation path do not fire
  the token again and are logged at `debug` (`mcp operation cancel was a
  no-op`); every one of them that targets a still-running operation still arms
  the wind-down backstop below, repeat included.
- The tool descriptions are deliberately terse; this section is the
  authoritative description of the cancel semantics.

What cancellation does and does not interrupt:

- An LLM stream in flight and a wait for subagents abort promptly.
- A tool batch that is already executing is **not** interrupted: it runs to
  completion and its results are discarded from the transcript. A `bash` call
  therefore runs until its own timeout (120 s by default, 600 s at most, and
  higher when `BASH_MAX_TIMEOUT_MS` raises the cap); `grep`, `webfetch` and
  `websearch` are bounded the same way. A batch that contains any
  non-parallel-safe tool runs **serially**, so its worst case is the sum of the
  calls in it, not the largest single call.
- An upstream MCP tool call in flight is abandoned, and the transport sends
  `notifications/cancelled` for it; the remote server may still finish side
  effects it had already started.
- Cancelling an operation whose turn has not started yet still resolves the
  runtime and persists the session before the loop observes the token, so
  `created` stays `true` and the session exists afterwards.
- **Wind-down backstop**: the daemon keeps the turn's task handle and, once
  the turn's cancellation token has fired — by this endpoint's cancel tool or by
  any other cancellation path, they all fire the same token — gives the turn a
  grace period to reach `done`. The grace is
  `clamp(worst-case uninterruptible tool timeout + 5 minutes, 15 minutes,
  60 minutes)` and is derived once per process from the builtin tool caps
  (`max_uninterruptible_tool_timeout_ms`), so raising
  `BASH_MAX_TIMEOUT_MS` / `GREP_MAX_TIMEOUT_MS` / `WEBFETCH_MAX_TIMEOUT_MS`
  (or a `*_DEFAULT_TIMEOUT_MS` above the cap) widens it instead of letting the
  backstop fire before a legitimate wind-down;
  the 60-minute hard ceiling keeps a misconfigured cap from making the backstop
  useless. That derived value is a **lower bound**: `lsp` and plugin tools have
  no global cap, and a serial batch sums its calls, so the backstop can still
  fire before a legitimately winding-down turn finishes (the daemon logs a
  `warn` when the ceiling clamps the grace). The grace is cached process-wide,
  so changing those environment variables while the daemon is running has no
  effect.
  If the turn still has not reached `done`, the daemon reports
  `outcome: "failed"` with an explanatory `error`, sets `turn_detached: true`
  and releases the busy marker, so a session can never stay busy forever.
  `turn_detached` is the explicit signal that the operation was released while
  its turn keeps running: the daemon does **not** abort the turn task — the
  runtime turn lives in the session actor and keeps winding down on
  the already-cancelled token. A later `chat` / `agent` on the same
  `session_id` is **rejected** with a tool error naming the detached
  `operation_id`s until that turn actually ends: the busy marker is released
  but the turn still occupies the session actor, and admitting a second turn
  would put two in-flight turns on one session (the actor queue takes at most
  16, and a turn queued behind a stuck one has no backstop of its own). The
  rejection therefore lasts exactly as long as the turn runs — the detached
  bookkeeping is dropped once that turn ends, and `turn_detached` flips to
  `false` in the same step, so the status tool is the authoritative signal for
  "the session accepts new operations again". A detached operation also keeps
  the `created` value it was registered with, because the turn may still
  persist the session after the backstop fired. The waiting side is detached
  (its result is discarded) rather than aborted, because that future also
  carries the backend lease, session persistence, session lifecycle hooks and
  memory ingest — cutting it at an arbitrary await point would leave
  half-applied state. While a detached turn is still running the daemon keeps
  the session out of idle hibernation, so the turn is never hibernated or
  force-closed underneath itself; the detached bookkeeping is per operation (a
  session may hold several at once) and is dropped once that turn actually
  ends. As a leak guard, an entry is also dropped — with a `warn` — once it
  outlives twice the grace ceiling (`DETACHED_TURN_MAX_LIFETIME`), because a
  turn that long is past any legitimate wind-down and must not keep its session
  from hibernating forever; the turn itself is still not aborted, and the
  session accepts new operations again from that point on (`turn_detached`
  flips to `false` there too).
- The backstop arms on the turn's cancellation token, whoever fires it: this
  endpoint's cancel tool, the runtime API's cancel-active-turn input, or a
  session force-close. Any cancel of a still-running operation therefore arms
  it, including a repeat and one whose token had already been fired by another
  path. Only an operation that already finished is out of scope — its token is
  dropped at completion.

Authorization: the endpoint bearer token grants poll **and** cancel over every
operation on that endpoint; there is no per-operation ownership. Treat the
token as full control over that endpoint's operations.

### Migrating from the synchronous `chat` tool

`chat` used to run the whole turn inside the call and return `reply` directly.
It now returns immediately with `state: "running"` and an `operation_id`, and
`reply` is only available from `chat_status` once `state` is `done`. This is a
breaking change for existing `/mcp/chatbot` clients; the MCP protocol version
and `serverInfo.version` are unchanged, so clients must be updated rather than
detecting the new shape at runtime:

- Read `session_id` and `operation_id` from the `chat` response instead of
  `reply` / `outcome` / `usage`.
- Wait at least `poll_after_ms`, then call `chat_status` until `state` is
  `done`; treat only `done.reply` as the complete answer.
- Do not send another `chat` for the same session while an operation is live;
  the server answers with a busy tool error naming the `operation_id` to poll
  and the cancel tool that stops it.
- Progress notifications (`notifications/progress`) are no longer emitted by
  `chat`; use `running.snapshot.last_text` for an interim root-agent snapshot.
- Turn failures are no longer returned as a `chat` tool error: they surface as
  `state: "done"` with `outcome: "failed"` and `error` from `chat_status`.

`chat_cancel` / `agent_cancel` are **additive**: existing clients keep working
without changes, and neither the MCP protocol version nor `serverInfo.version`
changes. The status tool descriptions were reworded in the same release so that
`reply` is only called complete for `outcome: "complete"` — see
[Cancelling an operation](#cancelling-an-operation).

The status tools' structured output gained fields in the same release:
`cancel_requested` on both `state: "running"` and `state: "done"`, plus
`turn_detached` on `state: "done"`. They are required properties of the
published `outputSchema`, so a client that validates `structuredContent`
against a cached copy of the old schema must allow unknown fields (or refresh
the schema) instead of rejecting the response.

### Other breaking changes in the same release

These affect `/mcp/agent` and operator tooling as well, and are **not** covered
by the `chat` migration above:

- **Failed operations no longer carry a partial `reply` on either endpoint.**
  `agent_status` used to answer `state: "done"` / `outcome: "failed"` with the
  latest root-agent turn text (`running.snapshot.last_text`) in `reply`; that
  text is only an intermediate snapshot of one model turn, so it is now dropped
  and `reply` is empty. Read `error` for the failure detail, and never treat a
  `failed` operation's `reply` as an answer
  (`apps/serverside/src/mcp_server.rs`).
- **`created` now reflects the session store on failure.** `chat` / `agent`
  answer with `created: true` and a `session_id` before the turn runs; when the
  turn fails before the session is persisted, the `done` status reports
  `created: false` so clients do not reuse a `session_id` that would come back
  as `unknown session_id`. A detached operation is the one exception: its turn
  is still running and may still persist the session, so `created` is left as
  registered — see [Cancelling an operation](#cancelling-an-operation).
- **Error-log block tag renamed.** Failed MCP operations write their block to the
  shared `error.log` with `source=mcp_operation`; it used to be
  `source=mcp_agent_operation`. Log queries, dashboards, and alerts that match
  the old tag must be updated (`apps/serverside/src/mcp_server.rs`).

A new agent session requires an absolute, existing, readable workspace. Later
calls may omit it; if supplied again, its canonical path must match the original
binding. Unknown IDs, IDs from the other endpoint, and workspace conflicts are
tool errors rather than implicit new sessions.

MCP sessions have two independent idle lifecycles:

- **Protocol session** (`session_keepalive_secs`, default 600, minimum
  300 or 0, no upper limit): the transport-layer session behind your
  `mcp-session-id`. When no message reaches it for that long, the daemon
  expires it and later requests with the old ID return 404 — per the
  Streamable HTTP spec, clients should re-initialize (opencode does this
  transparently). Any message resets the timer, including `chat_status` and
  `agent_status` polls and `chat_cancel` / `agent_cancel` calls.
- **Application session** (`idle_timeout_secs`, default 600, minimum 300
  or 0): the local runtime behind an xiaoO application session. After
  `idle_timeout_secs` with no active or queued turn, the daemon releases
  the local runtime and keeps the in-memory conversation record. A later
  call with the same ID rebuilds the local backend and continues the
  context. The record is process-local: restarting the daemon loses MCP
  application sessions.

The effective protocol keep-alive is
`max(session_keepalive_secs, idle_timeout_secs)`, so the protocol session
never expires before the runtime it serves (the daemon logs an INFO when
it raises the value). The 300-second floor on both knobs protects
in-flight requests whose LLM stays silent longer than the timeout.

Both knobs accept `0` as an explicit "no timeout" sentinel for unattended
long-lived integrations: `session_keepalive_secs = 0` means protocol
sessions never expire (no 404 path at all), `idle_timeout_secs = 0` means
idle local runtimes are never released. When `idle_timeout_secs = 0` and
the keep-alive is finite, the effective keep-alive is also raised to
no-expiry. Zero values trade unbounded resource growth (orphaned protocol
sessions from silently dropped connections, resident idle backends) for
convenience, and neither record survives a daemon restart; the daemon
warns at startup. MCP transport-session `DELETE` closes only the protocol
connection and does not delete the xiaoO application session.

The agent token grants the effective permissions of the Unix account running
the daemon. With unrestricted local isolation, full-agent tools can access
host paths outside the selected workspace; use OS isolation and protect this
token accordingly.
