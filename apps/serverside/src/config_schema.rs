use serde_json::{json, Value};

use crate::daemon_config::{MCP_REAPER_INTERVAL_DEFAULT_SECS, MCP_TIMEOUT_DEFAULT_SECS};
use crate::httpserver::rate_limit::{
    DEFAULT_RATE_LIMIT_BURST, DEFAULT_RATE_LIMIT_ENABLED, DEFAULT_RATE_LIMIT_REQUESTS_PER_SECOND,
};
use xiaoo_shared::backend::DEFAULT_MAX_SANDBOX_CNT;
use xiaoo_shared::config::defaults as config_defaults;
use xiaoo_shared::gateway::memory_automation::{
    DEFAULT_CONTEXT_MESSAGES, DEFAULT_MAX_RETRIES, DEFAULT_QUEUE_CAPACITY, DEFAULT_QUEUE_PATH,
    DEFAULT_RECALL_TOKEN_BUDGET, DEFAULT_RECALL_TOP_K, DEFAULT_RETRY_BACKOFF_MS,
};
use xiaoo_shared::hook_support::DEFAULT_MAX_PROMPT_CHAIN_DEPTH;
use xiaoo_shared::mcp_support::DEFAULT_TIMEOUT_MS;

pub const CONFIG_SCHEMA_VERSION: u32 = 1;

pub fn config_schema() -> Value {
    json!({
        "schema_version": CONFIG_SCHEMA_VERSION,
        "config_format": "toml",
        "sections": [
            section("llm", "模型", "object", &[
                field("active_profile", "string", false),
                field("request_header", "string_map", false),
                field("request_header_env", "string_map", false),
            ]),
            section("llm.models[]", "模型条目", "array", &[
                field("provider", "string", true),
                field("model", "string", true),
                field("api_base", "url", false),
                secret_field("api_key_env"),
                field("request_header", "string_map", false),
                field("request_header_env", "string_map", false),
            ]),
            section("llm.profiles.*", "模型 Profile", "map", &[
                field_default("enabled", "boolean", false, json!(true)),
                field("provider", "string", true),
                field("model", "string", true),
                field("api_base", "url", false),
                secret_field("api_key_env"),
                field("request_header", "string_map", false),
                field("request_header_env", "string_map", false),
                field("context_window", "integer", false),
                field("max_tokens", "integer", false),
                enum_field("reasoning_effort", &["default", "off", "high", "max"]),
                field_default("kvcache_enabled", "boolean", false, json!(false)),
                field_default("kvcache_debug_enabled", "boolean", false, json!(false)),
            ]),
            section("channels", "渠道", "object", &[
                field_default("interaction_timeout_secs", "integer", false, json!(config_defaults::DEFAULT_INTERACTION_TIMEOUT_SECS)),
            ]),
            section("channels.feishu", "飞书", "object", &[
                field_default("enabled", "boolean", false, json!(false)),
                enum_field("transport", &["webhook", "websocket"]),
                field("channel_instance_id", "string", false),
                field("app_id", "string", false),
                secret_field("app_secret_env"),
                field("verification_token", "secret", false),
                field_default("base_url", "url", false, json!(config_defaults::DEFAULT_FEISHU_BASE_URL)),
            ]),
            section("channels.telegram", "Telegram", "object", &[
                field_default("enabled", "boolean", false, json!(false)),
                field("channel_instance_id", "string", false),
                enum_field("transport", &["webhook", "polling"]),
                secret_field("bot_token_env"),
                field("webhook_secret_token", "secret", false),
                field("bot_username", "string", false),
                field_default("base_url", "url", false, json!(config_defaults::DEFAULT_TELEGRAM_BASE_URL)),
                field_default("polling_timeout_secs", "integer", false, json!(config_defaults::DEFAULT_TELEGRAM_POLLING_TIMEOUT_SECS)),
                field_default("polling_limit", "integer", false, json!(config_defaults::DEFAULT_TELEGRAM_POLLING_LIMIT)),
            ]),
            section("http", "HTTP", "object", &[
                field("bearer_token", "secret", false),
                secret_field("bearer_token_env"),
                field("allowed_origins", "string_array", false),
            ]),
            section("http.rate_limit", "HTTP 限流", "object", &[
                field_default("enabled", "boolean", false, json!(DEFAULT_RATE_LIMIT_ENABLED)),
                field_default("requests_per_second", "integer", false, json!(DEFAULT_RATE_LIMIT_REQUESTS_PER_SECOND)),
                field_default("burst", "integer", false, json!(DEFAULT_RATE_LIMIT_BURST)),
            ]),
            section("http.rate_limit.routes.*", "路由限流", "map", &[
                field_default("requests_per_second", "integer", false, json!(DEFAULT_RATE_LIMIT_REQUESTS_PER_SECOND)),
                field_default("burst", "integer", false, json!(DEFAULT_RATE_LIMIT_BURST)),
            ]),
            section("http.dashboard", "Dashboard", "object", &[
                field_default("enabled", "boolean", false, json!(true)),
                field_default("host", "string", false, json!(config_defaults::DEFAULT_DASHBOARD_HOST)),
                field_default("port", "integer", false, json!(config_defaults::DEFAULT_DASHBOARD_PORT)),
            ]),
            section("agents", "Agent 实例", "object", &[
                field("default_agent_id", "string", false),
            ]),
            section("agents.list[]", "Agent 实例项", "array", &[
                field("id", "string", true),
                field_default("default", "boolean", false, json!(false)),
                field("workspace", "path", false),
                field("profile_id", "string", false),
                field("system_prompt", "multiline", false),
            ]),
            section("agent.*", "Agent 角色", "map", &[
                field("description", "string", false),
                field("prompt", "multiline", false),
                field("max_turns", "integer", false),
                field("tools", "boolean_map", false),
            ]),
            section("subagent.*", "Subagent 角色", "map", &[
                field("description", "string", false),
                field("prompt", "multiline", false),
                field("max_turns", "integer", false),
                field("tools", "boolean_map", false),
            ]),
            section("skills", "Skills", "object", &[
                field("dirs", "path_array", false),
                field("allow_scripts", "boolean", false),
                field("disabled", "string_array", false),
            ]),
            section("hooker", "Hooks", "object", &[
                enum_field("default", &["all", "none"]),
                field("enabled", "string_array", false),
                field("disabled", "string_array", false),
                field("policies", "json_map", false),
                field("plugins", "path_array", false),
                field_default("max_prompt_chain_depth", "integer", false, json!(DEFAULT_MAX_PROMPT_CHAIN_DEPTH)),
            ]),
            section("mcp.servers[]", "MCP Client", "array", &[
                field("name", "string", true),
                enum_field("transport", &["stdio", "sse", "streamable_http"]),
                field("command", "string", false),
                field("args", "string_array", false),
                field("env", "string_map", false),
                field("url", "url", false),
                secret_field("bearer_token_env"),
                field("agent_id", "string", false),
                field("headers", "string_map", false),
                field_default("enabled", "boolean", false, json!(true)),
                field_default("timeout_ms", "integer", false, json!(DEFAULT_TIMEOUT_MS)),
                field("effect", "effect", false),
            ]),
            section("mcp_server", "MCP Server", "object", &[
                field_default("enabled", "boolean", false, json!(false)),
                field_default("idle_timeout_secs", "integer", false, json!(MCP_TIMEOUT_DEFAULT_SECS)),
                field_default("session_keepalive_secs", "integer", false, json!(MCP_TIMEOUT_DEFAULT_SECS)),
                field_default("reaper_interval_secs", "integer", false, json!(MCP_REAPER_INTERVAL_DEFAULT_SECS)),
                field("allowed_origins", "string_array", false),
            ]),
            section("mcp_server.chatbot", "MCP Chatbot", "object", &[
                secret_field("bearer_token_env"),
                field("workspace", "path", false),
            ]),
            section("mcp_server.agent", "MCP Agent", "object", &[
                secret_field("bearer_token_env"),
                field("agent_role", "string", false),
            ]),
            section("lsp", "LSP", "object", &[
                field_default("enabled", "boolean", false, json!(false)),
                field("disabled_servers", "string_array", false),
            ]),
            section("lsp.extra_servers[]", "自定义 LSP", "array", &[
                field("id", "string", true),
                field("extensions", "string_array", true),
                field("command", "string", true),
                field("args", "string_array", false),
                field("root_markers", "string_array", true),
                field("language_id", "string", true),
            ]),
            section("compact", "上下文压缩", "object", &[
                field("auto_compact_ratio", "number", false),
                field("blocking_ratio", "number", false),
                field("summary_max_tokens", "integer", false),
                field("summary_preserve_tail", "integer", false),
                field("summary_llm_max_tokens", "integer", false),
                field("summary_llm_attempt_timeout_secs", "integer", false),
            ]),
            section("memory_automation", "长期记忆", "object", &[
                field_default("enabled", "boolean", false, json!(false)),
                field("server", "string", false),
                field_default("recall_top_k", "integer", false, json!(DEFAULT_RECALL_TOP_K)),
                field_default("recall_token_budget", "integer", false, json!(DEFAULT_RECALL_TOKEN_BUDGET)),
                field_default("context_messages", "integer", false, json!(DEFAULT_CONTEXT_MESSAGES)),
                field_default("queue_path", "path", false, json!(DEFAULT_QUEUE_PATH)),
                field_default("queue_capacity", "integer", false, json!(DEFAULT_QUEUE_CAPACITY)),
                field_default("max_retries", "integer", false, json!(DEFAULT_MAX_RETRIES)),
                field_default("retry_backoff_ms", "integer", false, json!(DEFAULT_RETRY_BACKOFF_MS)),
                field("allowed_agent_roles", "string_array", false),
            ]),
            section("server.operation_backend", "运行后端", "object", &[
                field("kind", "string", false),
                field("options", "json", false),
            ]),
            section("cron", "Cron", "object", &[
                field("jobs_dir", "path", false),
                field_default("max_concurrent_jobs", "integer", false, json!(config_defaults::DEFAULT_CRON_MAX_CONCURRENT_JOBS)),
                field_default("default_timeout_secs", "integer", false, json!(config_defaults::DEFAULT_CRON_TIMEOUT_SECS)),
            ]),
            section("trace", "追踪", "object", &[
                enum_field("storage_backend", &["moirai-sqlite", "stdout", "noop"]),
                field("db_path", "path", false),
            ]),
            section("paths", "路径", "object", &[
                field("data_dir", "path", false),
            ]),
            section("vault", "Vault", "object", &[
                field_default("enabled", "boolean", false, json!(false)),
                field_default("use_sdf", "boolean", false, json!(false)),
            ]),
            section("tui.remote", "TUI 远程", "object", &[
                field("url", "url", false),
                secret_field("bearer_token_env"),
                field_default("auto_connect", "boolean", false, json!(false)),
            ]),
            section("tui", "TUI", "object", &[
                field("agent_order", "string_array", false),
            ]),
            section("sandbox", "沙箱全局设置", "external", &[
                field_default("max_sandbox_cnt", "integer", false, json!(DEFAULT_MAX_SANDBOX_CNT)),
            ]),
            section("cron.jobs[]", "Cron 任务", "external", &[
                field("name", "string", true),
                field("description", "string", false),
                field("cron", "string", true),
                field("prompt", "multiline", true),
                field("agent_role", "string", false),
                field("timeout_secs", "integer", false),
                field_default("enabled", "boolean", false, json!(true)),
                field_default("max_retries", "integer", false, json!(config_defaults::DEFAULT_CRON_MAX_RETRIES)),
                field_default("retry_delay_secs", "integer", false, json!(config_defaults::DEFAULT_CRON_RETRY_DELAY_SECS)),
            ]),
        ]
    })
}

fn section(path: &str, title: &str, kind: &str, fields: &[Value]) -> Value {
    json!({
        "path": path,
        "title": title,
        "kind": kind,
        "fields": fields,
        "apply": "restart_daemon",
    })
}

fn field(name: &str, field_type: &str, required: bool) -> Value {
    json!({ "name": name, "type": field_type, "required": required })
}

fn field_default(name: &str, field_type: &str, required: bool, default: Value) -> Value {
    json!({
        "name": name,
        "type": field_type,
        "required": required,
        "default": default,
    })
}

fn enum_field(name: &str, values: &[&str]) -> Value {
    json!({
        "name": name,
        "type": "enum",
        "required": false,
        "values": values,
    })
}

fn secret_field(name: &str) -> Value {
    json!({
        "name": name,
        "type": "secret_env",
        "required": false,
        "secret": true,
    })
}

#[cfg(test)]
#[path = "../../../tests/unit/serverside/config_schema_test.rs"]
mod tests;
