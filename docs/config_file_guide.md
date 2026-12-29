# XiaoO Configuration File Guide

Configuration file location: `~/.config/xiaoo/config.toml`

This document focuses on shared configuration items plus local client runtime settings.

> ⚠️ **Unknown keys are silently ignored.** No TOML config struct uses serde's
> `deny_unknown_fields`, so a misspelled or stale key — and a valid key written
> in a section that does not support it — parses successfully and is then
> dropped without warning. Only the `.mcp.json` reader rejects unknown fields
> (`crates/mcp/src/json_config.rs`). `xiaoo-daemon config validate`
> reports `"valid": true` even for ignored keys, so a passing validate is **not**
> proof that a key is honored.

> **Mode-specific Configuration**:
> - CLI: [cli_config.md](./cli_config.md)
> - TUI: [tui_config.md](./tui_config.md)
> - Daemon: [daemon_config.md](./daemon_config.md)

---

## Common Configuration Items Overview

Configuration items covered in this guide:

| Configuration | Description | Details |
|--------|------|----------|
| `[llm]` | LLM provider configuration | [View Details](#llm---llm-provider-configuration) |
| `[subagent]` ⭐ | Predefined subagent roles (all modes) | [View Details](#subagent---predefined-subagent-roles-new) |
| `[skills]` | Skills configuration (dirs/allow_scripts/disabled/max-listing-description-chars) | [View Details](#skills---skills-configuration) |
| `[compact]` | Context compression strategy (all modes) | [View Details](#compact---context-compression-strategy) |
| `[trace]` | Tracing/Observability | [View Details](#trace---tracingobservability) |
| `[hooker]` | Hooker configuration | [View Details](#hooker---hooker-configuration) |
| `[operation_backend]` | CLI/TUI operation backend configuration | [View Details](#operation_backend---operation-backend-configuration) |
| `[vault]` | Encrypted secrets storage (all modes; read via `xiaoo_shared::llm_secrets`; `enabled` is informational) | [View Details](#vault---encrypted-secrets-storage) |
| `[mcp]` and `.mcp.json` | MCP client servers, including RAM-A Streamable HTTP | [View Details](#mcp---model-context-protocol-client-configuration) |
| `[tui]` | TUI-only keys: `agent_order`, `redact_secrets_display` | [View Details](#tui---tui-only-keys) |
| `[memory_automation]` | Opt-in RAM-A long-term memory recall and ingest | [View Details](#memory_automation---opt-in-long-term-memory) |

---

## [mcp] - Model Context Protocol Client Configuration

**Applicable to**: CLI ✅ | TUI ✅ | Daemon ✅

xiaoO can connect to stdio, legacy SSE, and Streamable HTTP MCP servers.
For RAM-A, use a standard `.mcp.json` file so the bearer token stays in an
environment variable:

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

MCP servers can also be declared directly in `config.toml` with the
`[[mcp.servers]]` array-of-tables form (`crates/mcp/src/config.rs`):

```toml
[[mcp.servers]]
name = "ram-a"
transport = "streamable_http"
url = "http://127.0.0.1:18081/mcp"
bearer_token_env = "RAM_A_XIAOO_TOKEN"
agent_id = "xiaoo"
timeout_ms = 30000
enabled = true

[mcp.servers.effect]
reads_filesystem = false
writes_filesystem = false
network_access = true
side_effects = false
```

The `effect` profile declares which effects the server's tools have
(`crates/mcp/src/config.rs`). It defaults to the **most
conservative** assumption — all four flags `true` — so batches containing those
tools are serialised. Relax it for known read-only servers to allow parallel
execution. A `.mcp.json` entry has no `effect` key.

MCP JSON lookup order is:

1. `--mcp-config <path>`
2. `XIAOO_MCP_CONFIG`
3. workspace `.mcp.json`
4. `~/.config/xiaoo/mcp.json`

The selected file must parse and validate. Unknown fields are rejected.
`bearer_token_env` stores only the environment variable name; never write the
token value into JSON. RAM-A's Streamable HTTP endpoint is `/mcp` and uses
protocol version `2025-11-25`. xiaoO owns transport headers such as `Origin`,
`Authorization`, `X-Agent-ID`, `mcp-session-id`, and `mcp-protocol-version`;
do not put them in `.mcp.json` `headers`.

## [memory_automation] - Opt-in Long-term Memory

**Applicable to**: CLI ✅ | TUI ✅ | Daemon ✅

Automatic long-term memory is off by default. Enable it only after an MCP
server named by `server` is configured and exposes RAM-A `memory_search` and
`memory_ingest` tools.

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

The values above are examples, not defaults. Field defaults
(`apps/shared/src/gateway/memory_automation.rs`): `enabled = false`,
`server = ""`, `recall_top_k = 5`, `recall_token_budget = 512`,
`context_messages = 0` (the example's `4` opts into recalled-memory context),
`queue_path = "memory-automation-queue.jsonl"`, `queue_capacity = 256`,
`max_retries = 5`, `retry_backoff_ms = 250`, `allowed_agent_roles = []`.

Before a turn, xiaoO appends bounded recalled memory as
`<untrusted_long_term_memory>` system context and does not rewrite the user's
original message. After a successful turn, xiaoO writes ingest work to a
durable JSONL queue and retries with backoff. RAM-A/MCP failures degrade memory
behavior but must not fail a normal completed reply.

The TUI `Mem OK` indicator means the RAM-A connection and recent operations
are healthy. It does not mean every role is enabled: a turn whose active role
is absent from `allowed_agent_roles` deliberately skips recall and ingest.

---

## [llm] - LLM Provider Configuration

The local CLI, TUI, user-configured ACP and daemon read the same `[llm]`
settings. ACP profiles supplied with `xiaoo acp --config` use a separate
configuration format.

| `[llm]` key | Local CLI | TUI | User ACP | Daemon |
|-------------|-----------|-----|----------|--------|
| `provider`, `model`, `api_key_env`, `api_base` | ✅ | ✅ | ✅ | ✅ |
| `max_tokens`, `context_window`, `reasoning_effort` | ✅ | ✅ | ✅ | ✅ |
| `models` (`[[llm.models]]` array) | ✅ | ✅ | ✅ | ✅ |
| `kvcache_enabled`, `kvcache_debug_enabled` | ✅ | ✅ | ✅ | ✅ |
| `profiles`, `active_profile` | ❌ | ❌ | ❌ | ✅ |
| `rate_limit` | ✅ | ✅ | ✅ | ✅ |

Both `provider` and `model` are required after model selection and CLI
overrides. Blank `api_base` values use the provider default. A configured
`api_key_env` must name a nonempty credential available from the environment
or secret store. Only an omitted credential reference permits lookup of the
provider's default variable. An explicit CLI `--api-key` takes precedence.
When changing provider or endpoint, the CLI drops custom headers and
requires an explicit key or matching configuration if the file names a key
variable. If the file has no selected provider, supplying `--provider`
counts as a provider change. Invalid field types prevent use of the model.

### Ordered Model Entries: `[[llm.models]]` (CLI ✅ | TUI ✅ | Daemon ✅)

The array form configures **multiple** model connections in file order.
The **first entry (index 0) is the active one** — "first-wins" — and the
remaining entries stay dormant in the config until switched to with the
TUI `/models` command (offline quick switch over the configured entries;
`/connect` remains the live browse-and-connect flow).

```toml
# ~/.config/xiaoo/config.toml

[[llm.models]]                          # ← the first entry is active
provider = "zai"
model = "glm-5"
api_key_env = "ZHIPU_API_KEY"           # keys still come from env / vault
api_base = "https://open.bigmodel.cn/api/paas/v4"   # optional, provider default when omitted

[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
api_key_env = "DEEPSEEK_API_KEY"

[[llm.models]]
provider = "openai-compatible"
model = "qwen3.7-plus"
api_base = "https://example.com/compatible-mode/v1"
api_key_env = "QWEN_API_KEY"

# Optional: custom gateway headers, attached to the MOST RECENT entry
# [llm.models.request_header]
# X-Gateway-Auth = "alpha"
```

Entry fields (`provider`, `model` required; `api_base`, `api_key_env`,
`request_header` / `request_header_env` optional — semantics identical to
the flat section, scoped to that entry). **Unknown keys are hard parse
errors**: an entry carries connection identity only, so a misplaced key
(e.g. `context_window`, which stays section-level) fails at load with an
"unknown field" error instead of being silently ignored.

**Mutual exclusion (hard error).** The array form cannot coexist with the
flat connection keys (`llm.provider`, `llm.model`, `llm.api_key_env`,
`llm.api_base`, `llm.request_header` / `llm.request_header_env`), nor with
a non-empty `llm.profiles` table or a declared, non-blank
`llm.active_profile` (rejected by all three frontends; an empty
`[llm.profiles]` table and a blank `active_profile` read as unset, the
same blank-after-trim rule as the flat keys).
Mixed configurations fail at startup / `config validate` with an error
naming the conflicting keys, never a silent precedence. Within an entry a
missing or blank `provider` / `model` — in any entry, not only the first —
is also a hard error at load, as is a `provider` name that does not
resolve to a known provider (dormant entries included — the typo fails
the whole config load instead of the first request through that entry),
as are structurally invalid entry header
tables (a non-OpenAI-compatible provider with custom headers, a reserved
or duplicate header name, `request_header` next to `request_header_env`).
A declared but empty `models = []` with no
form to fall back to is likewise a hard error (an empty array next to
usable flat keys, a non-empty `[llm.profiles]` table or a declared
`llm.active_profile` is a no-op).

**Section-level globals.** `max_tokens`, `reasoning_effort`,
`kvcache_*`, `context_window` and `[llm.rate_limit]` remain section-global
and apply to every entry; they do not switch with the entry.

**Behavioral details.**

- After load, entry 0's connection fields are normalized into the flat
  positions internally, so all downstream consumers (status bar, context
  probing, HTTP forwarding) behave exactly like the flat form.
- The TUI's `/connect` dialog persists through **match-or-insert** rules:
  an entry equivalent to the selection (provider case-insensitive, model
  exact — model ids are case-sensitive; `api_base` equal after
  default-resolution and trailing-slash normalization; `api_key_env`
  equal after default-env resolution) is **promoted to index 0
  untouched** (headers included),
  while a new selection is **inserted at index 0** — inheriting the
  previous entry-0 request headers only when the endpoint is unchanged.
  The remaining entries keep their relative order, and the file stays in
  pure array form. A flat-form config is converted to the array form the
  same way (same selection → one entry; switch → new entry 0 plus the
  flat history at 1) — unless the daemon-owned `llm.profiles` /
  `llm.active_profile` keys are present, in which case the flat form is
  kept (the daemon rejects the array next to profiles).
- API keys are still resolved by `api_key_env` name; the
  `llm_secrets.json` vault already stores multiple keys per env name, so
  no migration is needed. The first-run env auto-save covers every
  declared `api_key_env` (flat key, `[[llm.models]]` entries and
  `[llm.profiles.*]` profiles alike).
- TUI model switches preserve `context_window`, `[llm.rate_limit]`,
  `profiles` and `active_profile` in config.toml.
- **One-way migration, plan for downgrade.** The first `/connect` after
  upgrading converts a flat-form config.toml to the array form **in
  place**: the flat connection keys are removed and only `[[llm.models]]`
  is written. This is by design and not undone automatically — older
  xiaoo versions cannot read the array form (they ignore the unknown
  `models` key and then fail on the missing `[llm].provider`). If you
  may need to roll back to an older version, copy config.toml before the
  first `/connect`; to restore the flat form by hand, replace the
  `[[llm.models]]` entries with one `[llm]` block built from entry 0.

**Choosing between `models` and `profiles` (daemon).** Both express
multiple models. Use `[[llm.models]]` for the ordered, first-wins form
shared by all three frontends (and the TUI `/models` switch); keep
`[llm.profiles]` for named per-request selection via `llm.profile_id`.
Do not mix them. In the TUI, a config carrying `llm.profiles` /
`llm.active_profile` keeps its flat form across `/connect` rewrites (see
the behavioral details above).

### Native Model Profiles (Daemon only)

Only the daemon selects named profiles. A file shared with the TUI or
user ACP also needs a flat `provider` and `model`. Local CLI runs can supply
these through flags. A CLI run with `--attach` uses the daemon's model.

Use native profiles when more than one model is required. `active_profile`
selects the startup/default profile; disabled profiles remain in the file but
cannot be selected by a runtime.

```toml
[llm]
active_profile = "qwen"

[llm.profiles.qwen]
enabled = true
provider = "openai-compatible"
model = "qwen3.7-plus"
api_base = "https://example.com/compatible-mode/v1"
api_key_env = "QWEN_API_KEY"
context_window = 128000
max_tokens = 16384
reasoning_effort = "default"
kvcache_enabled = false
kvcache_debug_enabled = false

[llm.profiles.deepseek]
enabled = true
provider = "deepseek"
model = "deepseek-chat"
api_key_env = "DEEPSEEK_API_KEY"
```

`reasoning_effort` 是 Profile 的默认推理强度，默认值为 `default`。HTTP/daemon 客户端
省略单轮请求的 `reasoning_effort` 时使用此值；`default` 表示不发送推理参数、遵循模型
API 默认值，`off` 表示尽量显式关闭推理，`high`/`max` 逐级提高推理强度。显式传入
`default`、`off`、`high` 或 `max` 时只覆盖当前请求。

Profile IDs are the keys below `llm.profiles`. When profiles exist,
`active_profile` is required and must reference an enabled profile.
Daemon clients can select an enabled profile for a session by sending
`llm.profile_id` in the runtime open request. The resolved profile ID is stored
with the session, so subsequent turns keep using it until a client explicitly
selects another profile.

### Basic Configuration

```toml
[llm]
provider = "openrouter"              # Required: openai, anthropic, ollama, openrouter, deepseek, zai, minimax, kimi, minimax-coding-plan, kimi-coding-plan
model = "z-ai/glm-5"                 # Required: model name
api_key_env = "OPENROUTER_API_KEY"   # Recommended: read API key from environment variable
```

### Complete Configuration Items

```toml
[llm]
provider = "openrouter"              # Provider type (required)
model = "z-ai/glm-5"                 # Model name (required)
api_key_env = "OPENROUTER_API_KEY"   # API key environment variable (recommended)
api_base = "https://..."             # Custom API base URL (optional)
context_window = 128000              # Positive context window in tokens
max_tokens = 8192                    # Positive reply limit in tokens
reasoning_effort = "default"         # default, off, high, max
kvcache_enabled = false              # KV cache enabled (optional)
kvcache_debug_enabled = false        # KV cache debug (optional)
```

### Configuration Priority

Local CLI flags `--context-window`, `--max-tokens` and `--reasoning-effort`
override their respective file settings. Changing provider discards all
three file settings and the previous API base. The file's `max_tokens`
sets a generation budget for runtime turns. The `--max-tokens` flag enforces
a per-completion ceiling and requires adapter support. For Ollama, use the
file setting. The CLI checks `--context-window` against the detected model
limit when available.

The local CLI, TUI, user ACP and daemon share the following budget rules.

- `context_window` sets the total window. A value in the file takes
  precedence over discovery.
- `max_tokens` controls one agent reply. If omitted, xiaoO uses the model
  catalog's positive output limit when it fits. If the limit is unavailable
  or too large, xiaoO uses one tenth of the window, rounded down and bounded
  to leave space for system and input tokens. For a 1,048,576-token window
  this fallback allows 104,857 tokens. Set `max_tokens` for endpoints with
  a smaller limit that the catalog does not advertise.
- Setting both fields in the file skips budget discovery. An explicit
  reply limit must leave space for input after the system reserve.
- History planning reserves 2,048 tokens for the system prompt and the full
  effective `max_tokens` for the reply, whether configured or inferred.
  The remaining window is available for history (`hard_limit_ratio = 1.0`).
  For example, a 200,000-token window with a 65,536-token reply limit leaves
  132,416 tokens for history. Lower `max_tokens` to keep more history before
  compression.
- `[compact].summary_llm_max_tokens` controls the separate summary request.
  Launcher-supplied ACP profiles and limits retain their own settings.

When `context_window` is omitted, resolution uses the following order.

1. Dynamic model query, for **any** provider whose profile sets
   `supports_model_catalog` (`crates/llm-client/src/models/mod.rs`) —
   this covers `openai`, `anthropic`, `gemini`, `ollama`, `zai`/`zhipu`,
   `deepseek`, `openrouter`, and others; not just gemini/anthropic/ollama
2. Local fallback defaults

### Self-signed Gateways: `NODE_TLS_REJECT_UNAUTHORIZED`

An internal LLM gateway often presents a certificate the machine does not trust
(self-signed, or signed by a private CA that is not installed). Every TLS
handshake then fails while the client silently keeps its built-in model list —
the UI looks exactly like "nothing happened". Export the Node-style switch to
skip certificate verification:

```bash
export NODE_TLS_REJECT_UNAUTHORIZED=0   # daemon / CLI / TUI that talks to the gateway
```

- Read when a client is constructed. Only an explicit `0` (surrounding
  whitespace tolerated) disables verification; `1`, an empty value and "unset"
  all keep strict verification.
- It applies to every LLM client the process builds — the chat providers of all
  protocol families, the model catalogs and the OpenAI-compatible embedding
  provider — and to **every host those LLM clients talk to**, including public
  ones such as `openrouter.ai`. Other HTTP clients in the process (e.g. web
  fetch, daemon RPC, MCP transports) keep strict verification. Set it only in the
  environment that actually needs it, not globally in a shared container or CI
  profile.
- Implementation: `crates/llm-client/src/http.rs`.

### Pinning Outbound HTTP Back to HTTP/1.1: `XIAOO_LLM_FORCE_HTTP1`

The process negotiates HTTP/2 with upstreams that offer it over TLS (ALPN). A
small number of self-hosted AI gateways advertise h2 but implement its
streaming poorly — SSE turns that stall, truncate or never signal completion
over h2 while working fine over HTTP/1.1. When that happens, pin the affected
clients back to HTTP/1.1 with an environment variable instead of a rebuild:

```bash
export XIAOO_LLM_FORCE_HTTP1=1   # daemon / CLI / TUI that talks to the gateway
```

- Read when a client is constructed: set it before the process starts.
  Flipping it at runtime has no effect on clients already built.
- Judge: any value enables the pin **except** the empty string, `0` and
  lowercase `false` (case-sensitive, surrounding whitespace tolerated). There
  is no whitelist of "on" spellings — `off`, `no` and `False` count as
  **enabled**; to release the pin use one of the three opt-out values or unset
  the variable.
- Scope: every LLM client the process builds — the chat providers of all
  protocol families, the model catalogs, the OpenAI-compatible embedding
  provider — **and** the daemon's outbound MCP transports (streamable HTTP and
  the legacy HTTP+SSE transport), which stream SSE from MCP gateways of exactly
  the same failure class. Other outbound HTTP (web fetch, daemon RPC) is not
  covered and keeps protocol negotiation.
- Implementations: `crates/llm-client/src/http.rs` (LLM clients) and
  `crates/mcp/src/transport/mod.rs` (MCP transports). The judge is written
  twice on purpose — `mcp` must not depend on `llm-client` for three lines of
  env parsing; keep the two copies in sync.

### Streaming Read Deadlines and Retries

The streaming path has **no overall wall-clock budget**: liveness is enforced
only at the I/O boundary, so a slow-but-alive model can stream for as long as it
keeps producing bytes. What *is* bounded is how long the client waits without
progress. All three knobs are read once, at the first streaming call.

| Variable | Default | Covers |
|----------|---------|---------|
| `XIAOO_LLM_STREAM_FIRST_CHUNK_TIMEOUT_SECS` | `300` | Response head (connection/TLS included) and the first body chunk; each phase gets its own budget. Error-body reads use it too, but are capped at `60 s` (`min(first-chunk, 60 s)`). |
| `XIAOO_LLM_STREAM_IDLE_TIMEOUT_SECS` | `300` | Maximum gap between two body chunks once data is flowing. Any non-empty chunk — including an SSE ping comment — resets it. |
| `XIAOO_LLM_STREAM_MAX_RETRIES` | `3` | Transport retries after the initial attempt, i.e. 4 attempts in total. Capped at `10`; rate-limited attempts draw from a separate allowance of `5` (larger than the default `3`, smaller than the cap). |

```bash
# Slow prefill on a large context: give the first token more room.
export XIAOO_LLM_STREAM_FIRST_CHUNK_TIMEOUT_SECS=1800

# Fail fast instead of waiting out four 5-minute attempts.
export XIAOO_LLM_STREAM_MAX_RETRIES=0
```

- **Any value that parses to zero disables the configured deadline**
  (`..._TIMEOUT_SECS` only — `0`, `00`, `+0` all count). "Disabled" is not
  "unbounded": the streaming path has no overall budget, so each read keeps a
  safety ceiling — `3600 s` for the response head and body chunks — otherwise a
  half-open connection would pin a caller that has no cancellation path (a
  daemon turn, a cron job) forever. An unparsable value falls back to the
  default and logs a warning, so a typo neither silently disables liveness nor
  goes unnoticed.
- **Error-body reads are capped at `60 s` regardless of the knobs**: an error
  or protocol-mismatch payload is small, so raising the first-chunk knob for a
  slow prefill must not stretch it, and turning the knob *off* must not make it
  laxer than the default. The read is bounded by `min(first-chunk, 60 s)`.
- `XIAOO_LLM_STREAM_MAX_RETRIES` above `10` is clamped (and logged): streams
  have no overall budget, so an unbounded retry count would turn a stalled
  gateway into an endless loop. The ACP `[limits] retry_count` is clamped to
  the same `10` for the same reason — the clamp and its warning live in
  `run_stream_with_policy`.
- Read through a `LazyLock`: set them **before the first LLM call** — in
  practice before the process starts. The daemon must be restarted for a
  change to take effect.
- A timeout is a retryable error, so a chain that ends on a timeout surfaces as
  `LLM request failed after <n> attempts: <hint>; last error: timeout`. The
  hint **leads** the message: the TUI keeps only the first line and caps it at
  400 characters, so guidance appended after a long transport error would be
  truncated away. It is built from the evidence the failing read left behind —
  the phase that stalled and the deadline that actually bounded it, not the
  process-wide defaults — so a knob set to `0` is reported as off together with
  the ceiling that still applies to *that* phase, and a capped error body is
  reported as capped (raising the knob past `60 s` buys nothing). Only the knob
  that governs the stalled phase is named, so an error-body stall never points
  at the idle knob. It names the
  retry knob only when `XIAOO_LLM_STREAM_MAX_RETRIES` really governs the chain
  (the ACP `[limits] retry_count` path owns its own count), and it points at the
  error log only when a block was actually written. The evidence clauses render
  operator-supplied second counts, so a hint that would not survive the 400
  character cut falls back to the fixed-length generic one instead of losing
  its tail.
- A chain that stops **without** a retry — zero retries, or a caller that
  refuses to restart an append-only stream that already emitted output — keeps
  the raw error kind (`timeout`), because the ACP path and the wrapper's
  error-hook recovery gate both key on it. The hint then goes to the log
  instead of the message: `tracing` for the process log and a
  `source=llm_stream_timeout_hint` block in the shared error log the TUI
  already points at, so `XIAOO_LLM_STREAM_MAX_RETRIES=0` still leaves the
  knobs discoverable. The `source=llm_stream_timeout` block is still written
  either way.
- The failing phase (`response_head`, `first_body`, `stream_idle`,
  `error_body`), the attempt number, the request id (when the response head
  carried one), the effective deadline and the number of bytes already
  received are written to the shared error log as a `source=llm_stream_timeout`
  block — see [Shared Error Log](#shared-error-log).
- Because there is no overall budget, the worst case before a stream is
  abandoned is `attempts × (first-chunk + idle)`. With the defaults that is
  roughly 40 minutes; the CLI's own task deadline defaults to 43200 s (12 h,
  `apps/endside/src/cli/deadline.rs`) and therefore does not cut a stalled
  stream short — lower `--timeout` when a run must fail fast. Cron jobs carry
  their own timeout, and an interactive TUI/daemon turn has no such ceiling —
  use `Esc` to cancel, or lower `XIAOO_LLM_STREAM_MAX_RETRIES`.
- Every built-in streaming provider goes through these deadlines — the
  OpenAI-compatible, Anthropic, Gemini, Ollama **and** Responses providers all
  read their body chunks through `next_stream_chunk` and send their request
  head through `execute_stream_request`. Custom providers must enforce
  equivalent transport deadlines themselves.
- Non-streaming calls are unaffected: they keep their own fixed budgets
  (180 s per attempt, 360 s overall). The off-path compaction call is streamed
  like any other call, so these read deadlines apply to it as well; on top of
  them each of its two attempts is bounded by
  `[compact] summary_llm_attempt_timeout_secs`.
- Implementation: `crates/llm-client/src/request_policy.rs`.

### Shared Error Log

Several subsystems append structured blocks to one file, so a single failure
keeps all of its evidence together:

```bash
export XIAOO_ERROR_LOG=/var/log/xiaoo/error.log   # default: ~/.xiaoo/log/error.log
```

- Blocks are framed with a `source=<name>` banner so they can be grepped:
  `llm_stream_timeout` (streaming read deadline elapsed — carries the phase,
  the attempt number, the request id, the effective deadline and how many
  bytes had arrived), `llm_stream_timeout_hint` (the tuning hint for a chain
  that stopped without a retry, so the raw `timeout` error still leaves the
  knobs behind), `llm_stream_error` (the transport failed mid-stream —
  carries URL, status, headers and the reqwest cause chain), `mcp_operation`,
  and the TUI's own error entries.
- Created and kept at mode `0600`: blocks carry endpoints and request ids.
- Implementation: `crates/agent-types/src/common/error_log.rs`.

### Request Admission Gate

The local CLI, TUI, user ACP and daemon apply `[llm.rate_limit]` before
creating the model provider.

An in-process admission gate wraps every remote LLM endpoint, capping two
dimensions per `(api_base, api_key)` pair — requests to different keys never
share a budget, requests to the same key from the same process do:

| Key | Default | Meaning |
|-----|---------|---------|
| `max_concurrent` | `8` | Requests in flight at the same time (semaphore permits; a streaming response holds one permit for its whole duration) |
| `requests_per_minute` | `40` | Sustained request rate (continuously refilled token bucket) |

```toml
[llm.rate_limit]
max_concurrent = 8        # 0 disables the gate
requests_per_minute = 40  # 0 disables the gate
```

Behavior notes:

- **Scope is one process.** The daemon hosts every lane in one process, so all
  fan-out traffic shares the gate; separate processes (tool CLI) each carry
  their own low-volume gate. Multiple processes sharing one key have no
  cross-process coordination — residual overflow falls back to the 429 retry
  backoff.
- The gate counts **every attempt, including retries**, because each retry
  consumes gateway quota too.
- The token bucket's burst allowance equals `max_concurrent`, so at most
  `requests_per_minute + max_concurrent` requests are sent in any 60-second
  window. Keep that sum under your gateway's real quota — the defaults
  (40 + 8 = 48) target a 50 req/min + 10-concurrent gateway with margin.
- Omitting the whole section keeps the defaults **and** exempts local
  endpoints (Ollama) from gating — a local runtime has no quota. Providing
  the section, even empty, applies the gate to every endpoint including
  local ones.
- Implementation: `crates/llm-client/src/rate_limit.rs`.

### Provider Types

Supported providers (see `crates/llm-client/src/provider_registry.rs` for the
authoritative list, including aliases). Provider names are case-insensitive.

| Provider | Protocol family | Default base URL | Default API key env |
|----------|-----------------|------------------|---------------------|
| `openai` | OpenAI-compatible | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| `anthropic` (alias `claude`) | Anthropic | `https://api.anthropic.com/v1` | `ANTHROPIC_API_KEY` |
| `gemini` (alias `google`) | Gemini | `https://generativelanguage.googleapis.com` | `GEMINI_API_KEY` |
| `ollama` | Ollama | `http://localhost:11434` | — (not required) |
| `zai` (aliases `zhipu`, `bigmodel`, `z-ai`, `z.ai`, `zai-cn`, `zai-china`, `zai-global`, `glm-cn`) | Zhipu | `https://open.bigmodel.cn/api/paas/v4` | `ZHIPU_API_KEY` |
| `zai-coding-plan` (aliases `zhipu-coding-plan`, `zhipuai-coding-plan`) | OpenAI-compatible | `https://api.z.ai/api/coding/paas/v4` | `ZHIPU_API_KEY` |
| `deepseek` | OpenAI-compatible | `https://api.deepseek.com/v1` | `DEEPSEEK_API_KEY` |
| `openrouter` | OpenAI-compatible | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |
| `openai-compatible` | OpenAI-compatible | — (must set `api_base`) | `OPENAI_COMPATIBLE_API_KEY` |
| `groq` | OpenAI-compatible | `https://api.groq.com/openai/v1` | `GROQ_API_KEY` |
| `mistral` | OpenAI-compatible | `https://api.mistral.ai/v1` | `MISTRAL_API_KEY` |
| `together` | OpenAI-compatible | `https://api.together.xyz/v1` | `TOGETHER_API_KEY` |
| `xai` (alias `xai-grok`) | OpenAI-compatible | `https://api.x.ai/v1` | `XAI_API_KEY` |
| `minimax` (alias `minimax-openai`) | OpenAI-compatible | `https://api.minimaxi.com/v1` | `MINIMAX_API_KEY` |
| `minimax-anthropic` | Anthropic | `https://api.minimaxi.com/anthropic/v1` | `MINIMAX_API_KEY` |
| `minimax-coding-plan` (aliases `minimax-code-plan`, `minimax-token-plan`) | OpenAI-compatible | `https://api.minimax.io/v1` | `MINIMAX_API_KEY` |
| `kimi` (aliases `moonshot`, `moonshot-ai`) | OpenAI-compatible | `https://api.moonshot.cn/v1` | `MOONSHOT_API_KEY` |
| `kimi-coding-plan` (aliases `kimi-code-plan`, `kimi-code`, `kimi-for-coding`) | OpenAI-compatible | `https://api.kimi.com/coding/v1` | `KIMI_API_KEY` |
| `gitcode` | OpenAI-compatible | `https://api-ai.gitcode.com/v1` | `GITCODE_API_KEY` |
| `local` | OpenAI-compatible | `http://localhost:8080/v1` | — (not required) |
| `other` | OpenAI-compatible | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` |

> `local` is a convenience alias for OpenAI-compatible local model servers. If
> your local server expects `/v1/chat/completions`, set `api_base` to
> `http://localhost:<port>/v1` explicitly to skip URL fallback probing.

---

## [subagent] - Predefined Subagent Roles ⭐ NEW

**Applicable to**: CLI ✅ | TUI ✅ | Daemon ✅

Through predefined subagent roles, the main agent can delegate specific tasks to specialized child agents.

### Configuration Structure

```toml
[subagent.<role_id>]
description = "Role description (used to match user requests)"  # Required
prompt = "Predefined system prompt"              # Optional
max_turns = 5                                  # Optional: maximum turn count

# Tools configuration - two formats supported:

# Format 1: Section format (recommended for clarity)
[subagent.<role_id>.tools]
bash = true
file_read = true

# Format 2: Inline format (compact)
# tools = { "bash" = true, "file_read" = true }
```

> Tool keys must be real builtin tool names — `bash`, `file_read`, `file_write`,
> `file_edit`, `glob`, `grep`, `lsp`, `skill`, `todo_write`, `web_search`,
> `webfetch`, `spawn_subagent`, `join_subagent`, `ask_user_question`,
> `count_text_length`, `print_hello_world`, `send_file`. `file_read` is the real
> name (`crates/tool/src/impl/builtin/file_read/spec.rs`); `read`/`write`/`edit`
> are **not** tool names and are skipped with a runtime warning (see below).

> `[subagent.<role_id>.tools]` acts as a visibility mask with the same semantics
> as `[agent.<name>.tools]`: `false` removes the tool from the subagent lane's
> registry, `true` re-inserts it (bounded by the discovered set), unlisted tools
> stay visible. The mask is applied when the lane's tool registry is built
> (`apps/serverside/src/daemon_runtime.rs`;
> `apps/shared/src/gateway/hosted_runtime_resolver.rs`), so it scopes only the
> role's subagents — the main agent and the default exploration subagent (which
> keeps its hardcoded read-only allowlist) are unaffected.

### Configuration Example

```toml
# Code review specialist
[subagent.code_reviewer]
description = "Code review specialist - focuses on code quality and best practices"
prompt = """You are a code review specialist. Your task is to:
1. Review code for quality, readability, and maintainability
2. Identify potential bugs and security issues
3. Suggest improvements following best practices"""
max_turns = 5

[subagent.code_reviewer.tools]
bash = true
file_read = true
glob = true
grep = true

# Documentation specialist
# Example showing both format options for tools configuration:
[subagent.doc_writer]
description = "Documentation specialist"
max_turns = 3

# Option 1: Section format (shown above - no tools = uses global default)

# Option 2: Section format with explicit tools
# [subagent.doc_writer.tools]
# bash = true
# file_read = true
# file_write = true

# Option 3: Inline format
# [subagent.doc_writer]
# description = "Documentation specialist"
# max_turns = 3
# tools = { "bash" = true, "file_read" = true, "file_write" = true }
```

> **Note**: If `[subagent.<role_id>.tools]` is not configured, the subagent uses the base tool
> permissions (the main agent's visible set on the hosted path, otherwise the full discovered set).

### Working Mechanism

After configuration, the main agent receives in system prompt:

```
## Subagent Delegation Rules

When handling user requests, you MUST check if there is a suitable predefined subagent role available.
Available predefined subagent roles:
- "code_reviewer": Code review specialist - focuses on code quality and best practices
- "test_writer": Test writing specialist - creates comprehensive test cases
```

Main agent call example:
```json
{
  "tool": "spawn_subagent",
  "arguments": {
    "subagent_role_id": "code_reviewer",
    "description": "Review authentication module"
  }
}
```

### Important Notes

- `description` is required, used to match user request scenarios
- `prompt` is optional, if not set, dynamically generated prompt is used
- `max_turns` prevents subagent from infinite loops
- `tools` restricts permissions, following least privilege principle
- Subagent does not recursively delegate (avoid multi-level nesting)

---

## [skills] - Skills Configuration

**Applicable to**: CLI ✅ | TUI ✅ | Daemon ✅

```toml
[skills]
dirs = ["~/.xiaoo/skills", "/path/to/custom/skills"]  # Skills directory list (optional)
allow_scripts = true                                    # Allow script-type skills (optional)
disabled = ["legacy-review"]                           # Installed Skill IDs not loaded at runtime (optional)
max-listing-description-chars = 250                    # L1 listing description truncation cap, Unicode scalars (optional)
```

The file-configurable surface of `[skills]` is exactly these four keys —
`dirs`, `allow_scripts`, `disabled`, `max-listing-description-chars`
(`apps/shared/src/skills_support.rs`; the shared `SkillsSection` schema is
re-exported and parsed identically by the daemon, TUI, and CLI). Directory
assembly (workspace `.xiaoo/skills`, configured `dirs`, `~/.xiaoo/skills`,
`/usr/lib/.xiaoo/skills`) also goes through the single shared
`resolve_skills_config` entry, which deduplicates configured paths against
the default locations.

`max-listing-description-chars` (default `250`, Unicode scalar count) only
truncates the skill descriptions rendered into the system prompt's
*Available Skills* listing; management APIs, `skill list`, and `skill show`
always serve the full text via the spec accessors.

> ⚠️ **Known gap — security knobs are not file-configurable and are silently
> dropped.** `SkillsConfig` in the code also has `audit_enabled`,
> `prompt_injection_mode`, and `prompt_budget_ratio`
> (`crates/skill/src/types/config.rs`), but
> **no** file-config section maps to them: every construction site fills them
> from `SkillsConfig::default()` via `..SkillsConfig::default()`
> (`apps/serverside/src/daemon_config.rs`,
> `apps/endside/src/support/config.rs`,
> `apps/endside/src/cli/skills.rs`). Writing `audit_enabled = true` in
> `config.toml` therefore **passes `config validate` with `"valid": true` and is
> then silently discarded** — skill security auditing stays off, and
> `prompt_injection_mode` stays `Compact` with `prompt_budget_ratio = 0.01`. Do
> not treat these as working config knobs.

For detailed skills usage instructions, please refer to [skill_usage.md](./skill_usage.md).

---

## [compact] - Context Compression Strategy

**Applicable to**: CLI ✅ | TUI ✅ | User ACP ✅ | Daemon ✅

> **Note**: the `[compact]` section is **optional** in all four modes. When
> it is missing, a real `ContextManager` is constructed using built-in default
> thresholds (0.75 / 0.9). Compression is never silently disabled —
> omit the section to accept the defaults. In remote (daemon) mode the daemon
> builds the compression pipeline from its **own** `[compact]` section; the
> `[compact]` of the connecting TUI is not consulted, so tune the daemon's
> config file there.

Controls context management strategy for long conversations:

```toml
[compact]
auto_compact_ratio = 0.75            # Ratio that triggers automatic compression
blocking_ratio = 0.9                 # Ratio entering blocking stage
summary_max_tokens = 1024            # Token budget for summary
summary_preserve_tail = 4            # Recent messages to preserve after summary
summary_llm_max_tokens = 4096        # Summary LLM call max_tokens
summary_llm_attempt_timeout_secs = 600  # Per-attempt timeout for the streamed summary LLM call (2 attempts)
```

`summary_llm_attempt_timeout_secs`: when the context window fills up, the
auto-compact background call streams a structured summary from the model. The
call runs at most **two attempts, each bounded by this timeout** (default
`600`; worst case ≈ 2×timeout + ≤5s backoff, even when the upstream is
rate-limited); the streaming read deadlines above apply inside each attempt.
Valid range: greater than 0 and at most 86400 (24h) — values beyond that are
rejected as typos. This budget covers the whole attempt and starts before the
provider's read deadlines, so keep it above those deadlines: only then is a
stalled read attributed to its own deadline and logged as `llm_stream_timeout`.
Which knob to raise depends on which deadline fired:

- The turn fails with `compression error: ... summary LLM attempt timeout is
  Ns (2 attempts); increase [compact] summary_llm_attempt_timeout_secs`: the
  per-attempt budget ran out, so raise this value (e.g. `1200`).
- The turn fails with `compression error: ... llm error: summary model request
  timeout inside an attempt: a streaming read deadline may have fired; raise
  XIAOO_LLM_STREAM_FIRST_CHUNK_TIMEOUT_SECS / XIAOO_LLM_STREAM_IDLE_TIMEOUT_SECS
  ...`: a streaming read deadline fired inside an attempt, so raising this value
  alone cannot help — raise the env knobs it names instead.

With the default `600` a read that stalls for its full 300s deadline is still
reported by the read deadline, unless the response head already consumed its own
300s before the first chunk stalls; raise this value further (and keep it above
any `XIAOO_LLM_STREAM_*` override) when that case must be attributed as well.

---

## [trace] - Tracing/Observability

**Applicable to**: CLI ✅ | TUI ✅ | Daemon ✅

```toml
[trace]
storage_backend = "moirai-sqlite"    # Storage backend: noop, stdout, moirai-sqlite
db_path = "~/.xiaoo/traces.db"       # SQLite database path (for moirai-sqlite)
```

**storage_backend types**:
- `moirai-sqlite` - Store to SQLite database (the default; recommended for production)
- `noop` - No storage
- `stdout` - Output to standard output

The default backend is `moirai-sqlite` (`crates/trace/src/framework/config.rs`);
`noop` is **not** the default.

---

## [hooker] - Hooker Configuration

**Applicable to**: CLI ✅ | TUI ✅ | Daemon ✅

```toml
[hooker]
default = "all"                      # Default hooker mode: `all` or `none` only
enabled = []                         # Explicit hooker IDs to enable (optional)
disabled = []                        # Hooker IDs to disable (optional)
plugins = []                         # Plugin paths to load (optional)
policies = { }                       # Per-hooker policy values (optional)
max_prompt_chain_depth = 128         # Cross-turn send_prompt chain depth cap (optional, default 128)
```

`default` accepts **only `all` or `none`** (`all` is the default)
(`crates/agent-types/src/hook/config/boot_configs.rs`; the config schema
enum is `["all","none"]`, `apps/serverside/src/config_schema.rs`). Values
such as `agent_moss` are **rejected** by `config validate` with
``unknown variant `agent_moss` ``. The remaining keys come from the same struct
(`boot_configs.rs`); `max_prompt_chain_depth` defaults to 128
(`DEFAULT_MAX_PROMPT_CHAIN_DEPTH`, `boot_configs.rs`) and semantically
permits a chain of N turns total.

For detailed hooker configuration and plugin instructions, please refer to [plugins.md](./plugins.md).

---

## [tui] - TUI-only Keys

**Applicable to**: CLI ❌ | TUI ✅ | Daemon ❌

```toml
[tui]
agent_order = ["main", "plan"]       # Order in which agents are cycled (optional)
redact_secrets_display = false       # Redact secrets echoed by the assistant in the TUI display (default false)
```

Both keys are parsed only by the TUI
(`apps/endside/src/support/config.rs`). Of the two, only `agent_order`
is declared in the daemon's config schema
(`apps/serverside/src/config_schema.rs`); `redact_secrets_display` is
TUI-parse-only and does not appear in the schema. `redact_secrets_display`
defaults to `false`, meaning the local TUI renders the transcript as-is; set it
to `true` for shoulder-surf protection. It affects the display sink only — raw
secrets remain in history and snapshots regardless.

---

## [operation_backend] - Operation Backend Configuration

**Applicable to**: CLI ✅ | TUI ✅ | Daemon ❌

Daemon mode reads operation backend configuration from
`[server.operation_backend]`; see [Daemon Configuration](./daemon_config.md).

```toml
[operation_backend]
kind = "local"                       # Operation backend kind for local clients
options = { ... }                    # Backend-specific options
```

On macOS, the local backend can enable Seatbelt isolation:

```toml
[operation_backend]
kind = "local"

[operation_backend.options.isolation]
kind = "macos_seatbelt"
allow_network = false
```

For details, see [macOS Seatbelt Isolation](../crates/operation_backend/docs/seatbelt/README.md).

On Linux, the local backend can enable Bubblewrap isolation:

```toml
[operation_backend]
kind = "local"

[operation_backend.options.isolation]
kind = "linux_bubblewrap"
allow_network = false
```

For details, see [Linux Bubblewrap Isolation](../crates/operation_backend/docs/bubblewrap/README.md).

In the TUI, Bubblewrap Bash failures that resolve to an existing host path (or a
write target under an existing host parent directory) can prompt for a session
grant automatically, then retry the failed command after approval.

---

## [vault] - Encrypted Secrets Storage

**Applicable to**: CLI ✅ | TUI ✅ | Daemon ✅

The `[vault]` section controls local encrypted storage of API keys and tokens in
`llm_secrets.json` (sibling of `config.toml`), and all three modes read the
`use_sdf` key from it. The real API is
`xiaoo_shared::llm_secrets`: `save_llm_secret`
(`apps/shared/src/llm_secrets.rs`), `delete_llm_secret`, `auto_save_from_env`,
`init_llm_secrets`, `llm_secrets_path`, `get_llm_secret`,
`inject_llm_secrets_into_env`, and `inspect_secret_store`.
There is **no** `llm_secrets::init_on_demand_secret_provider` symbol.

```toml
[vault]
enabled = false  # Informational only — does NOT gate secret persistence (see note)
use_sdf = false  # false = per-instance key + AES-256-GCM; true = SDF 国密 (Kunpeng servers only)
```

| Field | Default | Description |
|-------|---------|-------------|
| `enabled` | `false` | **Informational only.** Reported by the daemon's vault status; not consulted when writing or reading secrets |
| `use_sdf` | `false` | Functional. Selects the per-instance random master key (`false`) or SDF 国密 (`true`, Kunpeng only) |

> ⚠️ **`enabled` is not a gate.** `llm_secrets.rs` never reads it — the only key
> it parses from `[vault]` is `use_sdf`
> (`apps/shared/src/llm_secrets.rs` value lookup and file read),
> consulted on every read/write path.
> The sole reader of `enabled` is daemon status reporting
> (`apps/serverside/src/vault_management.rs`). Secrets are written regardless:
> the TUI persists an API key unconditionally when one is entered
> (`apps/endside/src/services/provider.rs`). Setting `enabled = false`
> therefore does **not** prevent `llm_secrets.json` from being created.

> ⚠️ **Back up the master key file.** With `use_sdf = false`, secrets are encrypted
> under a random per-instance master key stored next to the store as
> `.llm_secrets.json.key` (mode 0600). If that file is lost, the encrypted store
> cannot be recovered — include it when backing up the config directory. This
> protects against offline decryption from a copy of the source code or the
> ciphertext alone; against a full user-directory compromise use SDF
> (`use_sdf = true`). Full design, file layout, and API reference:
> [vault_secrets_design.md](./vault_secrets_design.md).

---

## Configuration Loading Mechanism

### Unified Configuration Layer

CLI、TUI、Daemon 与 ACP 的用户模型配置共用 `xiaoo_shared::config` 这一套读取入口，
不再各自解析路径或维护默认值：

- `apps/shared/src/config.rs`：路径查找优先级、配置文件读取与原子写入。
- `apps/shared/src/config_defaults.rs`：配置默认值常量（超时、端口、输出 token 预算等），
  daemon 的 `config_schema` 与各入口引用同一份常量。
- `apps/shared/src/config_sections.rs`：多端共用的配置节 schema（`[compact]`、`[agent.*]`、
  `[subagent.*]`、`[agents]`、`[lsp]`、`[cron]`），以及统一的 agent id 解析与结构校验。
- `apps/shared/src/skills_support.rs`：`[skills]` 节 schema 与技能目录装配优先级。
- `apps/shared/src/mcp_support.rs`：`[mcp]` 与 `.mcp.json` 的合并入口。

ACP 自带的 `--config acp.toml` 是 launcher 专用格式（`[delegation]`、`[models.*]` 等），
不与应用 `config.toml` 混用；但 ACP 读取用户 `[llm]` 模型时同样走上面的统一路径查找与
统一配置节解析。

### File Path Priority

1. `--config <PATH>` command line argument（CLI、TUI、Daemon、ACP 用户模型）
2. `XIAOO_CONFIG` environment variable
3. 平台默认路径：Linux/macOS 为 `~/.config/xiaoo/config.toml`，Windows 为
   `%APPDATA%\xiaoo\config.toml`

统一规则：

- 空白（空字符串或纯空白）的 `--config` / `XIAOO_CONFIG` 视为未设置，继续向下回退。
- 非空白路径保持原样，不裁剪路径中的空格。
- 由 `--config` 或 `XIAOO_CONFIG` 指定的文件必须存在；缺失时 CLI、TUI、Daemon 均报错
  （`config file not found`），不会静默使用默认配置。
- 平台默认路径不存在时：CLI 仍可用纯命令行参数运行（空配置）；TUI 与 Daemon 报告配置文件
  缺失；ACP 报告用户模型配置不可用。
- Daemon 不再回退到当前目录的 `config.toml`：默认路径固定为平台配置目录。

### API Key Security Best Practices

**Recommended approach**:
- ✅ Use `api_key_env` to reference environment variables
- ✅ Set environment variables in shell configuration files

**Not recommended**:
- ❌ Write API keys directly in configuration files
- ❌ Commit configuration files to version control systems

```bash
# Set in ~/.bashrc or ~/.zshrc
export ANTHROPIC_API_KEY="sk-ant-..."
export OPENROUTER_API_KEY="sk-or-..."
export FEISHU_APP_SECRET="..."
export TELEGRAM_BOT_TOKEN="..."
```

---

## FAQ

### Q: Will CLI-configured subagents take effect?

**A**: ✅ Yes. `[subagent]` configuration applies to CLI, TUI, and Daemon modes.

### Q: Do I need to restart after configuration changes?

**A**:
- CLI: Reloads configuration on each run
- TUI: Need to restart TUI
- Daemon: Need to restart daemon process

### Q: How to check if current configuration is loaded correctly?

**A**:
- CLI: Use `--debug` parameter to view loading logs
- TUI: View provider/model information in status bar
- Daemon: Check configuration parsing information in startup logs

### Q: Can different modes use the same configuration file?

**A**: ✅ Yes. Configuration files are shared, and each mode reads configuration items it supports.

---

## Reference Links

### Common Configuration References
- This document: Common configuration items (llm, subagent, skills, etc.)
- [skill_usage.md](./skill_usage.md) - Detailed skills usage instructions
- [plugins.md](./plugins.md) - Hooker and plugin configuration

### Mode-specific Configuration
- **CLI**: [cli_config.md](./cli_config.md)
- **TUI**: [tui_config.md](./tui_config.md)
- **Daemon**: [daemon_config.md](./daemon_config.md)

### Quick Start
- [README.md](../README.md) - Quick Start and basic examples
