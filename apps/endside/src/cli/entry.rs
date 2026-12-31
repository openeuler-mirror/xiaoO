use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::cli::config::{resolve_model, FileConfig};
use crate::cli::{
    build_compression_pipeline, build_llm_provider, resolve_cli_budget, CliConfig, CliEventSink,
};

use super::attach::run_with_attach;
use super::deadline::{
    run_local_turn, RunAbort, TaskDeadline, DEFAULT_TASK_TIMEOUT_SECS, MCP_CLOSE_TIMEOUT,
};
use super::interrupt::CliInterrupt;
use super::json_events::JsonEventSink;
use super::skills::{handle_skill_command, resolve_skills_config_from_file, SkillCommands};
use tokio_util::sync::CancellationToken;

use crate::signal_watch::PROCESS_GROUP_REAP_BUDGET;
use clap::Parser;
use serde_json::Value;
use xiaoo_api::events::LoopEventSink;
use xiaoo_shared::backend::{reap_process_groups_within, ProcessGroupCleanupGuard};
use xiaoo_shared::config::ResolvedConfigPath;
use xiaoo_shared::gateway::{
    session_record::SubagentRoleRecord, AppBootstrap, AppTurnRequest, GatewayEntryContext,
    HostedSessionRuntimeConfig, HostedSessionRuntimeResolver, InMemorySessionStore,
    LlmRuntimeConfig, McpMemoryAutomation, ReaperPolicy, SessionRuntimeBindings,
    SessionRuntimeDescriptor, SessionRuntimeResolver, SessionStore, TurnMemoryAutomation,
    TurnOutcome,
};

use xiaoo_api::chat::AgentId;
use xiaoo_api::chat::FeatureFlags;
use xiaoo_api::chat::ReasoningEffort;
use xiaoo_api::chat::{HookerDefaultMode, HookerRegistryConfig};
use xiaoo_api::runtime::DEFAULT_MAX_TURNS;

const DEFAULT_SYSTEM_PROMPT: &str = include_str!("../prompts/cli_default_system_prompt.txt");
#[derive(Parser)]
#[command(name = "xiaoo --cli", about = "XiaoO AgentLoop CLI")]
struct Args {
    /// Path to config file (default: ~/.config/xiaoo/config.toml)
    #[arg(long, global = true)]
    config: Option<String>,

    /// Path to standard MCP JSON config (default discovery uses .mcp.json)
    #[arg(long, global = true)]
    mcp_config: Option<PathBuf>,

    /// Show intermediate results (turns, tool calls, tokens)
    #[arg(long, global = true)]
    debug: bool,

    /// Show version number
    #[arg(short = 'v', long = "version", global = true, action = clap::ArgAction::SetTrue)]
    version: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(clap::Subcommand)]
// The `Run` variant carries every `run` flag inline (271 bytes vs 50 for the
// next largest). The usual remedy — boxing the variant payload — is not
// available here: `clap::Subcommand`'s derive requires the inner type to
// implement `Subcommand`/`Args` itself, and `clap_derive` has no support for
// unwrapping `Box<T>`, so `Run(Box<RunArgs>)` does not compile. Shrinking the
// fields (`Option<Box<str>>` and friends) would only trade a few bytes on a
// one-shot stack value for unidiomatic CLI plumbing.
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Run a single prompt through the AgentLoop
    Run {
        /// The prompt to send to the agent (piped stdin is appended on a new line)
        #[arg(short, long, num_args = 1..)]
        prompt: Vec<String>,

        /// LLM provider (overrides config file)
        #[arg(long)]
        provider: Option<String>,

        /// Model name (overrides config file)
        #[arg(long)]
        model: Option<String>,

        /// API key (overrides config file / env)
        #[arg(long)]
        api_key: Option<String>,

        /// Custom API base URL (overrides config file)
        #[arg(long)]
        api_base: Option<String>,

        /// System prompt
        #[arg(
            long,
            default_value_t = DEFAULT_SYSTEM_PROMPT.trim_end_matches(['\r', '\n']).to_string()
        )]
        system: String,

        /// Max turns per agent loop invocation (0 = unlimited; unset = engine default; ignored with --attach)
        #[arg(
            long,
            long_help = format!(
                "Max turns per agent loop invocation.\n\n\
                 0 = unlimited. Unset uses the engine default ({}). Accepted but ignored \
                 with --attach: the daemon's session and agent-role configuration decides \
                 the turn limit.",
                DEFAULT_MAX_TURNS
            )
        )]
        max_turns: Option<u32>,

        /// Context window in tokens (overrides [llm].context_window)
        #[arg(long, alias = "context-limit-tokens", value_parser = clap::value_parser!(u32).range(1..), conflicts_with = "attach")]
        context_window: Option<u32>,

        /// Maximum tokens per completion (overrides [llm].max_tokens)
        #[arg(long, alias = "max-output-tokens", value_parser = clap::value_parser!(u32).range(1..), conflicts_with = "attach")]
        max_tokens: Option<u32>,

        /// Overall task deadline in seconds, including startup, tools, and all turns
        #[arg(long = "timeout", default_value_t = DEFAULT_TASK_TIMEOUT_SECS, value_parser = clap::value_parser!(u64).range(1..))]
        timeout_secs: u64,

        /// Disable tool execution
        #[arg(long)]
        no_tools: bool,

        /// Restrict to a comma-separated allowlist of tools
        #[arg(long, value_delimiter = ',')]
        tools: Option<Vec<String>>,

        /// Reasoning effort: default, off, high, or max
        #[arg(long, value_parser = clap::value_parser!(ReasoningEffort))]
        reasoning_effort: Option<ReasoningEffort>,

        /// Output format for results
        #[arg(long, value_parser = clap::value_parser!(OutputFormat), default_value = "default")]
        format: OutputFormat,

        /// Human-readable session title
        #[arg(long)]
        title: Option<String>,

        /// Resume an existing session by ID
        #[arg(short, long)]
        session: Option<String>,

        /// Agent ID to use for this run
        #[arg(long)]
        agent: Option<String>,

        /// Attach to a running daemon at the given URL instead of running locally
        #[arg(long)]
        attach: Option<String>,
    },
    /// Start a local daemon server
    Serve {
        /// Port to listen on
        #[arg(long, default_value_t = xiaoo_shared::config::defaults::DEFAULT_DAEMON_PORT)]
        port: u16,

        /// Hostname to bind
        #[arg(long, default_value = xiaoo_shared::config::defaults::DEFAULT_DAEMON_HOST)]
        hostname: String,
    },
    /// Export a session transcript from a running daemon
    Export {
        /// ID of the session to export
        session_id: String,
        /// Port of the running daemon
        #[arg(long, default_value_t = xiaoo_shared::config::defaults::DEFAULT_DAEMON_PORT)]
        port: u16,
        /// Optional client id for lease verification (when the daemon enforces session leases)
        #[arg(long)]
        client_id: Option<String>,
    },
    /// Inspect resolved configuration and internal state
    Debug {
        #[command(subcommand)]
        command: DebugCommands,
    },
    /// Manage skills
    Skill {
        #[command(subcommand)]
        command: SkillCommands,
    },
}

#[derive(clap::Subcommand)]
enum DebugCommands {
    /// Show resolved configuration
    Config,
}

#[derive(clap::ValueEnum, Clone, Debug, PartialEq)]
pub(super) enum OutputFormat {
    /// Human-readable text output
    Default,
    /// Machine-readable JSON output (one event object per line)
    Json,
}

pub async fn run_cli_from_args<I, T>(args: I)
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let _cleanup_guard = ProcessGroupCleanupGuard;

    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .try_init();

    let args = Args::parse_from(args);
    let debug = args.debug;

    if args.version {
        crate::build_identity::print_version(false);
        std::process::exit(0);
    }

    let config_path = match FileConfig::resolve_path(args.config.as_deref()) {
        Ok(resolved) => Some(resolved),
        Err(error) => {
            // `resolve_config_path` only fails after `--config` and
            // `XIAOO_CONFIG` were absent and no platform config directory can
            // be resolved. Pure-argument CLI invocations must still work.
            eprintln!("[config] {error}");
            None
        }
    };
    let mcp_config_path = args.mcp_config;

    // `--config` / `XIAOO_CONFIG` must name an existing file for every
    // subcommand, including those that do not read the file themselves.
    if let Some(config_path) = config_path.as_ref() {
        if let Err(error) = FileConfig::ensure_resolved_present(config_path) {
            let config_error_format = match &args.command {
                Some(Command::Run { format, .. }) => Some(format.clone()),
                _ => None,
            };
            if let Some(format) = config_error_format {
                exit_run_error(error, format == OutputFormat::Json);
            }
            eprintln!("[config] {error}");
            std::process::exit(1);
        }
    }

    match args.command {
        None => {
            eprintln!("error: 'xiaoo' requires a subcommand but one was not provided");
            eprintln!("  [subcommands: run, serve, export, debug, skill, help]");
            std::process::exit(1);
        }
        Some(Command::Run {
            prompt,
            provider,
            model,
            api_key,
            api_base,
            system,
            max_turns,
            context_window,
            max_tokens,
            timeout_secs,
            no_tools,
            tools,
            reasoning_effort,
            format,
            title,
            session,
            agent,
            attach,
        }) => {
            // Signal listeners are process-wide, so only `run` installs them.
            let interrupt = CliInterrupt::spawn(format == OutputFormat::Json);
            let deadline = TaskDeadline::new(timeout_secs)
                .unwrap_or_else(|error| exit_run_error(error, format == OutputFormat::Json));
            let prompt = deadline
                .run(&interrupt, async move {
                    tokio::task::spawn_blocking(move || {
                        let stdin = std::io::stdin();
                        resolve_prompt(&prompt, stdin.is_terminal(), &mut stdin.lock())
                    })
                    .await
                    .map_err(|error| format!("Failed to read prompt: {error}"))?
                })
                .await
                .and_then(|result| result.map_err(RunAbort::Error))
                .unwrap_or_else(|abort| exit_abort(abort, format == OutputFormat::Json));
            let session_title = title.or_else(|| generate_title_from_prompt(&prompt));
            let target = RunOnceTarget {
                session,
                agent,
                deadline,
                interrupt,
            };
            if let Some(url) = attach {
                run_with_attach(
                    &url,
                    prompt,
                    format,
                    session_title,
                    target,
                    config_path.as_ref().map(|resolved| resolved.path.as_path()),
                )
                .await;
                return;
            }
            if let Some(resolved) = config_path.as_ref() {
                if let Err(error) = xiaoo_shared::llm_secrets::init_llm_secrets(&resolved.path) {
                    eprintln!(
                        "Failed to initialize LLM secrets from {}: {}",
                        resolved.path.display(),
                        error
                    );
                    std::process::exit(1);
                }
            }
            let mut file_cfg = match config_path.as_ref() {
                Some(resolved) => FileConfig::try_load_resolved(resolved, debug)
                    .unwrap_or_else(|error| exit_run_error(error, format == OutputFormat::Json)),
                None => FileConfig::default(),
            };
            let (llm, api_key) = resolve_model(
                file_cfg.llm.take().unwrap_or_default(),
                provider,
                model,
                api_base,
                api_key,
            )
            .unwrap_or_else(|error| exit_run_error(error, format == OutputFormat::Json));
            if let Some(limit) = llm.rate_limit {
                xiaoo_api::llm::apply_global_settings(limit.settings.into());
            }

            let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let skills_config = resolve_skills_config_from_file(&file_cfg, &workspace);
            let toml_source = config_path
                .as_ref()
                .map(|resolved| resolved.path.as_path())
                .unwrap_or_else(|| Path::new("config.toml"));
            let mcp_servers = match file_cfg.resolve_mcp_servers(
                mcp_config_path.as_deref(),
                &workspace,
                dirs::home_dir().as_deref(),
                toml_source,
            ) {
                Ok(servers) => servers,
                Err(error) => {
                    eprintln!("Failed to load MCP config: {error}");
                    std::process::exit(1);
                }
            };

            let config = CliConfig {
                provider: llm.provider.unwrap_or_default(),
                model: llm.model.unwrap_or_default(),
                api_key,
                api_key_env: llm.api_key_env,
                api_base: llm.api_base,
                request_headers: llm.request_headers,
                trace: file_cfg
                    .trace
                    .clone()
                    .unwrap_or_else(|| Value::Object(serde_json::Map::new())),
                system_prompt: system,
                max_turns,
                context_limit_tokens: context_window,
                file_context_window: llm.context_window,
                max_output_tokens: max_tokens,
                turn_max_tokens: llm.max_tokens,
                enable_tools: !no_tools,
                visible_tools: tools.filter(|t| !t.is_empty()),
                reasoning_effort: reasoning_effort
                    .or(llm.reasoning_effort)
                    .unwrap_or_default(),
                kvcache_enabled: llm.kvcache_enabled.unwrap_or(false),
                kvcache_debug_enabled: llm.kvcache_debug_enabled.unwrap_or(false),
                compact: file_cfg.compact.unwrap_or_default(),
                hooker: file_cfg.hooker.clone().unwrap_or(HookerRegistryConfig {
                    default: HookerDefaultMode::None,
                    ..HookerRegistryConfig::default()
                }),
                operation_backend: file_cfg.operation_backend.clone(),
                skills_config,
                subagent: file_cfg.subagent.clone(),
                mcp_servers,
                memory_automation: file_cfg.memory_automation.clone(),
            };

            run_once(
                config,
                prompt,
                debug,
                format,
                session_title,
                target,
                toml_source,
            )
            .await;
        }
        Some(Command::Serve { port, hostname }) => {
            handle_serve_command(
                port,
                hostname,
                config_path.as_ref(),
                mcp_config_path.as_deref(),
            )
            .await;
        }
        Some(Command::Export {
            session_id,
            port,
            client_id,
        }) => {
            handle_export_command(session_id, port, client_id).await;
        }
        Some(Command::Debug { command }) => {
            handle_debug_command(command, config_path.as_ref(), debug);
        }
        Some(Command::Skill { command }) => {
            handle_skill_command(command, config_path.as_ref());
        }
    }
}

fn resolve_prompt(
    prompt: &[String],
    stdin_is_terminal: bool,
    stdin: &mut impl Read,
) -> Result<String, String> {
    let mut text = prompt.join(" ");
    if !stdin_is_terminal {
        let mut piped = String::new();
        stdin
            .read_to_string(&mut piped)
            .map_err(|error| format!("Failed to read prompt from stdin: {error}"))?;
        if !text.is_empty() && !piped.is_empty() {
            text.push('\n');
        }
        text.push_str(&piped);
    }
    Ok(text)
}

pub(super) struct RunOnceTarget {
    pub(super) session: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) deadline: TaskDeadline,
    pub(super) interrupt: CliInterrupt,
}

async fn run_once(
    config: CliConfig,
    prompt: String,
    debug: bool,
    format: OutputFormat,
    title: Option<String>,
    target: RunOnceTarget,
    config_path: &Path,
) {
    let RunOnceTarget {
        session,
        agent,
        deadline,
        interrupt,
    } = target;
    if debug {
        eprintln!(
            "[config] provider={}, model={}, max_turns={:?}, format={:?}",
            config.provider, config.model, config.max_turns, format
        );
        if let Some(title) = &title {
            eprintln!("[config] title={}", title);
        }
        if let Some(session) = &session {
            eprintln!("[config] session={}", session);
        }
        if let Some(agent) = &agent {
            eprintln!("[config] agent={}", agent);
        }
    }

    // 1. LLM provider (shared with compression pipeline)
    let llm_provider = match build_llm_provider(
        &config,
        Some(agent.clone().unwrap_or_else(|| "defaultagent".into())),
    ) {
        Ok(p) => p,
        Err(e) => {
            exit_run_error(
                format!("Failed to create LLM provider: {e}"),
                format == OutputFormat::Json,
            );
        }
    };

    let budget = deadline
        .run(
            &interrupt,
            resolve_cli_budget(&config, &llm_provider, config_path),
        )
        .await
        .and_then(|result| result.map_err(RunAbort::Error))
        .unwrap_or_else(|abort| exit_abort(abort, format == OutputFormat::Json));
    let total_budget = budget.token_budget.total_budget;
    let llm_provider = Arc::new(llm_provider.with_turn_max_tokens(budget.max_tokens));

    // 2. Compression pipeline
    let compression_pipeline = match build_compression_pipeline(&config, &llm_provider) {
        Ok(p) => p,
        Err(e) => {
            exit_run_error(
                format!("Failed to build compression pipeline: {e}"),
                format == OutputFormat::Json,
            );
        }
    };

    // 3. Session runtime config
    let runtime_config = HostedSessionRuntimeConfig {
        descriptor: SessionRuntimeDescriptor {
            agent_id: AgentId(agent.clone().unwrap_or_else(|| "defaultagent".into())),
            model: config.model.clone(),
            llm: Some(LlmRuntimeConfig {
                profile_id: None,
                provider: Some(config.provider.clone()),
                model: Some(config.model.clone()),
                api_base: config.api_base.clone(),
                api_key_env: config.api_key_env.clone(),
                api_key: None,
                reasoning_effort: Some(config.reasoning_effort),
            }),
            system_prompt: config.system_prompt.clone(),
            feature_flags: FeatureFlags {
                tool_execution: config.enable_tools,
                kvcache_enabled: config.kvcache_enabled,
                kvcache_debug_enabled: config.kvcache_debug_enabled,
                ..FeatureFlags::default()
            },
            token_budget: budget.token_budget,
            workspace_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            max_turns: config.max_turns,
            subagent_roles: config
                .subagent
                .iter()
                .map(|(role_id, cfg)| {
                    (
                        role_id.clone(),
                        SubagentRoleRecord {
                            role_id: role_id.clone(),
                            description: cfg.description.clone(),
                            prompt: cfg.prompt.clone(),
                            max_turns: cfg.max_turns,
                            tools: cfg.tools.clone(),
                        },
                    )
                })
                .collect(),
        },
        trace: config.trace.clone(),
        provider: config.provider.clone(),
        model: config.model.clone(),
        api_key: config.api_key.clone(),
        api_key_env: config.api_key_env.clone(),
        api_base: config.api_base.clone(),
        request_headers: Default::default(),
        visible_tool_names: if !config.enable_tools {
            Some(Vec::new())
        } else {
            config.visible_tools.clone()
        },
        compression_pipeline: Some(compression_pipeline),
        compact: None,
        llm_provider: Some(llm_provider),
        hooker: config.hooker.clone(),
        lsp_registry: None,
        operation_backend: config.operation_backend.clone(),
        skills_config: config.skills_config.clone(),
        subagent_roles: config
            .subagent
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    xiaoo_shared::gateway::SubagentRoleConfigEntry {
                        description: v.description.clone(),
                        prompt: v.prompt.clone(),
                        max_turns: v.max_turns,
                        tools: v.tools.clone(),
                    },
                )
            })
            .collect(),
        mcp_servers: config.mcp_servers.clone(),
        memory_automation: config.memory_automation.clone(),
    };

    // 4. JSON progress callbacks share one writer and call-id registry.
    let session_id = session.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let json_sink = (format == OutputFormat::Json).then(|| {
        Arc::new(JsonEventSink::new(
            session_id.clone(),
            agent.clone().unwrap_or_else(|| "defaultagent".into()),
            debug,
        ))
    });
    let loop_event_sink: Option<Arc<dyn LoopEventSink>> = match &json_sink {
        Some(sink) => Some(sink.clone()),
        None => debug.then(|| Arc::new(CliEventSink::new()) as Arc<dyn LoopEventSink>),
    };
    let cancel = CancellationToken::new();
    let bindings = SessionRuntimeBindings {
        compact: None,
        checkpoint_driver: None,
        loop_event_sink,
        tool_event_sink: json_sink.map(|sink| sink as Arc<dyn xiaoo_api::events::ToolEventSink>),
        interaction_handle: None,
        channel_file_sender: None,
        pending_user_messages: None,
        cancel_token: Some(cancel.clone()),
    };

    // 5. Bootstrap gateway
    let store: Arc<dyn SessionStore> = Arc::new(InMemorySessionStore::default());
    let memory_automation = match deadline
        .run(
            &interrupt,
            McpMemoryAutomation::connect(config.memory_automation.clone(), &config.mcp_servers),
        )
        .await
        .unwrap_or_else(|abort| exit_abort(abort, format == OutputFormat::Json))
    {
        Ok(automation) => automation,
        Err(error) => {
            tracing::warn!(error = %error, "memory automation disabled after CLI startup error");
            None
        }
    };
    let memory_automation_for_shutdown = memory_automation.clone();
    let resolver: Arc<dyn SessionRuntimeResolver> =
        Arc::new(HostedSessionRuntimeResolver::new(runtime_config, bindings));
    let deps = match AppBootstrap::from_session_components_with_hooks_and_backend_manager_and_memory_automation(
        store,
        resolver,
        config.hooker.clone(),
        Arc::new(xiaoo_shared::backend::BackendManager::new()),
        memory_automation,
        // No subagent interaction timeout for the local CLI/TUI entry.
        None,
        // One-shot local process: the store dies at exit, so an idle-time
        // reaper could only destroy the live session's record mid-turn.
        ReaperPolicy::Disabled,
    ) {
        Ok(d) => d,
        Err(e) => {
            close_memory_automation(memory_automation_for_shutdown).await;
            exit_run_error(format!("Failed to bootstrap session: {e}"), format == OutputFormat::Json);
        }
    };

    // 6. Turn request uses the same session id as the progress callbacks.
    let request = AppTurnRequest {
        session_id: session_id.clone(),
        entry: GatewayEntryContext::cli(),
        channel: None,
        message_id: None,
        conversation_id: session_id.clone(),
        sender_id: "cli-user".into(),
        text: prompt.clone(),
        channel_instance_id: None,
        channel_identity_prompt: None,
        reply_to_message_id: None,
        root_message_id: None,
        mentions: Vec::new(),
        reasoning_effort: Some(config.reasoning_effort),
        llm: None,
        workspace: None,
        skills: None,
        command_context: None,
        chain_depth: 0,
        // One-shot CLI never opens a session, so it skips the attach-lease
        // protocol and carries no `client_id`. With `XIAOO_ENFORCE_LEASE=on`,
        // use the TUI instead.
        client_id: None,
    };

    // Print session info
    if debug || format == OutputFormat::Json {
        let session_info = serde_json::json!({
            "session_id": session_id,
            "title": title,
            "agent": agent,
            "token_limits": {
                "context_limit_tokens": total_budget,
                "max_output_tokens": budget.max_tokens,
            },
        });
        if format == OutputFormat::Json {
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({
                    "type": "session_start",
                    "data": session_info
                }))
                .unwrap()
            );
            let _ = std::io::stdout().flush();
        } else if debug {
            eprintln!(
                "[session] {}",
                serde_json::to_string_pretty(&session_info).unwrap()
            );
        }
    }

    let turn_started = std::time::Instant::now();
    // 7. Run turn via gateway session service, then explicitly close the
    // session so SessionClosed lifecycle hookers fire in CLI mode as well.
    let turn_result = run_local_turn(
        deadline,
        &interrupt,
        deps.session_service.as_ref(),
        deps.session_control_plane.as_ref(),
        request,
        &cancel,
    )
    .await;
    let duration_ms = turn_started.elapsed().as_millis() as u64;
    close_memory_automation(memory_automation_for_shutdown).await;

    let is_json = format == OutputFormat::Json;
    let result = turn_result.unwrap_or_else(|abort| exit_abort(abort, is_json));
    if is_json {
        println!(
            "{}",
            json_response(&result, &session_id, &config.model, duration_ms)
        );
    } else if !result.raw_reply.is_empty() {
        println!("{}", result.raw_reply);
    }
    let _ = std::io::stdout().flush();
    if stop_reason(&result.outcome).is_some() {
        report_termination(&result.outcome, is_json, RunMode::Local);
        exit_failed_run();
    }
}

/// Best-effort MCP memory-automation shutdown, bounded by [`MCP_CLOSE_TIMEOUT`].
async fn close_memory_automation(automation: Option<Arc<dyn TurnMemoryAutomation>>) {
    let Some(automation) = automation else {
        return;
    };
    match tokio::time::timeout(MCP_CLOSE_TIMEOUT, automation.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("[warn] failed to close MCP memory automation: {error}"),
        Err(_) => eprintln!(
            "[warn] MCP memory automation close timed out after {} seconds",
            MCP_CLOSE_TIMEOUT.as_secs()
        ),
    }
}

fn json_response(
    result: &xiaoo_shared::gateway::AppTurnResult,
    session_id: &str,
    model: &str,
    duration_ms: u64,
) -> Value {
    let counts = |input, output, reasoning, total, read, write| {
        serde_json::json!({
            "input_tokens": input, "output_tokens": output, "reasoning_tokens": reasoning,
            "total_tokens": total,
            "cache_read_tokens": read, "cache_write_tokens": write,
        })
    };
    let usage = &result.total_token_usage;
    let total = counts(
        usage.prompt_tokens as u64,
        usage.visible_completion_tokens() as u64,
        usage.reasoning_tokens as u64,
        usage.total_tokens as u64,
        usage.cached_tokens as u64,
        usage.cache_write_tokens as u64,
    );
    let last = &result.last_token_usage;
    let last = counts(
        last.prompt_tokens as u64,
        last.visible_completion_tokens() as u64,
        last.reasoning_tokens as u64,
        last.total_tokens as u64,
        last.cached_tokens as u64,
        last.cache_write_tokens as u64,
    );
    let mut data = serde_json::json!({
        "raw_reply": result.raw_reply,
        "session_id": session_id,
        "outcome": result.outcome.as_tag(),
        "usage": {
            "input_tokens": usage.prompt_tokens,
            "output_tokens": usage.visible_completion_tokens(),
            "reasoning_tokens": usage.reasoning_tokens,
            "total_tokens": usage.total_tokens,
            "cache_read_tokens": usage.cached_tokens,
            "cache_write_tokens": usage.cache_write_tokens,
            "model": model,
            "duration_ms": duration_ms,
            "token_scope": "agent_task",
            "total": total,
            "last": last,
            "last_stale": result.last_token_usage_stale,
        }
    });
    if let Some(reason) = stop_reason(&result.outcome) {
        data["stop_reason"] = reason.into();
    }
    serde_json::json!({
        "type": "response",
        "data": data,
    })
}

/// `data.stop_reason` of a soft termination; `None` for `complete`.
fn stop_reason(outcome: &TurnOutcome) -> Option<&'static str> {
    match outcome {
        TurnOutcome::Complete => None,
        TurnOutcome::MaxTurnsReached => Some("max_turns"),
        TurnOutcome::BudgetExhausted => Some("max_tokens"),
        TurnOutcome::Cancelled => Some("cancelled"),
    }
}

/// Whose turn limit a `max_turns` diagnostic may point at.
pub(super) enum RunMode {
    /// Local run: `--max-turns` bounds this process's loop.
    Local,
    /// Attached run: the daemon's session and agent-role configuration decides.
    Attach,
}

/// Text-mode diagnostic for a soft termination; JSON mode carries the reason in
/// the response instead.
pub(super) fn report_termination(outcome: &TurnOutcome, is_json: bool, mode: RunMode) {
    if is_json {
        return;
    }
    let hint = match outcome {
        TurnOutcome::Complete => return,
        TurnOutcome::MaxTurnsReached => match mode {
            RunMode::Local => {
                "turn stopped at the maximum turn limit, so the task is incomplete \
                 (raise --max-turns, or pass 0 for unlimited)"
            }
            RunMode::Attach => {
                "turn stopped at the maximum turn limit, so the task is incomplete \
                 (--max-turns does not apply to an attached run; raise the daemon's \
                 session or [agent.<role>].max_turns configuration)"
            }
        },
        TurnOutcome::BudgetExhausted => "reply truncated (max_tokens)",
        TurnOutcome::Cancelled => "turn was cancelled before completion",
    };
    eprintln!("[error] {}: {hint}", outcome.as_tag());
}

pub(super) fn exit_failed_run() -> ! {
    reap_process_groups_within(PROCESS_GROUP_REAP_BUDGET);
    std::process::exit(1)
}

/// Report the abort, reap CLI-owned process groups (`process::exit` and a
/// signal death both skip `Drop`), then terminate: exit 1, or die by the
/// interrupt's own signal so a parent shell sees a signal death.
pub(super) fn exit_abort(abort: RunAbort, is_json: bool) -> ! {
    if is_json {
        emit_json_error(abort.message());
    } else {
        eprintln!("[error] {}", abort.message());
    }
    match abort.interrupt_kind() {
        Some(kind) => crate::signal_watch::exit_after_reap(kind),
        None => exit_failed_run(),
    }
}

pub(super) fn exit_run_error(message: String, is_json: bool) -> ! {
    exit_abort(RunAbort::Error(message), is_json)
}

/// JSON-mode `error` event, flushed so neither `process::exit` nor a signal
/// death can drop it. Shared with the interrupt watchdog's forced exit.
pub(super) fn emit_json_error(message: &str) {
    println!(
        "{}",
        serde_json::json!({"type": "error", "data": {"message": message}})
    );
    let _ = std::io::stdout().flush();
}

fn generate_title_from_prompt(prompt: &str) -> Option<String> {
    let words = prompt.split_whitespace().take(10).collect::<Vec<_>>();
    if words.is_empty() {
        None
    } else {
        Some(words.join(" "))
    }
}

async fn handle_serve_command(
    port: u16,
    hostname: String,
    config_path: Option<&ResolvedConfigPath>,
    mcp_config_path: Option<&Path>,
) {
    eprintln!("Starting xiaoo daemon server on {}:{}", hostname, port);
    eprintln!("Use 'xiaoo-daemon' binary directly for full daemon functionality");
    let mut command = daemon_serve_command(port, &hostname, config_path, mcp_config_path);
    let status = xiaoo_shared::process_support::status(&mut command).await;

    match status {
        Ok(s) if s.success() => std::process::exit(0),
        Ok(s) => {
            eprintln!("xiaoo-daemon exited with status: {}", s);
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("Failed to start xiaoo-daemon: {}", e);
            eprintln!("Make sure 'xiaoo-daemon' binary is installed");
            std::process::exit(1);
        }
    }
}

fn daemon_serve_command(
    port: u16,
    hostname: &str,
    config_path: Option<&ResolvedConfigPath>,
    mcp_config_path: Option<&Path>,
) -> std::process::Command {
    let mut command = std::process::Command::new("xiaoo-daemon");
    command
        .arg("--port")
        .arg(port.to_string())
        .arg("--host")
        .arg(hostname);
    if let Some(config_path) = config_path {
        command.arg("--config").arg(&config_path.path);
    }
    if let Some(mcp_config_path) = mcp_config_path {
        command.arg("--mcp-config").arg(mcp_config_path);
    }
    command
}

fn handle_debug_command(
    command: DebugCommands,
    config_path: Option<&ResolvedConfigPath>,
    debug: bool,
) {
    match command {
        DebugCommands::Config => {
            let file_cfg = match config_path {
                Some(config_path) => FileConfig::try_load_resolved(config_path, debug)
                    .unwrap_or_else(|error| exit_run_error(error, false)),
                None => FileConfig::default(),
            };

            let mut config_json = serde_json::Map::new();
            config_json.insert(
                "$schema".to_string(),
                Value::String("https://xiaoo.ai/config.json".to_string()),
            );

            if let Some((provider, model)) =
                file_cfg.llm.and_then(|llm| llm.provider.zip(llm.model))
            {
                config_json.insert(
                    "model".to_string(),
                    Value::String(format!("{}/{}", provider, model)),
                );
            }

            println!(
                "{}",
                serde_json::to_string_pretty(&Value::Object(config_json)).unwrap()
            );
        }
    }
}
async fn handle_export_command(session_id: String, port: u16, client_id: Option<String>) {
    let url = format!(
        "http://127.0.0.1:{}/api/v1/runtimes/export/{}",
        port, session_id
    );

    let client = reqwest::Client::new();
    let mut req = client.get(&url);
    if let Some(cid) = &client_id {
        req = req.query(&[("client_id", cid)]);
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let text = resp.text().await;
            if status.is_success() {
                match text {
                    Ok(body) if !body.is_empty() => println!("{}", body),
                    Ok(_) => {
                        eprintln!("Error: Empty response exporting session '{}'", session_id);
                        eprintln!("Make sure xiaoo-daemon is running on port {}", port);
                        std::process::exit(1);
                    }
                    Err(e) => {
                        eprintln!("Error: Failed to read export response body: {}", e);
                        eprintln!("Make sure xiaoo-daemon is running on port {}", port);
                        std::process::exit(1);
                    }
                }
            } else {
                eprintln!("Error: Failed to export session '{}'", session_id);
                eprintln!("Details: HTTP {}", status.as_u16());
                if let Ok(body) = &text {
                    if !body.is_empty() {
                        eprintln!("Response: {}", body);
                    }
                }
                eprintln!("Make sure xiaoo-daemon is running on port {}", port);
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("Error: Failed to call export API: {}", e);
            eprintln!("Make sure xiaoo-daemon is running on port {}", port);
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/cli/entry_test.rs"]
mod tests;
