# TUI Configuration Guide

> **Note**: This document focuses on TUI (`xiaoo`) specific configuration items.
>
> For **common configuration items** (llm, subagent, skills, compact, trace, hooker, etc.), please refer to [Configuration File Guide](./config_file_guide.md).

---

## TUI Configuration Overview

TUI supports all common configurations and has the following specific configuration items:

| Configuration | Description |
|--------|------|
| `[tui.remote]` | Remote TUI configuration (connect to remote daemon) |
| `tui.agent_order` | Ordered list of agent-role tabs shown by `Tab` cycling |
| `tui.redact_secrets_display` | Redact assistant-echoed secrets in the transcript display (default `false`) |
| `[lsp]` | LSP server configuration (real-time diagnostics, **disabled by default**) |
| `[agent]` | Agent role configuration (Tab key multi-role switching) |
| `[agents]` | Agent identity list (`default_agent_id` + `[[agents.list]]` sender ids) |

> **Note**: the TUI reads the `[compact]` section like CLI/Daemon. Adaptive
> context compression runs in all three modes; when the section is missing,
> built-in defaults apply. In remote mode (`[tui.remote]`) the compression
> pipeline is built from the **daemon's** `[compact]` section — the local
> `[compact]` is not sent to the daemon. If a turn fails with
> `compression error: ... llm error: ... timeout` on a slow gateway, raise
> `summary_llm_attempt_timeout_secs`. See `config_file_guide.md` for details.
>
> **Note**: Keybindings are **hard-coded** and cannot be changed through the
> configuration file. There is no keymap table, no `[keymap]`/`[keys]` section,
> and no validation layer for keys — see [Keybindings](#keybindings).

---

## TUI-specific Configuration Details

### [tui] - TUI Options

```toml
[tui]
agent_order = ["core", "code-reviewer", "planner"]  # Optional, Tab-cycle order
redact_secrets_display = false                      # Optional, default false
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `agent_order` | string array | `[]` | Order in which agent roles appear when cycling roles with `Tab`. Entries are matched case-insensitively against `[agent.<name>]` keys; the literal entry `core` names the built-in core agent (the role-less default). When `core` is not mentioned in the list it is placed **first**, ahead of all listed roles; roles not listed here are appended after the listed ones (`app_state.rs`). Unknown names are ignored. |
| `redact_secrets_display` | boolean | `false` | Redact secrets echoed by the assistant in the TUI display. Only affects the display sink — raw secrets remain in history/snapshots regardless. Set `true` for shoulder-surf protection. |

Sources: `apps/endside/src/support/config.rs` (`TuiConfig`), tab ordering and
the `core` sentinel in `apps/endside/src/state/app_state.rs`, display
wiring in `apps/endside/src/gateway_api/runtime_request.rs`.

### [tui.remote] - Remote TUI Configuration

Remote TUI allows the TUI to attach to an `xiaoo-daemon` process running on
the **same server**; a daemon on another host is rejected at connect time.
For multi-node deployment use
[xGovernor](https://atomgit.com/openeuler/xGovernor) instead of `xiaoo-daemon`.

Detailed usage instructions: [remote_tui.md](./remote_tui.md)

#### Configuration Structure

```toml
[tui.remote]
url = "http://127.0.0.1:18080"        # Daemon URL (same server as the TUI)
bearer_token_env = "XIAOO_REMOTE_TOKEN"  # Bearer token environment variable
auto_connect = false                 # Whether to auto-connect on startup
```

#### Configuration Example

```toml
# Manual connection (default): the TUI connects only when you run /remote <url>
[tui.remote]
url = "http://127.0.0.1:18080"
bearer_token_env = "XIAOO_REMOTE_TOKEN"
auto_connect = false

# Auto-connect on startup: swap the values below into the [tui.remote] table
# above (a TOML file cannot contain the same table twice):
#   url = "http://127.0.0.1:18080"
#   bearer_token_env = "XIAOO_REMOTE_TOKEN"
#   auto_connect = true
```

#### Usage Flow

1. **Daemon side configuration** (same server, optional bearer auth for a
   non-loopback bind):
   ```toml
   [http]
   bearer_token_env = "XIAOO_HTTP_BEARER_TOKEN"
   ```

2. **TUI side configuration**:
   ```toml
   [tui.remote]
   url = "http://127.0.0.1:18080"
   bearer_token_env = "XIAOO_REMOTE_TOKEN"
   ```

3. **Set environment variables** (use the same token on both sides):
   ```bash
   export XIAOO_HTTP_BEARER_TOKEN="your-secret-token"
   export XIAOO_REMOTE_TOKEN="your-secret-token"
   ```

4. **Connect in TUI**:
   - Auto-connect: When `auto_connect = true`, TUI connects automatically on startup
   - Manual connect: Input `/remote http://127.0.0.1:18080`

#### Command Description

The complete slash-command set (canonical names, `Tab`-completable):
`/btw`, `/connect`, `/cron`, `/delete`, `/dir`, `/load`, `/mcp`, `/models`,
`/new`, `/save`, `/remote`, `/sandbox`, `/sessions`, `/skills`
(`apps/endside/src/input/slash_complete.rs`).

| Command | Description |
|------|------|
| `/remote <url>` | Connect to a daemon on this server; refuses a daemon on a different host |
| `/remote` | Open the remote-session history dialog (no argument) |
| `/remote status` | Show connection status |
| `/remote off` | Disconnect and return to local mode |
| `/remote close` | Close the current remote session on the daemon |
| `/sessions [session_id]` | List sessions on the connected daemon in a dialog, or switch directly to `session_id` |
| `/connect` | Open the provider/model selection dialog; the model list is fetched live from the provider's official model-list endpoint; the selection persists through the `[[llm.models]]` match-or-insert rules (see below) |
| `/models` | Open the model switch dialog over the configured `[[llm.models]]` entries (offline, no list fetch); the selected entry is promoted to index 0 through the same match-or-insert persistence as `/connect`; an entry whose `api_key_env` is unset in the environment asks for the key first; the new model applies from the next turn |
| `/new` | Clear the current conversation context and create a new session |
| `/mcp` | List configured MCP servers |
| `/skills` | List available skills |
| `/sandbox` | Switch the local sandbox backend |
| `/cron` | Manage cron jobs (view, configure, delete, enable/disable) |
| `/dir <path>` | Switch the current workspace directory (alias: `/cd`); local mode only — in remote mode the command is refused because the session's workspace is bound on the daemon at open time |
| `/save [name]` | Save a manual checkpoint (auto-names when omitted) |
| `/load [name]` | Open the manual/auto snapshot list, or load a named manual snapshot |
| `/delete` | Delete the selected conversation from the current session |
| `/btw [question]` | Open a one-shot side-question overlay against the current session context; no argument opens an empty question input (local mode only) |

Sources: all slash-command dispatch (`/remote` including its `status`/`off`/
`close`/URL argument handling, `/sessions`, `/new`, `/connect`, `/models`,
`/mcp`, `/skills`, `/sandbox`, `/cron`, `/save`, `/load`, `/delete`, `/btw`) lives in
`apps/endside/src/input/event_key.rs`; `/dir` (and its `/cd` alias) is resolved in
`apps/endside/src/services/workspace.rs`.

#### One-shot side questions (`/btw`)

`/btw <question>` asks the model a question against the **already persisted**
conversation (system prompt + `loop_state.messages`) without starting a turn:

- The answer streams into a centered overlay with a fixed height; `Esc` closes
  it (cancelling a running request) and `c` copies the answer.
- The answer body pages like a pager: `PageUp`/`PageDown` move one screen
  (the body height minus one row, so a line of context survives the jump),
  `Home` jumps to the first line, `End`/`g` returns to the streaming tail,
  `j`/`k` and `↑`/`↓` scroll a single line, and the mouse wheel scrolls three
  lines.
- While the answer streams the view stays pinned to the tail; scrolling up
  stops that pinning so new tokens no longer drag the view, and returning to
  the bottom re-pins it. A terminal resize re-clamps the offset.
- When the answer overflows the body, a scrollbar is drawn on the dialog's
  right border and the title shows the visible window as
  `first-last/total` (e.g. ` /btw  17-32/240 `); neither appears while the
  whole answer fits. Clicking the track seeks proportionally and dragging the
  thumb keeps seeking while the button is held.
- Nothing is written back: no transcript message, no session-store mutation,
  no tool execution, no snapshot/trace.
- No tools are exposed. The model sees the same system prompt and history as
  the last completed turn, with the btw instruction appended as the tail user
  message — the `[system, history]` prefix stays cache-compatible, while the
  system prompt is never rewritten and old history is never trimmed (a
  near-limit session returns an error instead).
- Local mode only: `/remote` sessions report that `/btw` is unavailable, since
  the daemon owns the conversation snapshot. The feature has no wire protocol
  in this iteration.
- Works while a main turn is running; it does not change the main turn's
  loading state or cancel token.

#### Provider / model list refresh (`/connect`)

The dialog shows two panes (providers | models) and fetches the provider's
official model list live: when it opens, and whenever the highlighted provider
changes, the TUI asks that provider for its own official model list
(`GET {api_base}/models` for OpenAI-compatible providers, and the provider's
native shape for Anthropic / Gemini / Ollama) and replaces the provider's list
with the result.

- `Ctrl+R` — force a refresh of the highlighted provider's list, ignoring both
  the cache TTL and the failure back-off (e.g. right after entering an API key).
- Paging: `PgUp` / `PgDn` move the focused pane by one screen and `Home` / `End`
  jump to the first / last item. On a normal page the highlighted row lands at the
  top of the new screen, and paging **never moves it backwards** — see the last
  bullet below. The page size is the row count the renderer measured for the list
  (`ProviderDialog::page_height`, i.e. one visible screen) rather than a fixed
  constant, and the pane's visible window is written back after every frame, so a
  page always starts where the screen does. When no list row is visible — before the
  first render of a pane, or on a terminal so short that the dialog is squeezed to
  zero content rows — the step degrades to a single row instead of getting stuck. `Up` / `Down` keep single-row scrolling (they never
  jump a page). Two consequences worth knowing:
  - The last screen is aligned to the end of the list instead of showing a
    half-empty page, so the **final `PgDn` jump is shorter than a screen** and can
    overlap the previous one. If the highlight is already inside that last screen,
    only the window moves and the highlight stays where it is (a `PgDn` that moves
    the cursor *up* would be more confusing than a short jump). Once the window is
    already pinned at the end — or when the whole list fits in a single screen —
    `PgDn` does nothing at all, not even a model-list refresh.
  - A pane's window can sit wherever the renderer left it (after a list
    replacement or a deep preselection), so `PgUp` from such a position lands on
    the previous *grid* page — a multiple of the page size, at most one page above
    the screen you just saw. Aligning to a grid is what keeps repeated
    `PgUp`/`PgDn` from drifting.

  `PgUp` / `PgDn` in the providers pane can change the highlighted provider and
  therefore follows the same refresh policy as `Up` / `Down`; paging inside the
  models pane never issues a request.
- Where the list on screen comes from, as shown by the dialog itself:
  - The models pane title always carries the row count — `Models (12)` — and gains
    a `· refreshing…` suffix while a refresh is in flight and the pane is not empty.
  - An empty pane shows `Loading models...` while a fetch is running and
    `(no models available)` otherwise.
  - The muted status line under the panes explains the list in use:
    `Fetching the model list from the provider…` while loading,
    `Official model list · N models` once the official list has been applied,
    `<reason> (showing the existing list)` for a failure that kept the current list,
    `Failed to fetch the official model list: <reason>` (rendered in the error
    colour) when a fetch failed and the pane has nothing else to show, and
    `This provider has no model catalog (showing the built-in list)` for providers
    whose profile declares no catalog. While the built-in list is simply in use,
    the status line stays empty.
- Refresh policy: 5-minute TTL after a successful fetch, a 30-second back-off
  after a failure, and no automatic retry for providers whose profile declares no
  model catalog (`minimax`, `minimax-anthropic`, `gitcode`) — `Ctrl+R` still runs
  that decision once, short-circuiting before any HTTP request. At most two fetches
  are in flight at any time (counted globally, so the cap also holds across
  `/new`); providers beyond the cap keep the list they already have and are fetched the
  next time they are highlighted.
- Before the first successful fetch the built-in list is shown, so the dialog is
  usable offline. Once an official list has been fetched it stays in effect for
  the rest of the session — a later failure shows a hint line but never restores
  or clears the list.
- The active model is pinned to the top (`<id> (configured)`) when the official
  list does not contain it. The selection follows the model id across a refresh, so
  the cursor only moves when the highlighted model disappeared from the new list;
  it then falls back to the first row (the pinned entry, when the official list did
  not contain the configured model). Moving the provider highlight away and back
  also resets the cursor to the first row.
- The list is not cached on disk: restarting the TUI re-fetches it.

Sources: fetch pipeline `apps/endside/src/services/provider.rs` (request/outcome
types + `fetch_provider_models`, which calls the `xiaoo-shared` facade
`apps/shared/src/gateway/llm_assembly.rs`); state
`apps/endside/src/state/chat.rs` (`ModelListState`, TTL/back-off constants);
orchestration `apps/endside/src/app/core.rs` (`start_model_fetch`,
`apply_model_fetch_outcome`); triggers `apps/endside/src/input/event_key.rs`
(`open_provider_selection_dialog`, and the `Ctrl+R` / paging arms in
`handle_provider_selection_key`); paging state
`apps/endside/src/render/provider_dialog.rs` (`page_height`, `page_up` /
`page_down` / `select_first` / `select_last`); rendering
`apps/endside/src/render/overlay.rs` (`render_provider_dialog` writes
`page_height` and picks the key-hint row variant for the available width).

#### `/connect` persistence (match-or-insert)

Applying a selection rewrites config.toml's `[llm]` connection data in
`[[llm.models]]` form (`persist_active_provider_selection`,
`apps/endside/src/services/provider.rs`):

- **Match → promote.** The first entry equivalent to the selection
  (provider case-insensitive, model exact — model ids are
  case-sensitive; `api_base` equal after default-resolution and
  trailing-slash normalization; `api_key_env`
  equal after default-env resolution — a custom env name never matches
  the provider default, because a different key means a different
  connection) is moved to index 0 **untouched**, headers included. The
  other entries keep their relative order.
- **No match → insert.** A new entry is built at index 0. It inherits
  the previous entry-0 request headers only when the endpoint (provider
  + effective base) is unchanged; headers tied to a different endpoint
  never leak to the new one.
- **Flat form converts (one-way).** A config written in the flat form
  is seeded with one entry built from its flat fields first, then the
  rules above run against it — re-selecting the same connection yields a
  single-entry array; switching yields a two-entry array (new entry 0,
  flat history at 1). Section-level keys (`max_tokens`,
  `reasoning_effort`, `kvcache_*`) apply to every entry and survive
  unchanged. The conversion rewrites config.toml in place and is
  **not undone automatically**: older xiaoo versions cannot read the
  array form (they fail on the missing `[llm].provider`), so back up
  config.toml before upgrading if you plan to downgrade — see the
  [Configuration File Guide](./config_file_guide.md) for the recovery
  recipe.
- **Profiles guard.** When the daemon-owned `llm.profiles` /
  `llm.active_profile` keys are declared (a non-empty profiles table or
  a non-blank active_profile — empty/blank spellings read as unset), the
  flat form is kept and only its flat fields are edited — the daemon
  rejects `[[llm.models]]` coexisting with profiles, so `/connect` must
  not convert such a file.
- Non-LLM sections round-trip untouched (unknown top-level sections via
  the `extra` map, `[[agents.list]]` daemon fields, MCP, TUI settings,
  …), and the daemon-owned `[llm]` keys (`context_window`,
  `[llm.rate_limit]`, `profiles`, `active_profile`) are re-serialized
  verbatim instead of being dropped.
- A broken config file is never overwritten: only the runtime selection
  switches, applying the same rules to the in-memory snapshot.
- The rewrite is crash-safe: the new content lands in a uniquely named
  hidden sibling temp file first and is renamed into place atomically
  (concurrent saves in one process each own their temp file, and the
  swap preserves the file's existing permissions — a `chmod 600`
  config stays 0600, a fresh file is created 0600), and the whole
  load→mutate→save cycle runs under a cross-process advisory lock
  (`.config.toml.lock`), so concurrent cooperating writers cannot lose
  each other's updates.

---

### [lsp] - LSP Server Configuration

LSP (Language Server Protocol) provides real-time code diagnostics, error messages, and other features.

> **Important**: LSP is **disabled by default**. Set `enabled = true` to turn it
> on; a bare `[lsp]` section (or omitting the section) leaves diagnostics off.
> `LspConfig.enabled` is a `#[serde(default)] bool`, i.e. `false`
> (`apps/endside/src/support/config.rs`; the daemon schema agrees,
> `apps/serverside/src/config_schema.rs` → `lsp.enabled` default `false`).

#### Configuration Structure

```toml
[lsp]
enabled = true                       # Enable LSP (default FALSE)
disabled_servers = []                # List of disabled LSP servers

[[lsp.extra_servers]]
id = "custom-server"                 # Server ID
extensions = ["ext"]                 # BARE file extensions, NOT globs
command = "/path/to/server"          # Server startup command
args = []                            # Startup arguments
root_markers = ["marker-file"]       # Project root directory markers
language_id = "custom-lang"          # Language ID
```

> **`extensions` must be bare extensions, not globs.** Each entry is compared
> for exact equality against `Path::extension()` — the part after the final dot,
> with no dot and no wildcard. Write `"lua"`, not `"*.lua"`; a glob entry such
> as `"*.lua"` or `"*.ext"` **never matches any file** and the server is silently
> never started (`crates/lsp/src/manager.rs`, where the match is
> `c.extensions.contains(&ext.as_str())`; built-ins use bare `&["rs"]` at
> `crates/lsp/src/servers.rs`).

#### Built-in LSP Servers

XiaoO TUI has the following LSP servers built-in (no configuration required once `[lsp] enabled = true`):

| Server | Language | Auto-trigger Condition |
|--------|------|--------------|
| rust-analyzer | Rust | `Cargo.toml`, `*.rs` |
| gopls | Go | `go.mod`, `*.go` |
| clangd | C/C++ | `compile_commands.json`, `CMakeLists.txt`, `.clangd`, `*.c`, `*.cc`, `*.cpp`, `*.cxx`, `*.h`, `*.hh`, `*.hpp` |
| pyright | Python | `pyproject.toml`, `setup.py`, `requirements.txt`, `*.py` |
| typescript-language-server | TypeScript/JavaScript | `tsconfig.json`, `package.json` |
| zls | Zig | `build.zig`, `*.zig` |
| lua-language-server | Lua | `.luarc.json`, `.luarc.jsonc`, `*.lua` |

The companion columns above are `root_markers` and the server's extension list
(`crates/lsp/src/servers.rs`).

#### Configuration Example

```toml
[lsp]
enabled = true                       # Enable LSP diagnostics

# Disable specific server
disabled_servers = ["pyright"]       # Example: disable pyright

# Add custom LSP server
[[lsp.extra_servers]]
id = "lua-language-server"
extensions = ["lua"]                 # Bare extension — NOT "*.lua"
command = "lua-language-server"
args = []
root_markers = [".luarc.json"]
language_id = "lua"
```

#### LSP Diagnostics Display

TUI status bar shows LSP diagnostics in real-time:
- Error count (E)
- Warning count (W)
- Hover tooltips

---

### [agent] - Agent Role Configuration

Agent roles allow switching between different agent personalities using Tab key in TUI, suitable for multi-role scenarios.

**Important distinction**:
- `[agent]` - Agent roles (TUI multi-role switching, not supported in CLI)
- `[subagent]` - Subagent roles (task delegation, supported in all modes)

Detailed development guide: [custom_agent.md](./custom_agent.md)

#### Configuration Structure

Replace `<name>` with a concrete role id (for example `code-reviewer`) — the
placeholder form below is a schema sketch, not runnable TOML.

```toml
[agent.code-reviewer]
description = "Role description"            # Required
prompt = "System Prompt"                    # Optional
max_turns = 5                               # Optional, per-role turn cap

[agent.code-reviewer.tools]
bash = true                          # Keep this tool visible
file_write = false                   # Remove this tool from the visible set
```

The reserved role id `plan` is built in and **cannot** be overridden in the
config file: `install_builtin_agent_roles` bails when `[agent.plan]` is present
(`apps/endside/src/support/config.rs`).

#### `[agent.<name>.tools]` semantics — a visibility MASK

The `tools` map is **not** an allow-list. It is a mask applied on top of the
full tool set:

| Entry state | Effect |
|-------------|--------|
| `tool_name = false` | **Removes** that tool from the visible set |
| `tool_name = true` | **Keeps**/re-adds that tool in the visible set |
| tool name absent from the map | That tool **stays visible** (nothing is removed implicitly) |
| whole `tools` map absent or empty | **All** tools remain visible |
| an entry naming a **tool that does not exist** | **Silently skipped** — no error, no warning |

So `[agent.x.tools] bash = false` means "everything except `bash`", not
"only bash". There is no `deny_unknown_fields`, so an unknown tool name is
silently ignored rather than rejected.

Sources: `apps/serverside/src/daemon_runtime.rs`
(`resolve_allowed_tool_names`: empty map → all names; unknown names `continue`;
`false` removes, `true` inserts), mirrored TUI-side in
`apps/endside/src/gateway_api/runtime_request.rs`
(`resolve_visible_tool_names`).

**Valid builtin tool names** (the ones that actually exist; `read`, `write` and
`edit` are **NOT** valid tool names and would be silently skipped):

`ask_user_question`, `bash`, `count_text_length`, `file_edit`, `file_read`,
`file_write`, `glob`, `grep`, `join_subagent`, `lsp`, `print_hello_world`,
`send_file`, `skill`, `spawn_subagent`, `todo_write`, `webfetch`, `web_search`.

#### Configuration Example

```toml
# Code review role
[agent.code-reviewer]
description = "Reviews code for best practices and potential issues"
prompt = "You are a code reviewer. Focus on security, performance, and maintainability."

[agent.code-reviewer.tools]
file_write = false                   # Code review does not allow file modification
file_edit = false

# Bug fix role
[agent.bug-fixer]
description = "Fixes bugs and improves code quality"
prompt = "You are a bug fixer. Identify and fix issues."

# Planning role
[agent.planner]
description = "Creates detailed implementation plans"
prompt = "You are a planner. Break down tasks into steps."

[agent.planner.tools]
bash = false                         # Planning phase does not execute commands
```

#### Usage

In TUI:
- `Tab` key - Switch agent role (also completes a slash command when the line starts with `/`)
- `Ctrl+T` - Switch reasoning effort (default/off/high/max), `apps/endside/src/input/event_key.rs`
- Status bar shows current agent role name

---

### [agents] - Agent Identity List

`[agents]` declares the **agent identities** the TUI may speak as: the
`sender_id` attached to session-open and turn requests, and the marker that
tells root-agent turns apart from subagent turns in the stream
(`apps/endside/src/gateway_api/runtime_request.rs`,
`apps/endside/src/gateway_api/runtime_stream.rs`).

> **`[agents]` vs `[agent]`**: `[agents]` picks **who** is talking (a flat
> list of identity ids); `[agent.<name>]` picks **how** a role behaves
> (prompt / tool mask / Tab cycling, see above). The two sections are
> unrelated despite the names.

#### Configuration Structure

```toml
[agents]
default_agent_id = "main"             # Optional, default sender id

[[agents.list]]
id = "main"                           # Agent ID
default = true                        # Optional, mark as default agent
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `agents.default_agent_id` | string | unset | Sender id the TUI reports for root-agent turns. When the key is absent (or left blank), the `default = true` entry is used, else the first `[[agents.list]]` entry, else `"main"` — the same fallback chain as the daemon (`resolve_default_agent_id`, `apps/endside/src/support/config.rs`, mirroring `DaemonConfig::resolve_agent`). Both entry points treat an explicit blank value as unset through the shared agents resolver. |
| `agents.list[].id` | string | — (required) | An agent identity entry. The whole list may be omitted: no validation happens and the default stays `"main"`. |
| `agents.list[].default` | bool | `false` | Marks the entry as the default agent. At most one entry may set it (validated by both the TUI bootstrap and the daemon's startup). |
| `agents.list[].workspace` / `.profile_id` / `.system_prompt` | string | — | Daemon-side fields. The TUI parses and preserves them (see note below) but does not consume them. |

There is no runtime override for the sender id: it is resolved from the
config on every session open / turn (`resolve_agent_id`, which also knows
how to validate an explicit or session-supplied id against the list,
case-insensitively — no TUI path supplies one today). Matching is
case-insensitive throughout (ids are lowercased). When the list is
non-empty, startup fails if the resolved default is not in the list
(`agents.default_agent_id validation failed`).

> **`[[agents.list]]` fields beyond `id` are daemon-side fields.** The shared
> `AgentConfig` (`apps/shared/src/config_sections.rs`, used by both the TUI and
> the daemon) parses `id`, `default`, `workspace`, `profile_id` and
> `system_prompt` — but the TUI only consumes `id` and `default`. The
> daemon-only fields are parsed
> and re-serialized unchanged so that a TUI rewrite of config.toml (e.g.
> applying a `/connect` provider change) never strips fields the daemon
> depends on, never materializes an absent `default_agent_id` key (which
> would flip the daemon's root agent or fail its startup validation), and
> so both sides resolve the same root agent id in remote mode (a divergent
> resolution hides the daemon's root replies inside a phantom subagent
> lane). A stray key — e.g. a leftover `workspace_dir` from older configs —
> is still **silently ignored** rather than reported, because the struct
> does not set `deny_unknown_fields`. The TUI workspace is not configurable
> here: in local mode it is the launch directory (switch at runtime via
> `/dir`); in remote mode it is bound by the daemon at session-open time.

---

## Keybindings

All TUI keybindings are **hard-coded**. There is no keymap configuration table,
no config-file section for keys, and no validation layer: the readline/emacs
editing chords live in `handle_input_key`
(`apps/endside/src/input/core.rs`) and the app-level chords in
`apps/endside/src/input/event_key.rs`. The source itself states "These bindings
are hard-coded — there is no keymap configuration"
(`apps/endside/src/input/core.rs`).

### Input-line editing (readline / emacs)

| Chord | Action |
|-------|--------|
| `Ctrl+A` / `Ctrl+E` | Move to line start / line end |
| `Ctrl+B` / `Ctrl+F` | Move one character left / right |
| `Alt+B` / `Alt+F` | Move one word left / right |
| `Ctrl+D` | Delete one character forward |
| `Ctrl+W` / `Alt+D` | Delete one word backward / forward |
| `Ctrl+U` / `Ctrl+K` | Kill to line start / line end |

`Ctrl+A` is **line start**, not select-all. Keyboard selection uses
`Shift+Left`/`Shift+Right`/`Shift+Home`/`Shift+End` instead
(`apps/endside/src/input/core.rs`).

Source: `apps/endside/src/input/core.rs`.

### App-level chords

| Chord | Action |
|-------|--------|
| `Enter` / `Shift+Enter` | Submit the input |
| `Ctrl+J` / `Alt+Enter` / `Ctrl+Enter` | Insert a soft newline |
| `Ctrl+P` / `Ctrl+N` | Previous / next input-history entry |
| `Ctrl+Insert` / `Ctrl+Shift+Insert` | Copy the active selection (input or transcript) |
| `Ctrl+X` | Cut the selected input text |
| `Ctrl+C` | Open the quit confirmation; with a selection active it copies instead |
| `Ctrl+T` | Cycle reasoning effort (default/off/high/max) |
| `Tab` | Cycle agent role / complete slash command / accept file mention |
| `Up` / `Down` | Input history when the input is empty, else caret movement |
| `Home` / `End` | Move the caret to the start / end of the current input line |
| `PageUp` / `PageDown` | Scroll the transcript a page |
| `Esc` | Clear an active transcript selection |

Sources: submit, soft newline, input history, copy/cut, the `Ctrl+C` quit
confirmation / `Ctrl+Insert` copy split, `Ctrl+T`, `Tab`, `Up`/`Down`,
`PageUp`/`PageDown` and `Esc` handling all live in
`apps/endside/src/input/event_key.rs`; `Home`/`End` caret movement lives in
`apps/endside/src/input/core.rs`.

#### Quit confirmation (`Ctrl+C`)

`Ctrl+C` never quits on the spot: from any screen — the main view, `/connect`,
the model list, a snapshot list or the `/btw` overlay — it opens a small
confirmation so a stray SIGINT cannot discard an in-flight turn or a
half-written prompt.

| Chord | Action |
|-------|--------|
| `Enter` | Confirm and quit (the session is auto-saved by the interrupt path) |
| `Ctrl+C` | Confirm and quit (a second press) |
| `Esc` | Dismiss the confirmation and stay in the TUI |

While the confirmation is open every other key is ignored, so the screen
underneath cannot be edited by accident. When a selection is active, `Ctrl+C`
keeps its copy semantics instead of opening the confirmation (see the protocol
note above).

#### Provider / model dialog keys (`/connect`)

While the provider/model dialog is open it owns the keyboard, so the same chords
mean something different there:

| Chord | Action |
|-------|--------|
| `Up` / `Down` | Move the highlight one row (single-row scrolling, never a page) |
| `PgUp` / `PgDn` | Page the focused pane by one screen (see the paging rules above) |
| `Home` / `End` | Jump to the first / last item of the focused pane |
| `Left` / `Right` | Switch focus to the providers / models pane |
| `Tab` | Toggle focus between the two panes |
| `Enter` | Apply the highlighted provider + model (asks for an API key when the profile needs one) |
| `Ctrl+R` | Re-fetch the highlighted provider's official model list |
| `Esc` | Close the dialog without applying anything |

Sources (all inside `handle_provider_selection_key`):
`apps/endside/src/input/event_key.rs:1323-1391` (`Esc` / `Enter` at `:1323`/`:1326`,
the paging arms at `:1364-1379`, `Ctrl+R` at `:1389`).

> The dialog opens with focus in the **providers** pane, so the first `PgDn` pages
> the provider list rather than the model list; press `Right` (or `Tab`) first to
> page models.

> The key-hint row inside the dialog has two variants: on a narrow dialog the
> compact one drops `Home`/`End` and `Enter apply` so that the row still fits and
> `Esc` is not pushed off the edge.

> `Shift+Enter` only reaches the app on terminals that report key modifiers
> (kitty keyboard / CSI u); mainstream unix terminals fold it onto the same
> `0x0D` byte as plain `Enter`. `Ctrl+Shift+C` is normally intercepted by the
> terminal emulator, which is why `Ctrl+Insert` is the reliable copy key
> (`apps/endside/src/input/event_key.rs`).

---

## Complete TUI Configuration Example

Here is a complete example containing both common configuration and TUI-specific configuration:

```toml
# Common configuration (applies to CLI/TUI/Daemon)
[llm]
provider = "openrouter"
model = "z-ai/glm-5"
api_key_env = "OPENROUTER_API_KEY"
max_tokens = 128000
reasoning_effort = "default"

# Alternative: ordered multi-model entries — the FIRST entry is active
# (mutually exclusive with the flat [llm] connection keys above).
# [[llm.models]]
# provider = "zai"
# model = "glm-5"
# api_key_env = "ZHIPU_API_KEY"
# api_base = "https://open.bigmodel.cn/api/paas/v4"
#
# [[llm.models]]
# provider = "deepseek"
# model = "deepseek-chat"
# api_key_env = "DEEPSEEK_API_KEY"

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
# The section is OPTIONAL and defaults to auto_compact=0.75 / blocking=0.9
# when omitted. Compression is never silently disabled.
# summary_llm_attempt_timeout_secs bounds each of the two streamed summary-LLM
# attempts (default 600) — raise it for slow models/gateways, and keep it above
# the streaming read deadlines.
# [compact]
# auto_compact_ratio = 0.75
# summary_llm_attempt_timeout_secs = 600

# Tracing (common configuration)
[trace]
storage_backend = "moirai-sqlite"
db_path = "~/.xiaoo/traces.db"

# Skills (common configuration)
[skills]
dirs = ["~/.xiaoo/skills"]

# Hooker (common configuration). `default` accepts only "all" (default) or "none".
[hooker]
default = "all"

# TUI-specific configuration

# TUI options
[tui]
agent_order = ["core", "code-reviewer", "test-generator"]
redact_secrets_display = false

# Remote TUI configuration (optional)
[tui.remote]
url = "http://192.168.1.100:18080"
bearer_token_env = "XIAOO_REMOTE_TOKEN"
auto_connect = false

# LSP configuration (disabled unless enabled = true)
[lsp]
enabled = true
disabled_servers = []

# Add custom LSP server (extensions are BARE, never globs)
[[lsp.extra_servers]]
id = "lua-language-server"
extensions = ["lua"]
command = "lua-language-server"
args = []
root_markers = [".luarc.json"]
language_id = "lua"

# Agent role configuration
[agent.code-reviewer]
description = "Reviews code for best practices"
prompt = "You are a code reviewer."
max_turns = 8

[agent.code-reviewer.tools]
file_write = false
file_edit = false

[agent.test-generator]
description = "Generates comprehensive test cases"
prompt = "You are a test generator."

[agent.test-generator.tools]
bash = true
file_read = true
file_write = true

# Agent identity list (sender ids; entries carry ONLY the id field —
# stray keys are silently ignored, see the [agents] section above)
[agents]
default_agent_id = "main"

[[agents.list]]
id = "main"
```

---

## TUI Startup

```bash
# Local mode
xiaoo

# Use specific configuration file
xiaoo --config /path/to/config.toml

# Use a specific MCP config file
xiaoo --mcp-config /path/to/.mcp.json

# Show usage
xiaoo --help
```

The TUI argument parser accepts **only** `--config` / `-c`, `--mcp-config`,
`--help` / `-h`. **Any other argument is rejected** with
`unsupported argument "..."` and a non-zero exit — in particular
`xiaoo --debug` does **not** exist and fails
(`apps/endside/src/main.rs`).

`--config` / `-c` > `XIAOO_CONFIG` > platform default
(`~/.config/xiaoo/config.toml`, or `%APPDATA%\xiaoo\config.toml` on Windows)
is resolved by the shared `xiaoo_shared::config` module, the same one used by
CLI and Daemon. A missing file named by `--config` or `XIAOO_CONFIG` is an
error; only a missing platform-default config skips the file-backed load
(bootstrap then reports `config file not found`).

---

## FAQ

### Q: What configurations does TUI support?

**A**: TUI supports:
- ✅ Common configurations it actually parses: llm (including the
  `[[llm.models]]` ordered array form), subagent, skills, trace, hooker
- ✅ `[compact]` — honored by the TUI since it gained a `compact` field
  (`apps/endside/src/support/config.rs`); the resolver builds the
  compression pipeline from it
- ✅ TUI-specific configurations (`tui`, `tui.remote`, `lsp`, `agent`, `agents`)

### Q: How do multiple model connections (`[[llm.models]]`) work in the TUI?

**A**: The **first entry is the active one**; the rest stay dormant until
switched to via the `/models` command (a quick offline switch dialog over
the configured entries; `/connect` remains the live browse-and-connect
flow). The array form is mutually exclusive with
the flat `llm.provider` / `llm.model` / `llm.api_key_env` / `llm.api_base` /
header keys and with the daemon-owned `llm.profiles` / `llm.active_profile`
— a mixed config fails at startup with a hard error naming the
conflicting keys (the same mix the daemon rejects). `/connect` persists
through **match-or-insert** rules: an
already-present entry is promoted to index 0 untouched, a new selection is
inserted at index 0 (headers inherited only on an unchanged endpoint), and
the remaining entries keep their relative order — the file always stays in
pure array form, never leaking flat connection keys (unless the
daemon-owned `llm.profiles` guard keeps the flat form). Section-level keys
(`max_tokens`, `reasoning_effort`, `kvcache_*`) apply to every entry. See
[Configuration File Guide](./config_file_guide.md).

### Q: What's the difference between Agent and Subagent?

**A**:
- **Agent**: Multi-role switching (Tab key), TUI-specific, for different personalities
- **Subagent**: Task delegation (spawn_subagent), supported in all modes, for specialized division of labor

Detailed explanation: [custom_agent.md](./custom_agent.md)

### Q: How to configure LSP diagnostics?

**A**:
- **Disabled by default** — you must set `enabled = true` under `[lsp]` to turn it on
- Built-in servers are auto-detected once LSP is enabled
- Can add custom LSP servers (`extensions` must be bare extensions, not globs)
- Can disable specific servers

### Q: How to use Remote TUI?

**A**:
1. Configure daemon side bearer auth
2. Configure TUI side remote URL and token
3. In TUI, input `/remote <url>` or set `auto_connect = true`

Detailed instructions: [remote_tui.md](./remote_tui.md)

### Q: Can I remap the keyboard shortcuts?

**A**: No. The editing chords (`Ctrl+A/E/B/F`, `Alt+B/F`, `Ctrl+D/W/U/K`), the
submit/newline keys, history keys, and copy/cut chords are hard-coded with no
configuration surface (`apps/endside/src/input/core.rs`,
`apps/endside/src/input/event_key.rs`). Adding a keymap is a known gap,
not a configuration option.

---

## Known Gaps

- **No configurable keymap.** Keybindings cannot be changed via configuration;
  there is no keymap table and no validation layer
  (`apps/endside/src/input/core.rs`).
- **`lsp.extra_servers.extensions` silently ignores globs.** A wildcard entry
  never matches and produces no warning (`crates/lsp/src/manager.rs`).
- **Unknown tool names in `[agent.<name>.tools]` are silently skipped.** The
  config structs do not use `deny_unknown_fields`, so a typo such as
  `read = true` (instead of `file_read = true`) is accepted and ignored
  (`apps/serverside/src/daemon_runtime.rs`).
- **Stray keys on `[[agents.list]]` entries are silently ignored.** A leftover
  `workspace_dir` or a daemon-style `profile_id` is accepted and dropped on
  the next TUI config rewrite (see the `[agents]` section).

---

## Reference Links

- **Common Configuration**: [config_file_guide.md](./config_file_guide.md)
- **Agent Role Development**: [custom_agent.md](./custom_agent.md)
- **Remote TUI**: [remote_tui.md](./remote_tui.md)
- **Skills Usage**: [skill_usage.md](./skill_usage.md)
- **Plugins Configuration**: [plugins.md](./plugins.md)
- **Quick Start**: [README.md](../README.md)
