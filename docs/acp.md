# ACP sessions

`xiaoo acp` is the xiaoO subcommand for Agent Client Protocol v1 over stdio.
By default it uses the current model from the user's xiaoO configuration and
supports text conversations. The launcher can enable client-side workspace tools.

## Start the agent

Install from the workspace with `cargo install --locked --path apps/endside`.
Launch `xiaoo acp` to use the model from `XIAOO_CONFIG` or, if unset,
`~/.config/xiaoo/config.toml` on Linux (`%APPDATA%\xiaoo\config.toml` on
Windows). This path is resolved by the same `xiaoo_shared::config` lookup
order as CLI/TUI/Daemon; a `XIAOO_CONFIG` path that does not exist reports
that the user model config is unavailable. ACP uses the active `[llm]` model
(or the first `[[llm.models]]` entry) as the `default` profile, and loads
credentials through the usual xiaoO secret store and environment. A missing
model or required credential is reported when opening or importing a session.
During a session, stdout carries only newline-delimited ACP JSON-RPC messages.

Use `xiaoo acp --config /path/to/acp.toml` for launcher settings such as
`[delegation]` and `[roles.<id>]`. With no model section, this file supplies
only ACP settings and the model comes from the user's configuration. To supply
models in the ACP file, include both `default_model` and `[models.<id>]`:

```toml
default_model = "work"

[models.work]
provider = "openai"
model = "your-model"
api_key_env = "XIAOO_MODEL_API_KEY"
# api_base = "https://your-provider.example/v1/chat/completions"
# context_window = 32768
```

Each model profile in the ACP file requires exactly one credential reference.
Use `api_key_env` for a process environment variable or `api_key_file` for an
absolute path to a trusted text file. The launcher controls the configuration,
provider endpoints, and credential references. Clients choose a configured
profile ID and never submit model credentials. These profiles default to a
32768-token context window without querying a model catalog.

With the user's configuration, ACP uses `[llm].context_window` when set and
xiaoO's usual context-window discovery and fallback otherwise. It reserves
`[llm].max_tokens` for output.

### Optional workload limits

| TOML field | Default | Applies to |
| --- | --- | --- |
| `models.<id>.max_tokens` | Omitted from the provider request where the protocol permits | Output per model request. Anthropic Messages requires a value and uses its existing default of 16384 tokens. |
| `roles.<id>.max_turns` | Unlimited | Model turns per prompt. |
| `limits.summary_llm_max_tokens` | Unlimited where the provider protocol permits | Output per compression summary request. |
| `limits.llm_attempt_timeout_ms`, `limits.llm_total_timeout_ms` | Unlimited | Each foreground non-streaming attempt and the full call including retries. Off-path compression summaries are streamed and retain their own deadlines. |
| `limits.history_max_events`, `limits.history_max_bytes` | Portable state budget when both are omitted | Limits on in-memory replay and imported history. The default evicts older events and uses the remaining portable state budget on export. |
| `limits.retry_count` | 3 | Additional attempts for transient foreground model errors, context recovery, invalid tool call repair and MCP initialization rate limiting. Set to 0 to disable these retries. |
| `delegation.question_timeout_ms`, `delegation.permission_timeout_ms` | Unlimited | Wait for a form answer or permission in `ask` mode. |
| `delegation.bash_timeout_ms`, `delegation.grep_timeout_ms` | Unlimited | Default and maximum execution time for Bash and Grep. An individual tool call can specify a shorter timeout. |
| `delegation.operation_timeout_ms` | Unlimited | Delegated metadata and search commands and file operations. Protocol callback and cancellation confirmation deadlines still apply. |

User models use xiaoO's standard request timeouts and retries. The ACP
summary output limit applies to both user and launcher models.

Explicit token, turn, timeout, and history limits must be positive.
Set `models.<id>.reserved_for_output` to adjust the local input estimate's output
reserve (2048 tokens by default). This reserve has no effect on the generation
limit sent to the provider. Opening a session or selecting a profile fails if its
context window and reserves leave no input history budget.

A provider output cap ends the prompt with `max_tokens`. ACP keeps the text,
reasoning, and usage received before the stop and discards tool calls from that response.
If a stream fails before any text or reasoning updates are published, it can
retry transparently. A failed stream with published output cannot be replayed
on the same prompt. The error reports how many UTF-8 bytes of text and reasoning
were published before delivery stopped.

For each MCP server, `initialize` and `list_tools` share an 8-second connection
deadline for liveness detection. This includes rate-limit retries and backoff,
so the deadline can expire before all configured retries run.

## Responsibility boundary

`xiaoo acp` provides the agent side of ACP. Each stdio connection has its own
process. Sessions live in that process's memory. When the selected profile
supports workspace tools, the agent delegates commands and file operations to
the client. When portable conversation state is available, the client stores
exports and supplies them for restoration.

The driving control plane owns execution environments, persistence, agent
process lifecycle, snapshots and branching, cleanup, and scheduling.

## ACP compatibility

Call `initialize` before session methods and proceed if the client supports the
returned `protocolVersion: 1`. Agent capabilities advertise the
`org.openeuler.xiaoo/acp` extension with version 1 and mode `controlled-text` or
`controlled-coding`.

`agentCapabilities._meta["org.openeuler.xiaoo/acp"].userModelConfig` is always
`true`, indicating support for loading the user's xiaoO model configuration.
Configuration and credential errors are reported when opening or importing a session.

| Method | Behavior |
| --- | --- |
| `session/new` | Requires an absolute `cwd`. Supply either an empty `mcpServers` array or approved Streamable HTTP entries. Use `_meta["org.openeuler.xiaoo/acp"].modelProfile` to select an initial profile. |
| `session/load` | Replays the history of an idle session on the same connection. Supply its current ID, the same logical `cwd`, and the same approved MCP bindings. |
| `session/set_config_option` | Set the `model` option to a configured profile ID while the session is idle. Subsequent turns keep the history and use the selected model. |
| `session/prompt` | Accepts text and resource links as context. Resource links contribute their name and URI as text. Agent text and reasoning deltas are sent through `session/update` before the final response. One prompt may be active per session. |
| `session/cancel` | Cancels the current prompt for the given session. A cancelled prompt finishes with `stopReason: "cancelled"`. |
| `session/close` | Cancels any active prompt and releases the session. If the close deadline expires, cleanup continues and new prompts are rejected during cleanup. End of stdin closes the connection and its sessions. |

If the provider restarts or replaces text already queued for delivery, the
prompt returns an error. Clients should discard the failed prompt's partial
updates.

Client-supplied system prompts, extra workspace roots, and loading an old ID
after process exit are unsupported.

### Streamable HTTP MCP

In controlled coding mode, the launcher can configure `[mcp_servers.<id>]`
with an HTTP(S) `url`, an explicit `tools` list, and an optional
`bearer_token_env`. Clients select a configured server by its name and URL
with `type: "http"` and empty `headers`. The launcher supplies the
authorization reference. Client headers and MCP metadata must be empty.
The agent validates every binding before connecting. It uses direct requests,
rejects redirects, and exposes only approved tools as `mcp__<id>__<tool>`.
A catalog is rejected if an approved tool's description or input schema
contains a credential known to the launcher.

Each imported session establishes its own approved connections. MCP operations
follow the turn's tool policy and the same permission mode as delegated tools.
An unconfirmed MCP call fences the session from further prompts and exports.
Session close and EOF attempt to release the connection. If remote release
cannot be confirmed, `session/close` returns an error and retires the local
session ID. The client coordinates external state needed for recovery
alongside the workspace snapshot.

Prompt responses carry `_meta["org.openeuler.xiaoo/usage"]` with `version: 1`,
`inputTokens`, `outputTokens` and `status`. Counts are the provider-reported
totals for the prompt, including reasoning in completion counts where the
provider includes it. `complete` indicates observed counts for completed
requests, `partial` indicates an incomplete observation and `unavailable`
uses null counts. When a prompt fails, usage is attached to the JSON-RPC
error as `error.data.usage`. Model failures also report `error.data.modelError`
with `timedOut` and, when available, `httpStatus` and a redacted `requestId`.

## Client workspace tools

Omit the `[delegation]` table or use `permission = "deny"` for text mode and
an empty tool registry. For coding mode, configure the launcher as follows.

```toml
[delegation]
permission = "ask"
exclusive_writer = true
```

`ask` sends `session/request_permission` before each workspace or MCP tool
call. The request includes the ACP tool kind and offers `allow_once` and
`reject_once`. In-memory tools run without a separate permission request.
Selecting `reject_once` ends the prompt with `stopReason: "cancelled"`.
The denied call is reported as failed without executing, and the idle export
keeps the completed calls from that prompt. An unanswered request fails the
call. With `preauthorized`, the client applies its own policy to the delegated
callbacks, as it does in ask mode.

| Tool | Required client capabilities |
| --- | --- |
| `bash`, `glob`, `grep` | `terminal` |
| `file_read` | `terminal` and `fs.readTextFile` |
| `file_write`, `file_edit` | `terminal`, `fs.readTextFile`, `fs.writeTextFile`, and launcher setting `exclusive_writer = true` |
| `todo_write` | Coding mode |
| `ask_user_question` | Coding mode with interactive elicitation enabled |

`_org.openeuler.xiaoo/tools/list` accepts `{ "sessionId": "..." }` and
returns the session's active tool names and sources as
`{ "tools": [{ "name": "...", "source": "builtin" }] }`.
Tool progress and todo plans use `session/update`. To add `ask_user_question`
to the session's tools, set `allow_interaction = true` in `[delegation]`,
advertise `clientCapabilities.elicitation.form`, and select
`interaction = interactive` through `session/set_config_option` while idle.
Questions use standard `elicitation/create` form requests tied to the tool
call. Use `question_timeout_ms` to set a deadline for an answer.
Secret questions stop before any tool announcement or form request. Declined
responses, timeouts, invalid answers and encoded results larger than 32 KiB
also end the prompt with `interaction_required`. Explicit session
cancellation returns `cancelled`.

The session's absolute `cwd` identifies a logical root in the client's Linux
workspace. The agent resolves paths lexically and rejects traversal above
that root. The client owns real-path and symlink validation, filesystem and
process isolation, per-command permissions, and terminal environment policy.
The agent does not inherit its own environment into client terminals.
Workspace calls fail if the corresponding client method is unavailable or
denied. Workspace and home-directory tool discovery are disabled.

Files use the client's UTF-8 text methods with a 1 MiB content limit. Terminal
callbacks run Bash and Linux filesystem utilities for commands, stat, directory
creation and search. Glob filtering uses GNU grep with PCRE support.
Content search uses ripgrep with a GNU grep fallback when ripgrep
is unavailable. Multiline searches and file-type filters require ripgrep.
Truncated terminal output makes a filesystem query or search fail. Bash
reports the client's combined stream in `stdout` and preserves the client
truncation flag.

Enable `exclusive_writer` only when the client can enforce exclusive writes
from validation through the file callback. The protocol supplies no atomic
overwrite or compare-and-swap operation. A lost write acknowledgement is
never retried automatically.

On cancellation the agent stops admitting operations for that prompt and
kills and releases an in-flight terminal. Terminal cleanup and outstanding
write confirmation have a five-second settlement budget. If the agent cannot
confirm cleanup or the result of a dispatched mutation, the prompt returns
`operation_result_unknown` and the session rejects further prompts. The
client must reconcile its workspace and release resources for the disconnected
session, including any terminal for which the create response was lost.

## Portable conversation state

The `state` object in `agentCapabilities._meta["org.openeuler.xiaoo/acp"]`
advertises the current format, write version, and `readVersions`. Save the
returned state as UTF-8 JSON under client control.

| Method | Parameters and result |
| --- | --- |
| `_org.openeuler.xiaoo/session/export` | Accepts `{ "sessionId": "..." }` and returns `{ "state": { ... } }` at a completed turn boundary. The session must be idle. |
| `_org.openeuler.xiaoo/session/import` | Accepts `{ "state": { ... }, "cwd": "/logical/root", "mcpServers": [] }`. Optional `modelProfile` selects a configured override. Returns a fresh `sessionId` and `configOptions`. The new session is ready for prompts. |
| `session/load` | Sends ordered `session/update` history before returning `configOptions`. It preserves the session ID. Historical tool events and plans are display data and trigger no callbacks or model requests. |

Version 1 uses `format: "xiaoo-acp-conversation"` and `version: 1`.

The launcher can configure `[roles.<id>]` with `system_prompt`,
`max_turns`, and `tools`, and selects `default_role` when any roles are
configured. Select an approved `roleProfile` in the ACP namespace in
`session/new` metadata or as a top-level import parameter. The role is
initialized from the current launcher configuration on each import.

For a single prompt, set `allowedTools` under
`_meta["org.openeuler.xiaoo/acp"]` to a subset of the session allowlist.
An empty list disables tools for that prompt. The tools-list extension
reports the effective tools, role and turn limit, and accepts the same
optional `allowedTools` parameter as an idle preview.

Use `session/set_config_option` to select the model profile or reasoning
level while the session is idle. Profiles can declare `reasoning_efforts`
and `default_reasoning`. The prompt reports the selected values in
`_meta["org.openeuler.xiaoo/turn"]`, or in `error.data.turn` for a failed
turn. Export records the active model profile. An imported session starts
with that profile's configured reasoning default.

Set `provider = "openai-responses"` on a model profile to use the Responses
endpoint. The same provider name is available in regular xiaoO model
configuration. Set the API base to the gateway's versioned base URL or its
full `/responses` URL.

The state capability lists readable and writable versions. Export uses version
2 when a Responses tool message has encrypted reasoning to replay. The
`responses` attachment is bounded by the same overall 2 MiB limit. Its items
are bound to retained assistant tool messages and the configured model, route
and credentials. Each entry authenticates the ordered reasoning items and
their tool-call positions. Import rejects an unsigned attachment or one that
cannot be used on the configured route. Version 1 remains readable.

| State field | Contents |
| --- | --- |
| `modelProfile` | xiaoO restores the saved profile or a configured override. Both IDs must be configured. With user configuration, `default` refers to the model loaded by the current xiaoO process. |
| `messages` | Model context in order. Each message has a `role` (`user`, `assistant`, or `tool`), `blocks`, and optional assistant `reasoning_content`. User and assistant messages support at most one `text` block. An assistant message may have multiple `tool_use` blocks. Each tool message carries one `tool_result` block. Tool blocks carry `call_id` and `tool_name`, plus `input` for calls or `output` and `is_error` for results. A tool result must match a preceding call. |
| `plan` | Current todo entries with `content`, `status` (`pending`, `in_progress`, or `completed`), and optional `id`. |
| `history` | Ordered display events of type `user`, `assistant`, `thought`, `tool_call`, `tool_status`, or `plan`. Display history survives model context compaction. |

Portable state import and export accept up to 2 MiB of JSON. When both history
limits are omitted, in-memory replay evicts the oldest events within that
budget. Export retains the newest history that fits after measuring the rest
of the serialized state. Eviction keeps tool calls and their updates paired.
If the rest of the state already exceeds the budget, export fails.

Setting either `limits.history_max_bytes` or `limits.history_max_events` uses
the configured limits for append and import. Export includes the retained
history and returns a size error if the full state exceeds 2 MiB. Current and
historical plans support up to 256 entries each. Unsupported versions and
unpaired calls are rejected.

Provider settings and credentials, workspace roots, runtime identities,
handles, permissions, and caches are excluded. Export, import, and history
replay reject content containing model credentials known to the agent process,
including credentials split across streamed history chunks. Treat all saved
state as sensitive conversation content.

To save a recoverable session, freeze workspace writes before export. Keep
the workspace frozen and send no new prompts from export until the matching
workspace snapshot is complete. Restore that snapshot into a distinct
workspace for each import and present the same logical `cwd` to the agent.
The agent compares logical roots after lexical normalization. The client maps
that logical root to each restored workspace. History paths
retain their original spelling. Each import starts with new runtime and todo
identities and uses the capabilities and permissions of its own connection.

If a cancelled or failed turn had no workspace side effects, export can still
return the previous completed boundary. If the turn changed the workspace or
its outcome is unknown, use the last saved state and its matching workspace
snapshot for a new import. See [Runtime checkpoints](runtime_checkpoint.md)
for the application-managed checkpoint APIs.

## Build identity

The release build supplies `XIAOO_RELEASE_VERSION` (SemVer) and
`XIAOO_BUILD_COMMIT` (the full Git SHA) together. `xiaoo --version`,
`xiaoo acp --version`, and `initialize.agentInfo.version` expose the same
version. The `--verbose` version output and the initialize response's
`_meta["org.openeuler.xiaoo/build"].commit` also expose the build commit.
Building without release inputs reports the workspace version and an
unknown commit.

The Rust ACP dependencies are distributed under Apache-2.0. See the
[third-party notice](../License/Third_Party_Open_Source_Software_Notice.md)
for the versions and copyright notices.
