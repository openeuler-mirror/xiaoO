# Daemon Configuration Guide

> **Note**: This document focuses on Daemon-specific configuration items.
>
> For **common configuration items** (llm, subagent, skills, compact, trace, hooker, etc.), please refer to:
> - [Configuration File Guide](./config_file_guide.md) - Detailed common configuration
> - [CLI Configuration](./cli_config.md) - CLI basic usage
> - [TUI Configuration](./tui_config.md) - TUI-specific configuration

---

## Daemon Startup Parameters

Before starting the daemon, configuration and referenced credentials can be
validated without opening ports:

```bash
xiaoo-daemon config validate --config ~/.config/xiaoo/config.toml
```

校验覆盖所有已启用的 LLM Profile，并检查 Provider、模型、API Base、API Key
引用、数值范围和配置跨字段约束。命令始终向标准输出打印结构化 JSON（包含
`valid`、解析出的配置文件路径与 `errors` 列表）；配置无效时 `valid` 为
`false`，`errors` 包含字段路径和稳定错误码，同时进程返回非零状态。

The versioned visual-configuration schema is available without loading a
configuration file:

```bash
xiaoo-daemon config schema
```

Its section and field metadata is the authoritative contract for graphical
clients. It includes defaults, enum choices, secret references and whether a
change currently requires a daemon restart.

Provider metadata comes directly from the LLM Provider Registry:

```bash
xiaoo-daemon config providers
```

Inspect effective values, their source, Profile/key status, and command-line overrides without
starting network listeners:

```bash
xiaoo-daemon config inspect --config ~/.config/xiaoo/config.toml --no-dashboard
```

The JSON output is safe for management clients: literal tokens, secrets, API keys, authorization
headers, and arbitrary header values are redacted. Environment-variable names and key availability
are retained so clients can present actionable setup state without receiving secret values.

## Management capability negotiation

`GET /api/v1/capabilities` includes a versioned `management` object. Each domain declares whether
it is configurable, whether live runtime read/write or test operations are implemented, and the
exact supported action names. GUI clients must use these flags instead of assuming that every
Schema section already has an online management endpoint. Configuration-only domains remain
visible without presenting unsupported controls as working actions.

The JSON result groups aliases under canonical Provider names and includes the
protocol family, default API Base, suggested API Key environment variable,
whether a key is required, and model-catalog support.

| Parameter | Description | Default |
|-----------|-------------|---------|
| `--config <PATH>` | Path to configuration file. Lookup order is `--config` > `XIAOO_CONFIG` > platform default (`~/.config/xiaoo/config.toml`, or `%APPDATA%\xiaoo\config.toml` on Windows). The daemon no longer falls back to the current directory's `config.toml`. A path supplied by `--config` or `XIAOO_CONFIG` must exist. | Auto-detect |
| `--mcp-config <PATH>` | Path to an additional MCP server descriptor file | — |
| `--host <HOST>` | Bind address for the runtime API. A non-loopback address requires configured bearer auth (see below). | `127.0.0.1` |
| `--port <PORT>` | Listen port for the runtime API | `18080` |
| `--dashboard-host <HOST>` | Bind address for the read-only session/sandbox dashboard | `127.0.0.1` |
| `--dashboard-port <PORT>` | Listen port for the dashboard. If the port is already in use the daemon automatically tries the next one (28082, 28083, …) up to 100 attempts. | `28081` |
| `--no-dashboard` | Do not start the dashboard server at all | off |
| `--ready-stdio` | Print a readiness marker on stdout once listeners are bound | off |
| `--bearer-token-env <NAME>` | Environment-variable name holding the runtime-API bearer token | — |

The flags below are consumed only by the `config` subcommands; the daemon
server itself ignores them (`DaemonRunOptions` in
`apps/serverside/src/main.rs` holds only the flags above):

| Parameter | Description | Default |
|-----------|-------------|---------|
| `--profile <ID>` | Select the `[llm.profiles.<ID>]` profile to activate | — |
| `--agent <ID>` | Select the `[[agents.list]]` agent id | — |
| `--hooker <ID>` | Select the hooker policy set | — |
| `--server <NAME>` | Select the server/backend namespace | — |
| `--workspace <PATH>` | Workspace root for the daemon | — |
| `--manifest <PATH>` | Custom-tool manifest path | — |
| `--allow-effects` | Allow effectful custom tools (no-value switch; pass the flag alone) | off |
| `--environment <NAME>` | Secret-store environment for `set-secret`/`delete-secret` | — |

The bind defaults are confirmed by `--help` output: `Defaults: --host 127.0.0.1
--port 18080`, `--dashboard-host 127.0.0.1 --dashboard-port 28081`. The runtime
API therefore binds **loopback only** unless you explicitly pass a non-loopback
`--host`. The runtime API can execute shell commands and read/write arbitrary
files, so binding a non-loopback address **without** a configured bearer token
is refused at startup; configure `[http].bearer_token` or
`[http].bearer_token_env` (or `--bearer-token-env`) before exposing the daemon
to the network.

### `config` Subcommands

`xiaoo-daemon --help` lists the complete `config` command surface. All of them
accept `--config <PATH>`:

```text
xiaoo-daemon config validate [--config <path>]
xiaoo-daemon config schema
xiaoo-daemon config providers
xiaoo-daemon config inspect [--config <path>] [daemon overrides]
xiaoo-daemon config test-model --profile <id> [--config <path>]
xiaoo-daemon config models --profile <id> [--config <path>]
xiaoo-daemon config roles [--config <path>]
xiaoo-daemon config agents [--config <path>]
xiaoo-daemon config test-agent --agent <id> [--config <path>]
xiaoo-daemon config tools [--config <path>] [--mcp-config <path>]
xiaoo-daemon config custom-tools [--config <path>]
xiaoo-daemon config render-custom-tool < draft.json
xiaoo-daemon config test-custom-tool --manifest <path> [--allow-effects] [--config <path>] < input.json
xiaoo-daemon config skills [--config <path>]
xiaoo-daemon config hooks [--config <path>]
xiaoo-daemon config test-hook --hooker <id> [--config <path>]
xiaoo-daemon config mcp [--config <path>] [--mcp-config <path>]
xiaoo-daemon config mcp-server [--config <path>]
xiaoo-daemon config lsp [--config <path>]
xiaoo-daemon config install-lsp --server <id> [--config <path>]
xiaoo-daemon config test-lsp --server <id> [--workspace <path>] [--config <path>]
xiaoo-daemon config memory [--config <path>] [--mcp-config <path>]
xiaoo-daemon config memory-queue <status|retry-failed|clear-failed> [--config <path>]
xiaoo-daemon config compact [--config <path>]
xiaoo-daemon config backend [--config <path>]
xiaoo-daemon config channels [--config <path>]
xiaoo-daemon config http [--config <path>] [--host <host>] [--port <port>] [--no-dashboard]
xiaoo-daemon config trace [--config <path>]
xiaoo-daemon config vault [--config <path>]
xiaoo-daemon config set-secret --environment <name> [--config <path>] < secret
xiaoo-daemon config delete-secret --environment <name> [--config <path>]
xiaoo-daemon config cron [--config <path>]
xiaoo-daemon config render-cron < draft.json
xiaoo-daemon protocol schema
```

Source: the `config` command dispatch in `apps/serverside/src/main.rs`.

When the dashboard starts, the daemon prints and logs the resolved address, e.g.:

```
dashboard ready at http://127.0.0.1:28081
```

Open that URL in a browser to inspect every session and sandbox the daemon is currently tracking. The page auto-refreshes every 5 seconds.

---

## Daemon-specific Configuration Items

The following configuration items only take effect in Daemon mode:

### [channels] - Channel Integration

Channel integration allows Daemon to receive user requests through enterprise IM like Feishu, Telegram, etc.

Detailed deployment guides:
- Feishu integration: [feishu_deploy.md](./feishu_deploy.md)
- Telegram integration: [telegram_deploy.md](./telegram_deploy.md)

#### Feishu Configuration

```toml
[channels.feishu]
enabled = true
channel_instance_id = "ops-feishu"   # Optional, defaults to "feishu"
transport = "webhook"                # webhook (default) | websocket
app_id = "cli_..."
app_secret_env = "FEISHU_APP_SECRET"
verification_token = "your-token"    # Required for webhook mode; optional for websocket
base_url = "https://open.feishu.cn"  # Optional, default value
```

#### Telegram Configuration

```toml
[channels.telegram]
enabled = true
channel_instance_id = "ops-telegram" # Optional, defaults to "telegram"
transport = "webhook"               # webhook (default) | polling
bot_token_env = "TELEGRAM_BOT_TOKEN" # Required, Telegram Bot API token env var
webhook_secret_token = "your-token"  # Webhook only; must match X-Telegram-Bot-Api-Secret-Token
bot_username = "@xiaoO_bot"          # Optional, strips leading @bot or /cmd@bot invocations
base_url = "https://api.telegram.org" # Optional, default value
polling_timeout_secs = 50           # Polling only; Bot API getUpdates timeout
polling_limit = 100                 # Polling only; 1-100 updates per request
```

---

### [http] - HTTP API Configuration

#### Bearer Authentication

```toml
[http]
bearer_token_env = "XIAOO_HTTP_BEARER_TOKEN"
# bearer_token = "local-dev-token"   # Optional, use env var in production; do not set both
```

#### Browser Access (CORS)

The daemon answers browser callers with CORS headers only for **loopback
origins** (`http://localhost:<any port>`, any address of the IPv4 loopback
range 127.0.0.0/8 such as `http://127.0.0.1:<any port>`, and
`http(s)://[::1]:<any port>`) — the local web UI runs on a local origin and
calls the daemon API directly. Remote web pages get no CORS headers at all,
so the browser refuses to expose daemon responses to them, and
`Access-Control-Allow-Credentials` is never sent. When the daemon serves a
loopback address it also rejects requests whose `Host` header does not name
the listener, which blocks DNS-rebinding attacks. The same Host check covers
the MCP endpoints merged onto the API listener and the dashboard listener.

If you front the daemon with a web UI served from another origin, list it
explicitly:

```toml
[http]
allowed_origins = ["https://ui.example.com"]   # Optional; default: loopback origins only
```

> **Warning:** remote origins should be combined with
> `[http].bearer_token` / `bearer_token_env`, since exposing the daemon
> off-loopback already requires authentication.

#### Rate Limiting

```toml
[http.rate_limit]
enabled = true                      # Enable or disable rate limiting; default: true
requests_per_second = 2             # Default refill rate; default: 2 (≈120 req/min)
burst = 10                          # Max burst size; default: 10
```

> **Known gap — per-route rate-limit overrides are not implemented.** A
> `[http.rate_limit.routes.<key>]` table *deserializes*, but the value is never
> used: the `routes` / `RouteRateLimitOverride` fields and
> `RateLimitConfig::effective_limit` carry `#[allow(dead_code)]` and have no
> caller (`apps/serverside/src/httpserver/rate_limit.rs`).
> The router installs exactly **one global governor** for the whole app
> (`apps/serverside/src/httpserver/router.rs`).
>
> Configuring per-route quotas (for example widening `/api/v1/health` or
> narrowing the chat endpoint) therefore has **no effect** — there is no error,
> the keys are just ignored. The `config schema` endpoint still advertises
> `http.rate_limit.routes.*`, so this is a documented-but-unimplemented
> surface.

#### Dashboard

The dashboard is a read-only web UI served on its own port so it never
shares the runtime API's bearer auth. Open `http://<dashboard-host>:<dashboard-port>/`
in a browser to inspect every session, every sandbox (operation backend) and
the link between them. The page auto-refreshes every 5 seconds; no actions
are exposed.

```toml
[http.dashboard]
enabled = true                # Optional; default true. Set false to skip starting the dashboard server.
host = "127.0.0.1"            # Optional; default 127.0.0.1. Set 0.0.0.0 to expose externally.
port = 28081                  # Optional; default 28081. On conflict the daemon walks the next port up to 100 times.
```

CLI flags `--dashboard-host` and `--dashboard-port` take precedence over the
config-file values. The dashboard never requires a bearer token regardless of
the `[http]` auth configuration; bind to `127.0.0.1` (the default) or front it
with a reverse proxy if you need access control.

---

### [llm.rate_limit] - LLM Request Admission Gate (Daemon)

An in-process gate that caps outgoing LLM requests per `(api_base, api_key)`
pair **before** they leave the daemon, so orchestrator fan-out stays under the
gateway quota instead of triggering a 429 storm. This is distinct from
`[http.rate_limit]` above, which throttles **incoming** HTTP API callers.

```toml
[llm.rate_limit]
max_concurrent = 8        # In-flight requests per endpoint; 0 disables the gate
requests_per_minute = 40  # Sustained rate per endpoint; 0 disables the gate
```

| Key | Default | Meaning |
|-----|---------|---------|
| `max_concurrent` | `8` | Simultaneous in-flight requests (a streaming response holds one slot for its whole duration) |
| `requests_per_minute` | `40` | Sustained request rate (continuously refilled token bucket) |

- **Scope is one process, keyed by `(api_base, api_key)`.** The daemon hosts
  every lane in one process, so all fan-out shares the budget; other processes
  (the tool CLI) carry their own gate. Requests to different keys never share a
  budget.
- **Every attempt counts, including retries**, because each retry consumes
  gateway quota.
- Burst allowance equals `max_concurrent`, so at most
  `requests_per_minute + max_concurrent` requests are sent in any 60-second
  window (defaults `40 + 8 = 48`, sized for a 50 req/min + 10-concurrent
  gateway). Keep that sum under your gateway's real quota.
- **Omitting the section keeps the defaults but exempts local endpoints
  (Ollama)** — a local runtime has no quota. Providing the section, even empty,
  applies the gate to every endpoint including local ones.
- Admission queueing counts toward the per-call retry budget, so a saturated
  gate can surface as a request timeout even though the gateway never received
  the request; the daemon logs `llm rate-limit gate throttled a request` when
  this happens.
- Implementation: `crates/llm-client/src/rate_limit.rs`.

---

### [agents] - Multi-Agent Management

```toml
[agents]
default_agent_id = "main"             # Optional, default agent id

[[agents.list]]
id = "main"                           # Agent ID
default = true                        # Mark as default agent
profile_id = "fast"                   # Optional, [llm.profiles.<id>] to use
workspace = "/path/to/workspace"      # Optional, workspace directory
system_prompt = "You are..."          # Optional, override default system prompt

# profile_id must reference an existing profile
[llm]
active_profile = "fast"               # Required once any [llm.profiles.*] exists

[llm.profiles.fast]
provider = "openrouter"
model = "z-ai/glm-5"
```

**Workspace resolution per entry point.** At the protocol level the daemon
resolves a session's workspace at open time in this order:

1. The request-supplied `workspace` field — the highest-priority override
   (see `SessionOpenRequest.workspace`). MCP agent callers must always
   supply one; a *new* TUI remote session names the client cwd so remote
   tools operate where the user launched the TUI (matching local mode;
   requires the same-host / same-config guarantees enforced at `/remote`
   connect). Third-party callers take note: this field overrides any
   configured workspace below.
2. The existing session's bound root — once bound, a request naming a
   different workspace is rejected with a `BootstrapConflict` 409
   (`kind: "runtime_conflict"` in the body).
3. The daemon-side default: `workspace` on `[[agents.list]]` (explicit
   pin), else `<data_dir>/workspace/<agent_id>` (see `[paths]` below), else
   `~/.xiaoo/workspace/<agent_id>`.

The bundled TUI deliberately suppresses the client-cwd hint when
`[[agents.list]].workspace` pins the agent, so the pin holds for every
bundled entry point in practice — but that is client-side courtesy, not a
protocol guarantee. Unattended entry points (Telegram / channels / cron /
MCP chatbot) never supply a workspace, so they always resolve to the pin or
the daemon default. The same holds for sessions a hook's `create_session`
action opens daemon-side — no client cwd is involved. E2B-backed agents
ignore the client cwd for now (see `[server.operation_backend]` below).

> **There is no `model` field on `[[agents.list]]`.** `AgentConfig` has exactly
> `id`, `default`, `workspace`, `profile_id` and `system_prompt`
> (`apps/shared/src/config_sections.rs`, the shared schema used by both
> applications). To give an agent a model, point `profile_id` at an
> `[llm.profiles.<id>]` entry (the daemon validates the reference at load).
> Because the structs do not set `deny_unknown_fields`, a stray `model = "..."`
> key is **silently ignored** rather than reported.

Agent id resolution and structural validation come from the shared
`xiaoo_shared::config_sections::AgentsConfig` schema, so the daemon and TUI
apply the same id/default rules: ids must be non-empty `[A-Za-z0-9_-]` and
unique, an explicit `default_agent_id` is trimmed and must name a listed
agent (a blank value is treated as unset), and at most one entry may set
`default = true`. The daemon additionally validates each `profile_id` against
`[llm.profiles]` at load, which the TUI does not. The TUI only lowercases ids
for local display/routing.

---

### [paths] - Data Storage Paths

```toml
[paths]
data_dir = "~/.xiaoo"                # Optional, root directory for data storage
```

`data_dir` relocates xiaoo's data (history, session records, caches). The
derived `<data_dir>/workspace/<agent_id>` directory is the **default
workspace for unattended entry points** (Telegram / channels / cron / MCP
chatbot), not a pin: interactive TUI remote sessions launched without an
explicit `[[agents.list]].workspace` follow the **client's current
directory** instead, so remote tools operate where the user is. Sessions
and other data still live under `data_dir` regardless of where a session's
workspace points.

---

### [server.operation_backend] - Daemon Operation Backend

The daemon reads operation backend configuration only from the `server`
namespace. Top-level `[operation_backend]` is reserved for CLI/TUI-side
configuration and is ignored by the daemon.

For E2B-backed agents, an open request's `workspace` field is the sandbox
bootstrap snapshot source packed into the newly created sandbox. TUI remote
sessions deliberately leave it unset for now — the sandbox boots with an
empty `workspace/` directory plus skills — so the client cwd is never
silently uploaded into a sandbox.

```toml
[server.operation_backend]
kind = "e2b"

[server.operation_backend.options]
api_key_env = "E2B_API_KEY"          # Or api_key = "..."
template_id = "base"
timeout_secs = 3600
secure = true
workspace_root = "/home/user/workspace"
home_dir = "/home/user"
temp_root = "/tmp"
default_shell = "/bin/sh"
```

For a self-hosted E2B deployment, configure both the control-plane API URL and
the sandbox domain. `domain` is a hostname and must not include a URL scheme or
path.

```toml
[server.operation_backend]
kind = "e2b"

[server.operation_backend.options]
api_key_env = "E2B_API_KEY"
api_base = "https://api.e2b.example.com"
domain = "e2b.example.com"
template_id = "base"
timeout_secs = 3600
secure = true
```

The connection settings use the following precedence:

- Control-plane API: `api_base` (also accepts `api_url`) → `E2B_API_URL` →
  `https://api.<domain>`.
- Sandbox domain: `domain` → `E2B_DOMAIN` → `e2b.app`.

For example, the equivalent environment-based configuration is:

```bash
export E2B_API_KEY="<self-hosted-api-key>"
export E2B_API_URL="https://api.e2b.example.com"
export E2B_DOMAIN="e2b.example.com"
```

The daemon process must inherit these environment variables. A shell export
does not change the environment of an already-running daemon.

Live E2B sandbox limits are shared by all xiaoO processes running as the same
Unix user. Configure the per-provider-key limit in the separate global sandbox
configuration file. If the file or field is absent, xiaoO defaults to 20 live
sandboxes per key. Paused runtimes and provider checkpoint templates do not
count toward this limit.

```toml
# ~/.config/xiaoo/sandbox.toml
max_sandbox_cnt = 20
```

The current daemon does not read `[server.resource_limits]`; that older section
must not be used for sandbox limits. Runtime processes coordinate confirmed and
in-progress sandbox counts through `~/.xiaoo/sandbox_counts.json` and record
backend ownership/activity in `~/.xiaoo/backend_registry.json`. Provider API
keys are stored only as derived identifiers in these shared files, not as
plaintext.

Use the local backend in daemon mode by setting `kind = "local"` under the same
`[server.operation_backend]` namespace.

```toml
[server.operation_backend]
kind = "local"

[server.operation_backend.options.isolation]
kind = "linux_bubblewrap"
allow_network = false
```

---

### [cron] - Scheduled Jobs

The daemon parses `[cron]` using the shared schema
(`apps/shared/src/config_sections.rs`, re-exported as `CronSectionRaw`) and runs
jobs described by `jobs.toml` in the jobs directory.

```toml
[cron]
jobs_dir = "~/.config/xiaoo/cron"   # Optional; default <platform config root>/cron
max_concurrent_jobs = 3             # Optional; default 3
default_timeout_secs = 3600         # Optional; default 3600
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `jobs_dir` | string | platform config root `cron/` (Linux/macOS `~/.config/xiaoo/cron`, Windows `%APPDATA%\xiaoo\cron`) | Directory holding the cron job definitions |
| `max_concurrent_jobs` | integer | `3` | Maximum jobs running at the same time |
| `default_timeout_secs` | integer | `3600` | Per-job timeout applied when a job sets none |

Defaults: `apps/shared/src/config_defaults.rs`. Individual jobs are
declared in `jobs.toml` as top-level `[[job]]` entries with the fields `name`,
`description`, `cron`, `prompt`, `agent_role`, `timeout_secs`, `enabled`,
`max_retries`, `retry_delay_secs` (`CronJobsFileRaw` /
`CronJobRaw`, `apps/serverside/src/daemon_config.rs`). Inspect the
effective schedule with `xiaoo-daemon config cron`.

### [mcp_server] - Daemon-served MCP Endpoints

The daemon can expose its own MCP endpoint to external clients. This is
**separate** from `[mcp]`, which configures outbound MCP servers the agent calls.

```toml
[mcp_server]
enabled = false                     # Optional; default false
idle_timeout_secs = 600             # Optional; default 600; 0 = no timeout
session_keepalive_secs = 600        # Optional; default 600; 0 = no timeout
reaper_interval_secs = 30           # Optional; default 30
allowed_origins = []                # Optional CORS allow-list

[mcp_server.chatbot]
bearer_token_env = "XIAOO_MCP_CHATBOT_TOKEN"
workspace = "~/.xiaoo/mcp-chatbot-workspace"

[mcp_server.agent]
bearer_token_env = "XIAOO_MCP_AGENT_TOKEN"
agent_role = "code-reviewer"        # Optional fixed role; MCP clients cannot override
```

| Field | Type | Description |
|-------|------|-------------|
| `enabled` | boolean | Serve the MCP endpoint (default `false`) |
| `idle_timeout_secs` | integer | Application-layer idle runtime timeout in seconds; default 600, minimum 300 or 0 (no timeout, WARN) |
| `session_keepalive_secs` | integer | MCP protocol session idle timeout in seconds; default 600, minimum 300 or 0 (no timeout, WARN); no upper limit |
| `reaper_interval_secs` | integer | Interval for reaping idle sessions |
| `allowed_origins` | string array | Allowed CORS origins |
| `chatbot.bearer_token_env` | secret env | Bearer token for the chatbot surface |
| `chatbot.workspace` | path | Workspace for chatbot sessions |
| `agent.bearer_token_env` | secret env | Bearer token for the agent surface |
| `agent.agent_role` | string | Fixed `[agent.<role_id>]` preset for `/mcp/agent` sessions |

The two timeouts govern different lifecycles with different activity
signals. `idle_timeout_secs` reaps the **local runtime** (backend process)
after a turn ends with no follow-up; a later call rebuilds the backend
transparently and the application session record survives the reaping.
`session_keepalive_secs` expires the **MCP protocol session** after that
long without any message; the next request carrying the old
`mcp-session-id` gets a 404 and a spec-compliant client re-initializes
automatically.

The daemon keeps protocol lifetime >= application lifetime: the effective
keep-alive is `max(session_keepalive_secs, idle_timeout_secs)` (raised with
an INFO log when needed), so the protocol session never dies before the
runtime it serves. The 300-second floor on both knobs protects in-flight
requests whose LLM stays silent longer than the keep-alive (no progress
notifications to reset the timer). Neither knob has an upper bound, so
explicit values above 604800 are valid on either side of the alignment
rule.

Both knobs accept `0` as an explicit "no timeout" sentinel. With
`session_keepalive_secs = 0` protocol sessions never expire (client-held
`mcp-session-id` values stay valid); with `idle_timeout_secs = 0` idle
local runtimes are never released. When `idle_timeout_secs = 0` and the
keep-alive is finite, the effective keep-alive is also raised to
no-expiry (WARN). Zero trades unbounded resource growth for convenience:
orphaned protocol sessions from silently dropped connections (HTTP/2
`RST_STREAM`, proxy timeouts) and idle resident backends accumulate, and
both records are still lost on daemon restart. The daemon logs a WARN at
startup for every zero value.

Sources: `apps/serverside/src/daemon_config.rs` (`McpServerConfig`,
`McpChatbotConfig`, `McpAgentConfig`). Note that `agent_role` references an
**`[agent.<role_id>]`** entry and
cannot be overridden per MCP request
(`apps/serverside/src/daemon_config.rs`).

### [mcp] - Outbound MCP Servers

Configures MCP servers the agent can call. The daemon parses it at
`apps/serverside/src/daemon_config.rs`.

```toml
[[mcp.servers]]
name = "filesystem"
transport = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
enabled = true
```

Server entries accept `name`, `transport`, `command`, `args`, `env`, `url`,
`bearer_token_env`, `agent_id`, `headers`, `enabled`, `timeout_ms` and `effect`
(`config schema` → `mcp.servers[]`). Inspect resolved servers with
`xiaoo-daemon config mcp`.

### [lsp] - LSP Configuration (Daemon)

The daemon **does** parse `[lsp]` (`apps/serverside/src/daemon_config.rs`)
and wires it into its runtime (`apps/serverside/src/daemon_runtime.rs`,
`apps/serverside/src/daemon_config.rs`), so LSP is not TUI-only.

```toml
[lsp]
enabled = false                     # Optional; default false
disabled_servers = []

[[lsp.extra_servers]]
id = "lua-language-server"
extensions = ["lua"]                # BARE extensions — not globs
command = "lua-language-server"
args = []
root_markers = [".luarc.json"]
language_id = "lua"
```

As in the TUI, `enabled` defaults to **`false`** and `extensions` entries are
matched exactly against the file extension — a glob such as `"*.lua"` never
matches (`crates/lsp/src/manager.rs`). Manage it with
`xiaoo-daemon config lsp`, `config install-lsp --server <id>` and
`config test-lsp --server <id>`.

### [trace] - Tracing

```toml
[trace]
storage_backend = "moirai-sqlite"   # moirai-sqlite (default) | stdout | noop
db_path = "~/.xiaoo/traces.db"
```

`storage_backend` is an enum of `moirai-sqlite`, `stdout`, `noop`, and the
default backend is `moirai-sqlite` (`crates/trace/src/framework/config.rs`;
enum values in `config schema` → `trace.storage_backend`). The section is
parsed at `apps/serverside/src/daemon_config.rs`.

---

> **Note**: Common configuration items (llm, subagent, trace, compact, etc.) are shown in the "Complete Daemon Configuration Example" below. For detailed descriptions, please refer to [Configuration File Guide](./config_file_guide.md).

## Model request headers

For OpenAI-compatible profiles, choose a single table per profile.
For example, to read a task identifier from the daemon process environment:

```toml
[llm.profiles.main.request_header_env]
x-engine-task-id = "ENGINE_TASK_ID"
```

Use `[llm.profiles.main.request_header]` for literal values stored in the config
file. Profiles configure their headers independently. A daemon configured without
profiles uses `[llm.request_header_env]` or `[llm.request_header]`. See the
[CLI configuration guide](./cli_config.md#model-request-headers) for the shared
validation rules.

## Ordered model entries: `[[llm.models]]` (Daemon ✅)

Besides the named `[llm.profiles]` mechanism, the daemon supports the
cross-frontend ordered array form: **the first entry is the active model**
(first-wins), the remaining entries stay dormant until the TUI's `/models`
switch promotes one of them. Both forms express multiple models — pick one:

- `[[llm.models]]` — ordered, first-wins, shared by CLI / TUI / Daemon,
  switchable in the TUI via the `/models` entry switch;
- `[llm.profiles.*]` — named, selected via `llm.active_profile` or
  `[[agents.list]].profile_id`, per-request selectable over the HTTP API.

```toml
[[llm.models]]
provider = "zai"
model = "glm-5"
api_base = "https://open.bigmodel.cn/api/paas/v4"   # optional, provider default when omitted
api_key_env = "ZHIPU_API_KEY"

[[llm.models]]
provider = "deepseek"
model = "deepseek-chat"
api_key_env = "DEEPSEEK_API_KEY"
```

`config validate` / `config inspect` cover every entry (`llm.models[0]`,
`llm.models[1]`, …) with the same rules as profiles (model set, api base
resolvable, api key available). A dormant entry's header tables are
validated structurally, mirroring the load-time rule — an
env-referenced header value may legitimately be unset until the entry
becomes active — an unknown `provider` name, in any
entry (dormant ones included), is rejected by the shared load-time rule
and surfaces as a config-load error. Entry-level header tables
(`[llm.models.request_header]`) attach to the most recent entry. Entries
accept exactly `provider` / `model` (required) and `api_base` /
`api_key_env` / `request_header` / `request_header_env` (optional) — any
other key inside an entry is a hard parse error.

**Hard errors** — the array form is mutually exclusive with
`llm.profiles` / `llm.active_profile` and with the flat connection keys
(`llm.provider`, `llm.model`, `llm.api_key_env`, `llm.api_base`,
`llm.request_header` / `llm.request_header_env`); a mixed config aborts at
startup. `config test-model --profile <id>` does not apply to the array form
(a per-entry switch flag may be added later); agents pinning a `profile_id`
keep the existing explicit error since no profiles exist in this form.

## Complete Daemon Configuration Example

Here is a complete example containing both common configuration and Daemon-specific configuration:

```toml
# Common configuration (applies to CLI/TUI/Daemon)
[llm]
provider = "openrouter"              # openai, anthropic, gemini, ollama, openrouter, deepseek, zai, groq, mistral, together, xai, minimax, kimi, gitcode, local, ... (see config_file_guide.md)
model = "z-ai/glm-5"
api_key_env = "OPENROUTER_API_KEY"
max_tokens = 128000
# Note: the daemon's top-level [llm] does NOT read reasoning_effort; set it per
# profile in [llm.profiles.*] or pass it per-turn via the HTTP API
# `reasoning_effort` field in RuntimeTurnRequest. Accepted values are
# "default", "off", "high", and "max"; the default is "default".
# `active_profile` is REQUIRED as soon as any [llm.profiles.*] entry exists.
active_profile = "main"

# Named LLM profile referenced by [[agents.list]].profile_id below.
[llm.profiles.main]
provider = "openrouter"
model = "z-ai/glm-5"
api_key_env = "OPENROUTER_API_KEY"
reasoning_effort = "default"

# Daemon-only LLM request admission gate (per api_base + api_key).
# Omit the whole section to keep the defaults while exempting local endpoints.
[llm.rate_limit]
max_concurrent = 8                   # 0 disables the gate
requests_per_minute = 40             # 0 disables the gate

# Predefined subagent roles (common configuration)
# Note: Tools configuration supports two formats. See config_file_guide.md for details.
[subagent.code_reviewer]
description = "Code review specialist"
prompt = "You are a code review specialist."
max_turns = 5

[subagent.code_reviewer.tools]
bash = true
file_read = true
glob = true
grep = true

# Context compression (common configuration; all modes honor [compact]).
# This section is OPTIONAL: omit it to use the built-in defaults
# (auto_compact=0.75 / blocking=0.9). Compression is never
# silently disabled — a missing section yields a real ContextManager.
# summary_llm_attempt_timeout_secs bounds each of the two streamed summary-LLM
# attempts (default 600; must be > 0 and <= 86400) — raise it for slow
# models/gateways, and keep it above the streaming read deadlines.
[compact]
auto_compact_ratio = 0.75
# summary_llm_attempt_timeout_secs = 600

# Tracing (common configuration)
[trace]
storage_backend = "moirai-sqlite"
db_path = "~/.xiaoo/traces.db"

# Skills (common configuration)
[skills]
dirs = ["~/.xiaoo/skills"]

# Hooker (common configuration). `default` accepts only "all" (the default) or "none".
[hooker]
default = "all"

# Encrypted secrets storage (common configuration; read via xiaoo_shared::llm_secrets)
[vault]
enabled = false
use_sdf = false

# Daemon-specific configuration
[agents]
default_agent_id = "main"

[[agents.list]]
id = "main"
default = true
# NOTE: there is no `model` key here — point at an [llm.profiles.<id>] instead.
profile_id = "main"

# HTTP API configuration (Daemon-specific)
[http]
bearer_token_env = "XIAOO_HTTP_BEARER_TOKEN"

[http.rate_limit]
enabled = true
requests_per_second = 2
burst = 10

# Feishu integration (Daemon-specific)
[channels.feishu]
enabled = true
channel_instance_id = "ops-feishu"
transport = "webhook"
app_id = "cli_..."
app_secret_env = "FEISHU_APP_SECRET"
verification_token = "your-token"

# Telegram integration (Daemon-specific)
[channels.telegram]
enabled = true
channel_instance_id = "ops-telegram"
transport = "webhook"
bot_token_env = "TELEGRAM_BOT_TOKEN"
webhook_secret_token = "your-token"

# Data storage path (Daemon-specific)
[paths]
data_dir = "~/.xiaoo"

# Operation backend (Daemon-specific)
[server.operation_backend]
kind = "e2b"

[server.operation_backend.options]
api_key_env = "E2B_API_KEY"
template_id = "base"
timeout_secs = 3600
```

Set the shared E2B sandbox limit separately in
`~/.config/xiaoo/sandbox.toml`:

```toml
max_sandbox_cnt = 20
```

### API Endpoints

#### `GET /api/v1/health`

Health check endpoint for liveness probes and load balancing.

**Response `200 OK`:**

```json
{
  "status": "ok",
  "version": "0.3.1"
}
```

---

#### Session And Runtime Control Plane

The daemon exposes runtime APIs for remote TUI and other first-class clients,
plus checkpoint APIs for callers that need branching execution state.
These endpoints are protected by HTTP Bearer auth when `[http]` auth is configured.
Because they can execute commands (`/api/v1/runtimes/exec`) and read/write files,
authentication is fail-closed: when no bearer token is configured the daemon only
accepts a loopback bind and refuses to start on a non-loopback address.
Note that the TUI's `/remote` additionally requires the daemon to run on the
same server as the TUI (host-identity check at connect time; multi-node
deployments should use
[xGovernor](https://atomgit.com/openeuler/xGovernor) instead — see
[remote_tui.md](./remote_tui.md)).
LLM provider settings are resolved per runtime/turn: request payloads may pass an
optional `llm` object, and omitted fields fall back to `[llm]` in the daemon
config. The daemon does not require the LLM API key at process startup.

| Endpoint | Description |
|----------|-------------|
| `POST /api/v1/runtimes/open` | Open or resume a runtime using `RuntimeOpenRequest` |
| `POST /api/v1/runtimes/input` | Submit one user input and stream SSE events |
| `POST /api/v1/runtimes/interaction` | Send a user interaction response back to the daemon |
| `POST /api/v1/runtimes/cancel` | Request cancellation of the current turn |
| `POST /api/v1/runtimes/close` | Close the runtime, remove its record, and fire lifecycle hooks |
| `POST /api/v1/runtimes/checkpoint` | Capture an idle runtime as a checkpoint using `RuntimeCheckpointRequest` |
| `POST /api/v1/runtimes/checkpoint/delete-snapshot` | Delete the provider snapshot/template referenced by a checkpoint |
| `POST /api/v1/runtimes/checkout` | Create a new runtime from a checkpoint using `RuntimeCheckoutRequest` |
| `POST /api/v1/runtimes/pause` | Snapshot an idle runtime and release its live backend (`RuntimePauseRequest`) |
| `POST /api/v1/runtimes/resume` | Restore a paused runtime with the same runtime id (`RuntimeResumeRequest`) |
| `POST /api/v1/runtimes/exec` | Run a shell command inside the runtime's backend (`RuntimeExecRequest`) |
| `POST /api/v1/runtimes/read-file` | Read a file from the runtime's backend (`RuntimeReadFileRequest`) |
| `POST /api/v1/runtimes/write-file` | Write a file inside the runtime's backend (`RuntimeWriteFileRequest`) |

Runtime APIs use `runtime_id` and `checkpoint_id` as the public vocabulary. In
the current v1 implementation, `runtime_id` is backed by the same value as the
internal `session_id`; backend ids remain internal and are not returned in
`RuntimeRecord`. See [Runtime Checkpoint Control](./runtime_checkpoint.md)
for the current layering and checkpoint semantics.

**Open runtime example:**

```bash
curl -X POST http://localhost:18080/api/v1/runtimes/open \
  -H "Authorization: Bearer $XIAOO_HTTP_BEARER_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "runtime_id": "tui-demo",
    "conversation_id": "conv-demo",
    "sender_id": "user-1",
    "entry": { "kind": "tui" },
    "channel": "tui",
    "llm": {
      "provider": "deepseek",
      "model": "deepseek-v4-pro",
      "api_key_env": "DEEPSEEK_API_KEY"
    }
  }'
```

**Close runtime example:**

```bash
curl -X POST http://localhost:18080/api/v1/runtimes/close \
  -H "Authorization: Bearer $XIAOO_HTTP_BEARER_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "runtime_id": "tui-demo"
  }'
```

**Submit input stream example:**

```bash
curl -N -X POST http://localhost:18080/api/v1/runtimes/input \
  -H "Authorization: Bearer $XIAOO_HTTP_BEARER_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "runtime_id": "tui-demo",
    "entry": { "kind": "tui" },
    "channel": "tui",
    "conversation_id": "conv-demo",
    "sender_id": "user-1",
    "text": "Hello",
    "mentions": [],
    "llm": {
      "provider": "openai",
      "model": "gpt-4o",
      "api_key_env": "OPENAI_API_KEY"
    }
  }'
```

**Runtime checkpoint / checkout example with timing:**

The runtime checkpoint APIs require the source runtime to be idle. In the
current v1 implementation, the `runtime_id` is the same value as the runtime id
returned by `/api/v1/runtimes/open`. The following flow creates a runtime, runs
one turn to make the backend dirty, captures a checkpoint, checks out a child
runtime, runs both branches, and closes both runtimes.

The example requires Bash, `curl`, and `jq`. It only adds the `Authorization`
header when `XIAOO_HTTP_BEARER_TOKEN` is present. It uses
`curl -w '%{time_total}'` to capture end-to-end HTTP request latency for the
checkpoint and checkout control-plane calls.

```bash
BASE_URL="http://localhost:18080"
RUNTIME="checkpoint-demo-$(date +%Y%m%d%H%M%S)"
CONV="conv-${RUNTIME}"
SENDER="checkpoint-demo-user"

AUTH_HEADER=()
if [ -n "${XIAOO_HTTP_BEARER_TOKEN:-}" ]; then
  AUTH_HEADER=(-H "Authorization: Bearer ${XIAOO_HTTP_BEARER_TOKEN}")
fi

jq -n --arg runtime "$RUNTIME" --arg conv "$CONV" --arg sender "$SENDER" \
  '{
    runtime_id: $runtime,
    conversation_id: $conv,
    sender_id: $sender,
    entry: { kind: "http_api", instance_id: "checkpoint-demo" }
  }' > /tmp/xiaoo_open.json

curl -sS -X POST "$BASE_URL/api/v1/runtimes/open" \
  "${AUTH_HEADER[@]}" \
  -H "Content-Type: application/json" \
  --data @/tmp/xiaoo_open.json \
  > /tmp/xiaoo_open.out
```

```bash
INIT_TEXT="请在当前 agent runtime 的工作区创建文件 /home/user/workspace/checkpoint_demo.txt，内容为两行：第一行 checkpoint base，第二行 runtime parent initialized。完成后读取该文件并回复其完整内容。"

jq -n \
  --arg runtime "$RUNTIME" \
  --arg conv "$CONV" \
  --arg sender "$SENDER" \
  --arg text "$INIT_TEXT" \
  '{
    runtime_id: $runtime,
    entry: { kind: "http_api", instance_id: "checkpoint-demo" },
    channel: null,
    message_id: null,
    conversation_id: $conv,
    sender_id: $sender,
    text: $text,
    channel_instance_id: null,
    channel_identity_prompt: null,
    reply_to_message_id: null,
    root_message_id: null,
    mentions: [],
    reasoning_effort: "default",
    llm: null
  }' > /tmp/xiaoo_initial_turn.json

curl -sS -N -X POST "$BASE_URL/api/v1/runtimes/input" \
  "${AUTH_HEADER[@]}" \
  -H "Content-Type: application/json" \
  --data @/tmp/xiaoo_initial_turn.json \
  > /tmp/xiaoo_initial_turn.sse
```

```bash
jq -n --arg runtime "$RUNTIME" \
  '{
    runtime_id: $runtime,
    name: "fork-test-base",
    metadata: {
      purpose: "checkpoint checkout smoke test",
      requested_line: "测试fork"
    }
  }' > /tmp/xiaoo_checkpoint.json

curl -sS \
  -o /tmp/xiaoo_checkpoint.out \
  -w "%{time_total}\n" \
  -X POST "$BASE_URL/api/v1/runtimes/checkpoint" \
  "${AUTH_HEADER[@]}" \
  -H "Content-Type: application/json" \
  --data @/tmp/xiaoo_checkpoint.json \
  > /tmp/xiaoo_checkpoint.time

CHECKPOINT_ID="$(jq -r '.checkpoint_id' /tmp/xiaoo_checkpoint.out)"
printf "checkpoint_time_total_seconds=%s\n" "$(cat /tmp/xiaoo_checkpoint.time)"
```

```bash
jq -n \
  --arg checkpoint "$CHECKPOINT_ID" \
  --arg child_conv "conv-${RUNTIME}-child" \
  '{
    checkpoint_id: $checkpoint,
    conversation_id: $child_conv,
    sender_id: "checkpoint-demo-child",
    metadata: {
      branch: "child",
      requested_line: "测试fork"
    }
  }' > /tmp/xiaoo_checkout.json

curl -sS \
  -o /tmp/xiaoo_checkout.out \
  -w "%{time_total}\n" \
  -X POST "$BASE_URL/api/v1/runtimes/checkout" \
  "${AUTH_HEADER[@]}" \
  -H "Content-Type: application/json" \
  --data @/tmp/xiaoo_checkout.json \
  > /tmp/xiaoo_checkout.time

CHILD_RUNTIME="$(jq -r '.runtime.runtime_id' /tmp/xiaoo_checkout.out)"
printf "checkout_time_total_seconds=%s\n" "$(cat /tmp/xiaoo_checkout.time)"
```

If a checkpoint's provider snapshot is no longer needed for future checkout,
delete it explicitly. The checkpoint record remains in daemon memory for lineage
metadata, but after this call it no longer has an E2B provider snapshot and
cannot be used to create another checkout branch.

```bash
jq -n --arg checkpoint "$CHECKPOINT_ID" \
  '{ checkpoint_id: $checkpoint }' \
  > /tmp/xiaoo_delete_snapshot.json

curl -sS -X POST "$BASE_URL/api/v1/runtimes/checkpoint/delete-snapshot" \
  "${AUTH_HEADER[@]}" \
  -H "Content-Type: application/json" \
  --data @/tmp/xiaoo_delete_snapshot.json
```

```bash
PARENT_TEXT="你是父 runtime。请不要写入“测试fork”。请在 /home/user/workspace/checkpoint_demo.txt 末尾追加一行：parent runtime complete。完成后读取该文件并回复完整内容。"
CHILD_TEXT="你是 checkpoint checkout 出来的子 runtime。请在 /home/user/workspace/checkpoint_demo.txt 末尾追加一行：测试fork。完成后读取该文件并回复完整内容。"

jq -n --arg runtime "$RUNTIME" --arg conv "$CONV" --arg text "$PARENT_TEXT" \
  '{
    runtime_id: $runtime,
    entry: { kind: "http_api", instance_id: "checkpoint-demo" },
    channel: null,
    message_id: null,
    conversation_id: $conv,
    sender_id: "checkpoint-demo-user",
    text: $text,
    channel_instance_id: null,
    channel_identity_prompt: null,
    reply_to_message_id: null,
    root_message_id: null,
    mentions: [],
    reasoning_effort: "default",
    llm: null
  }' > /tmp/xiaoo_parent_final.json

curl -sS -N -X POST "$BASE_URL/api/v1/runtimes/input" \
  "${AUTH_HEADER[@]}" \
  -H "Content-Type: application/json" \
  --data @/tmp/xiaoo_parent_final.json \
  > /tmp/xiaoo_parent_final.sse

jq -n --arg runtime "$CHILD_RUNTIME" --arg text "$CHILD_TEXT" \
  '{
    runtime_id: $runtime,
    entry: { kind: "http_api", instance_id: "checkpoint-demo-child" },
    channel: null,
    message_id: null,
    conversation_id: "conv-checkpoint-demo-child",
    sender_id: "checkpoint-demo-child",
    text: $text,
    channel_instance_id: null,
    channel_identity_prompt: null,
    reply_to_message_id: null,
    root_message_id: null,
    mentions: [],
    reasoning_effort: "default",
    llm: null
  }' > /tmp/xiaoo_child_final.json

curl -sS -N -X POST "$BASE_URL/api/v1/runtimes/input" \
  "${AUTH_HEADER[@]}" \
  -H "Content-Type: application/json" \
  --data @/tmp/xiaoo_child_final.json \
  > /tmp/xiaoo_child_final.sse
```

```bash
for id in "$RUNTIME" "$CHILD_RUNTIME"; do
  jq -n --arg runtime "$id" '{ runtime_id: $runtime }' \
    > "/tmp/xiaoo_close_${id//[^A-Za-z0-9_]/_}.json"
  curl -sS -X POST "$BASE_URL/api/v1/runtimes/close" \
    "${AUTH_HEADER[@]}" \
    -H "Content-Type: application/json" \
    --data @"/tmp/xiaoo_close_${id//[^A-Za-z0-9_]/_}.json"
done
```

With E2B as `[server.operation_backend]`, checkpoint and checkout calls take
seconds, dominated by E2B provider latency (creating a provider snapshot for the
dirty parent sandbox, and starting a new sandbox from the snapshot respectively).
These timings vary with provider latency, network path, snapshot size, template
cold/warm state, and daemon host load. The numbers do not include the LLM turns
before or after the checkpoint, nor closing the runtimes. Closing an E2B-backed
runtime calls backend release, which deletes the corresponding E2B sandbox.

**SSE Event Types:**

All events are tagged with `type` and emit a matching SSE `event:` name. `agent_id` is included on streaming events so multi-agent runtimes can be rendered separately.

| Event | Fields | Description |
|-------|--------|-------------|
| `turn_start` | `agent_id`, `turn` | Emitted at the start of each agent loop turn |
| `text_delta` | `agent_id`, `delta`, `snapshot` | Emitted for assistant text updates |
| `thinking_delta` | `agent_id`, `delta`, `snapshot` | Emitted for assistant reasoning updates |
| `tool_call` | `agent_id`, `call_id`, `tool_name`, `args_preview`, `status`, `detail` | Emitted when tool arguments are received and execution is about to start (status `Running`; terminal states arrive via `tool_result`) |
| `tool_result` | `agent_id`, `call_id`, `tool_name`, `output_preview`, `args_preview`, `is_error` | Emitted after each tool execution completes |
| `tool_file_change` | `call_id`, `file_path`, `additions`, `deletions` | Per-call line changes for the `file_edit` / `file_write` target, precomputed by the daemon |
| `plan_update` | `title`, `items` | Plan-panel snapshot parsed by the daemon from `todo_write` arguments |
| `subagent_spawn` | `agent_id`, `parent_agent_id`, `title`, `description`, `task_goal` | Subagent swimlane metadata parsed from `spawn_subagent` arguments |
| `loop_end` | `agent_id`, `turn_count`, `total_tokens`, `stop_reason` | Per-agent loop finished |
| `interaction_requested` | `request` | Emitted when the daemon needs a user confirmation/input/choice |
| `done` | `reply`, `raw_reply`, `conversation_id`, `runtime_id`, `turn_count`, `total_tokens`, `prompt_tokens`, `completion_tokens`, `reasoning_tokens`, `estimated_input_tokens`, `messages`, `stop_reason`, `turn_outcome` | Emitted when the agent loop finishes. `turn_outcome` is the root turn's terminal kind (`complete` / `max_turns_reached` / `budget_exhausted` / `cancelled`), absent on daemons that predate it; `stop_reason` is the legacy per-lane tag that any lane can overwrite |
| `error` | `error` | Emitted on failure |
| `cancelled` | `runtime_id` | Emitted as cancellation acknowledgement |

`tool_file_change` compares the target's content immediately before and after
each `file_edit` or `file_write` call, independently of earlier calls or user
turns. When content can be read, an event is emitted only if existence or content
bytes change: identical rewrites (including empty-to-empty) emit nothing, while
empty-file creation/removal and final-newline changes emit 0/0. If either content
read fails, the counts are estimates from the tool arguments; large text diffs
use a common-prefix/suffix approximation. File changes made by other tools,
including bash creation, deletion and rename, do not emit this event. It is
not a complete workspace change log.

Consumers that keep only the last event per path within a user turn will omit
earlier calls under this per-call counting rule; accumulate deltas by call
instead when displaying the turn's cumulative operation counts.

That is the complete set of **13** event names. Both the daemon's capabilities
list and the protocol enum agree on exactly these
(`apps/serverside/src/httpserver/router.rs`;
`crates/protocol/src/sse.rs`). Field shapes for the newer events:
`tool_call`, `tool_file_change`, `plan_update`, `subagent_spawn`, `loop_end` and
the `args_preview` addition on `tool_result` are defined in the same
`RuntimeSseEvent` enum (`crates/protocol/src/sse.rs`).

> The `done` and `cancelled` events serialize the runtime handle as `runtime_id`
> in the JSON body even though the internal field is `session_id`; this is the
> public vocabulary used by `RuntimeRecord`.

> The `done` event's `completion_tokens` counts VISIBLE output only (opencode
> `tokens_output` semantics): reasoning/thinking tokens are reported separately
> in `reasoning_tokens` and included in `total_tokens`. Providers that report no
> reasoning breakdown (Anthropic, Ollama) fold thinking into `completion_tokens`
> with `reasoning_tokens` zero.

**Common Error Responses:**

- `400 Bad Request` — malformed request or path/runtime mismatch
- `401 Unauthorized` — missing or invalid Bearer token when `[http]` auth is configured
- `404 Not Found` — runtime not found
- `429 Too Many Requests` — rate limit exceeded when `[http.rate_limit]` is enabled
- `500 Internal Server Error` — runtime service internal error

> **Rate limiting applies globally** to all endpoints (`/api/v1/health`, `/api/v1/runtimes/*`, `/api/v1/channels/{channel_id}/events`), using a single governor configured from `[http.rate_limit]`.
>
> **Client identity is the peer IP only.** The limiter is built on
> `PeerIpKeyExtractor`, so the bucket key is the TCP peer address as observed by
> the daemon (`apps/serverside/src/httpserver/rate_limit.rs`). The
> `X-Forwarded-For` and `X-Real-Ip` headers are **not read** — there is no
> trusted-proxy handling.
>
> **Consequence:** behind a reverse proxy (nginx, Caddy, a load balancer), every
> downstream client shares the proxy's IP and therefore **one shared quota**.
> Forwarding the client IP in a header does not change this. Bind the daemon so
> clients connect directly, or raise `requests_per_second`/`burst` to cover all
> proxied clients at once.

---

#### `POST /api/v1/channels/{channel_id}/events`

Channel event callback endpoint. Only available when the matching channel configuration is enabled in Daemon configuration.

**Behavior:**

- **URL Verification**: When Feishu platform first configures Webhook, it sends a challenge request; Gateway returns `{ "challenge": "..." }` as-is to complete verification.
- **Message Event Handling**: Upon receiving Feishu message events, Gateway processes asynchronously (returns ack immediately when `requires_async_processing=true`), and sends replies back to the original conversation via Feishu API.
- **Member Directory Injection**: Automatically loads group member list before processing and injects `<participant_directory>` into system prompt, enabling AI to perceive conversation participant identities.
- **Telegram Message Handling**: Telegram `message` and `channel_post` text updates are converted into the same internal `ChannelMessage` shape and replied to with Bot API `sendMessage`.
- **Telegram Polling Mode**: When `[channels.telegram].transport = "polling"`, Telegram events are received through Bot API `getUpdates` from an outbound daemon task instead of this HTTP callback endpoint. Telegram Bot API provides webhook and `getUpdates`; it does not provide a Bot API WebSocket transport.

**Request:**

Called by the channel platform via POST. Body is the raw JSON event payload. Headers contain the channel's own verification material.

**Response:**

- **Challenge verification**: `200 OK` → `{ "challenge": "<token>" }`
- **Message received**: `200 OK` → `{ "code": 0, "message": "ok" }`
- **Channel not configured**: `503 Service Unavailable` → `{ "error": "<channel_id> webhook is not configured" }`

Feishu callback URL:

```text
http://<your-host>:<port>/api/v1/channels/feishu/events
```

Telegram callback URL:

```text
https://<your-host>/api/v1/channels/telegram/events
```

When `webhook_secret_token` is configured, set the same value in Telegram `setWebhook.secret_token`; Telegram will send it in `X-Telegram-Bot-Api-Secret-Token`.

> This endpoint is intentionally **not** wrapped by the HTTP Bearer middleware; channel requests use each platform's own verification flow.

### Session Isolation Mechanism

Gateway implements session isolation via **session_id**:

```
session_id = "{channel_instance_id or channel}:{conversation_id}"
```

- Same `(channel, conversation_id)` combination shares the same session (retains context history).
- Different `conversation_id` creates independent sessions.
- When `channel_instance_id` is configured, it is used as the prefix so two different conversations on differently-named instances do not collide.

> **Known gap — `channel_instance_id` does NOT enable same-type multi-instance.**
> The daemon's channel runtime map is keyed by `channel_id` (for example
> `"feishu"` / `"telegram"`), not by `channel_instance_id`;
> registering a second runtime with an already-present channel id is rejected
> with `duplicate channel runtime id`
> (`apps/serverside/src/httpserver/router.rs`). You cannot run two
> Feishu bots (or two Telegram bots) side by side in one daemon process.
> `channel_instance_id` only namespaces the derived `session_id` string — it
> does not create a second dispatch route.

### Channel Interaction Timeout

When the agent needs to ask the user a question (via `ask_user_question` tool), it sends the question to the channel (e.g., Feishu or Telegram) and waits for the user's reply. If the user does not reply within the configured timeout, the interaction is cancelled.

```toml
[channels]
interaction_timeout_secs = 600   # Timeout in seconds, default: 600 (10 minutes)
```

| Parameter | Type | Default | Description |
|-----------|------|---------|-------------|
| `interaction_timeout_secs` | integer | `600` | Maximum seconds to wait for a user reply. The value is rounded **up** to the nearest whole minute (minimum 1 minute). For example, `10` → 1 minute, `90` → 2 minutes, `600` → 10 minutes. Both the actual timeout and the displayed prompt use the rounded value. When the timeout expires, the pending interaction is cancelled, the user is notified, and the agent stops the current task. |
